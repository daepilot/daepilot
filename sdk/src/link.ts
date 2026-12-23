import { DaepilotError, hasKind } from "./error.ts";
import { sleep } from "./sleep.ts";
import { makeCall, type Call, type Handlers, type Socket } from "./socket.ts";

const FIRST_RETRY_MS = 50;
const SLOWEST_RETRY_MS = 5_000;
/** How long calls wait for a daemon that doesn't come back. */
const PATIENCE_MS = 60_000;
/** When the user stopped it: beside the daemon a try is only a look at a file. */
const STOPPED_RETRY_MS = 1_000;
/** And nobody is about to start it. */
const STOPPED_PATIENCE_MS = 2_000;

/** What the daemon says when it ends a connection: the user stopped it, a newer one takes its place. */
export const STOPPED = 4000;
const RESTARTS = 1012;
/** How often `start` tries when it came upon one that makes room. */
const START_TRIES = 6;

/** What starts a daemon that the user stopped. */
const NEW = new Set([
  "task.run",
  "process.start",
  "approval.ask",
  "extension.install",
  "extension.start",
  "extension.call",
  "remote.enable",
  "remote.invite",
]);
/** A daemon that makes room for a newer one has done all of these it was asked for, or never will. */
const NOT_DONE = new Set(["task.run", "process.start", "approval.ask", "extension.start"]);

/** Asking these twice does no harm, so they are asked again after a lost connection. */
const REPEATABLE = new Set([
  "daemon.status",
  "process.open",
  "process.get",
  "process.list",
  "process.resize",
  "process.closeInput",
  "process.kill",
  "agent.list",
  "task.get",
  "task.list",
  "task.cancel",
  "approval.wait",
  "approval.list",
  "extension.list",
  "remote.status",
  "device.list",
]);

/**
 * Makes a connection that has said `hello`. `downMs`: how long there has been none, 0 at first. `stopped`: by the user,
 * so the daemon is not to be started. `wanted`: whether the app asked for something new since there was none.
 */
export type Dial = (
  handlers: Handlers,
  signal: AbortSignal,
  downMs: number,
  stopped: boolean,
  wanted: () => boolean,
) => Promise<Socket>;

/** `ended`: it won't come back. */
export type ConnectionState = "connecting" | "connected" | "ended";

/** A connection that comes back: what is asked meanwhile waits. */
export class Link {
  /** The daemon's events. */
  onEvent: (method: string, params: any) => void = () => {};
  /** The daemon's requests. */
  onRequest: (method: string, params: any) => unknown = (method) => {
    throw new DaepilotError("unknown_method", method);
  };
  /** Connected again, before anything that waited is sent. */
  onBack: () => void = () => {};
  /** It won't come back. Not called after `close()`. */
  onLost: (why: DaepilotError) => void = () => {};
  /** Also after each try that failed. */
  onState: (state: ConnectionState, why?: DaepilotError) => void = () => {};
  /** A folder as the app gave it, for the daemon. An app beside the daemon makes it absolute. */
  readonly folder: (folder: string) => string;

  #dial: Dial;
  #starts: boolean;
  #socket: Socket | undefined;
  #waiting: Call[] = [];
  #ended: DaepilotError | undefined;
  #abort = new AbortController();
  /** What the last connection was closed with. */
  #code: number | undefined;
  #stopped = false;
  /** Something new was asked for since there is no connection. */
  #wanted = false;
  #hurry = false;
  #wake = () => {};

  /** `starts`: `dial` can start the daemon. */
  constructor(dial: Dial, folder: (folder: string) => string = (folder) => folder, starts = false) {
    this.#dial = dial;
    this.folder = folder;
    this.#starts = starts;
  }

