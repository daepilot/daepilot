import { DaepilotError, hasKind } from "./error.ts";
import { sleep } from "./sleep.ts";
import { makeCall, type Call, type Handlers, type Socket } from "./socket.ts";

const FIRST_RETRY_MS = 50;
const SLOWEST_RETRY_MS = 5_000;
/** How long calls wait for a daemon that doesn't come back. */
const PATIENCE_MS = 60_000;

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

/** Makes a connection that has said `hello`. `downMs`: how long there has been none, 0 at first. */
export type Dial = (handlers: Handlers, signal: AbortSignal, downMs: number) => Promise<Socket>;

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
  #socket: Socket | undefined;
  #waiting: Call[] = [];
  #ended: DaepilotError | undefined;
  #abort = new AbortController();
  #hurry = false;
  #wake = () => {};

  constructor(dial: Dial, folder: (folder: string) => string = (folder) => folder) {
    this.#dial = dial;
    this.folder = folder;
  }

  async start(): Promise<void> {
    this.#use(await this.#open(0));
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

  request<R = any>(method: string, params: object = {}, take: (result: any) => R = (r) => r as R): Promise<R> {
    return new Promise((resolve, reject) => {
      if (this.#ended) throw this.#ended;
      const call = makeCall(method, params, take, resolve, reject);
      if (this.#socket) this.#socket.send(call);
      else this.#waiting.push(call);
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
    };
    return this.#dial(handlers, this.#abort.signal, downMs);
  }

  #use(socket: Socket): void {
    if (this.#ended) return void socket.close();
    this.#socket = socket;
    socket.use((unanswered) => this.#dropped(unanswered));
    if (this.#socket !== socket) return;
    this.onBack();
    for (const call of this.#waiting.splice(0)) socket.send(call);
    this.onState("connected");
  }

  #dropped(unanswered: Call[]): void {
    this.#socket = undefined;
    const again: Call[] = [];
    for (const call of unanswered) {
      if (this.#ended) call.fail(this.#ended);
      else if (!call.sent || REPEATABLE.has(call.method)) again.push(call);
      else call.fail(new DaepilotError("disconnected", `${call.method}: the connection was lost before the answer`));
    }
    this.#waiting.unshift(...again);
    if (this.#ended) return;
    void this.#comeBack();
    this.onState("connecting");
  }

  async #comeBack(first = FIRST_RETRY_MS): Promise<void> {
    const since = performance.now();
    this.#hurry = false;
    for (let wait = first; !this.#ended; wait = Math.min(wait * 2 || FIRST_RETRY_MS, SLOWEST_RETRY_MS)) {
      try {
        if (!this.#hurry) await Promise.race([sleep(wait, this.#abort.signal), new Promise<void>((now) => (this.#wake = now))]);
        if (this.#hurry) wait = 0;
        this.#hurry = false;
        return this.#use(await this.#open(performance.now() - since));
      } catch (error) {
        if (this.#ended) return;
        const why = error instanceof DaepilotError ? error : new DaepilotError("internal", String(error));
        if (!hasKind(why, "disconnected", "daemon_missing", "timeout", "draining", "internal")) {
          this.#end(why);
          return this.onLost(why);
        }
        this.onState("connecting", why);
        if (performance.now() - since > PATIENCE_MS) for (const call of this.#waiting.splice(0)) call.fail(why);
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