  async start(): Promise<void> {
    for (let tries = 1, wait = FIRST_RETRY_MS; ; tries++, wait *= 2) {
      try {
        return this.#use(await this.#open(0));
      } catch (error) {
        const makesRoom = this.#code === RESTARTS || hasKind(error, "draining");
        if (!makesRoom || tries === START_TRIES) throw error;
        this.#code = undefined;
        await sleep(wait, this.#abort.signal);
      }
    }
  }

  /** Like `start`, but goes on until there is a connection. */
  begin(): void {
    void this.#comeBack(0);
  }

  /** The network or the device may have been away: tries now, and finds out whether a connection still works. */
  nudge(): void {
    this.#hurry = true;
    this.#wake();
    this.#socket?.check();
  }

  /** The app wants something new: a daemon that the user stopped may be started for it. */
  restart(): void {
    if (this.#socket || !this.#starts) return;
    this.#wanted = true;
    if (!this.#stopped) return;
    this.#stopped = false;
    this.#hurry = true;
    this.#wake();
  }

  request<R = any>(method: string, params: object = {}, take: (result: any) => R = (r) => r as R): Promise<R> {
    return new Promise((resolve, reject) => {
      if (this.#ended) throw this.#ended;
      const call = makeCall(method, params, take, resolve, reject);
      if (this.#socket) this.#socket.send(call);
      else this.#waiting.push(call);
      if (NEW.has(method)) this.restart();
    });
  }

  async close(): Promise<void> {
    const socket = this.#socket;
    this.#end(new DaepilotError("closed", "the connection was closed by the app"));
    await socket?.close();
  }

  #open(downMs: number): Promise<Socket> {
    const handlers: Handlers = {
      event: (method, params) => this.onEvent(method, params),
      request: (method, params) => this.onRequest(method, params),
      closed: (code) => {
        this.#code = code;
        if (code === STOPPED) this.#stopped = true;
      },
    };
    return this.#dial(handlers, this.#abort.signal, downMs, this.#stopped, () => this.#wanted);
  }

  #use(socket: Socket): void {
    if (this.#ended) return void socket.close();
    this.#socket = socket;
    this.#code = undefined;
    this.#stopped = this.#wanted = false;
    socket.use((unanswered) => this.#dropped(unanswered));
    if (this.#socket !== socket) return;
    this.onBack();
    for (const call of this.#waiting.splice(0)) socket.send(call);
    this.onState("connected");
  }

  #dropped(unanswered: Call[]): void {
    this.#socket = undefined;
    const again: Call[] = [];
    const repeatable = (method: string) => REPEATABLE.has(method) || (this.#code === RESTARTS && NOT_DONE.has(method));
    for (const call of unanswered) {
      if (this.#ended) call.fail(this.#ended);
      else if (!call.sent || repeatable(call.method)) again.push(call);
      else call.fail(new DaepilotError("disconnected", `${call.method}: the connection was lost before the answer`));
    }
    this.#waiting.unshift(...again);
    this.#wanted = again.some(({ method }) => NEW.has(method));
    if (this.#ended) return;
    void this.#comeBack();
    this.onState("connecting");
  }

  async #comeBack(first = FIRST_RETRY_MS): Promise<void> {
    const since = performance.now();
    this.#hurry = false;
    const slowest = () => (this.#stopped && this.#starts ? STOPPED_RETRY_MS : SLOWEST_RETRY_MS);
    for (let wait = first; !this.#ended; wait = Math.min(wait * 2 || FIRST_RETRY_MS, slowest())) {
      try {
        if (!this.#hurry) await Promise.race([sleep(wait, this.#abort.signal), new Promise<void>((now) => (this.#wake = now))]);
        if (this.#hurry) wait = 0;
        this.#hurry = false;
        return this.#use(await this.#open(performance.now() - since));
      } catch (error) {
        if (this.#ended) return;
        let why = error instanceof DaepilotError ? error : new DaepilotError("internal", String(error));
        if (this.#stopped && hasKind(why, "disconnected")) why = new DaepilotError("disconnected", "daepilot was stopped");
        if (!hasKind(why, "disconnected", "daemon_missing", "timeout", "draining", "internal")) {
          this.#end(why);
          return this.onLost(why);
        }
        this.onState("connecting", why);
        const patience = this.#stopped ? STOPPED_PATIENCE_MS : PATIENCE_MS;
        if (performance.now() - since > patience) for (const call of this.#waiting.splice(0)) call.fail(why);
      }
    }
  }

  #end(why: DaepilotError): void {
    if (this.#ended) return;
    this.#ended = why;
    this.#abort.abort();
    for (const call of this.#waiting.splice(0)) call.fail(why);
    this.onState("ended", why);
  }
}
