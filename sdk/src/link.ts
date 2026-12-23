import { setTimeout as sleep } from "node:timers/promises";
import { DaepilotError, hasKind } from "./error.ts";
import { makeCall, type Call, type Handlers, type Socket } from "./socket.ts";

const SLOWEST_RETRY_MS = 5_000;
/** How long calls wait for a daemon that doesn't come back. */
const PATIENCE_MS = 60_000;
/** Both when the user stopped it: only a look at a file, and nobody is about to start it. */
const STOPPED_RETRY_MS = 1_000;
const STOPPED_PATIENCE_MS = 2_000;

/** What the daemon says when it ends a connection: the user stopped it, a newer one takes its place. */
const STOPPED = 4000;
const RESTARTS = 1012;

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
 * so the daemon is not to be started.
 */
export type Dial = (handlers: Handlers, signal: AbortSignal, downMs: number, stopped: boolean) => Promise<Socket>;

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

  #dial: Dial;
  #socket: Socket | undefined;
  #waiting: Call[] = [];
  #ended: DaepilotError | undefined;
  #abort = new AbortController();
  /** What the last connection was closed with. */
  #code = 0;
  #stopped = false;
  #wake = () => {};

  constructor(dial: Dial) {
    this.#dial = dial;
  }

  async start(): Promise<void> {
    this.#use(await this.#open(0));
  }

  request<R = any>(method: string, params: object = {}, take: (result: any) => R = (r) => r as R): Promise<R> {
    return new Promise((resolve, reject) => {
      if (this.#ended) throw this.#ended;
      const call = makeCall(method, params, take, resolve, reject);
      if (this.#socket) this.#socket.send(call);
      else this.#waiting.push(call);
      if (this.#stopped && NEW.has(method)) {
        this.#stopped = false;
        this.#wake();
      }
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
    return this.#dial(handlers, this.#abort.signal, downMs, this.#stopped);
  }

  #use(socket: Socket): void {
    if (this.#ended) return void socket.close();
    this.#socket = socket;
    this.#code = 0;
    this.#stopped = false;
    socket.use((unanswered) => this.#dropped(unanswered));
    if (this.#socket !== socket) return;
    this.onBack();
    for (const call of this.#waiting.splice(0)) socket.send(call);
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
    if (!this.#ended) void this.#comeBack();
  }

  async #comeBack(): Promise<void> {
    const since = performance.now();
    for (let wait = 50; !this.#ended; wait *= 2) {
      try {
        wait = Math.min(wait, this.#stopped ? STOPPED_RETRY_MS : SLOWEST_RETRY_MS);
        const woken = new Promise<void>((wake) => (this.#wake = wake));
        await Promise.race([sleep(wait, undefined, { signal: this.#abort.signal }), woken]);
        return this.#use(await this.#open(performance.now() - since));
      } catch (error) {
        if (this.#ended) return;
        let why = error instanceof DaepilotError ? error : new DaepilotError("internal", String(error));
        if (this.#stopped && hasKind(why, "disconnected")) why = new DaepilotError("disconnected", "daepilot was stopped");
        if (!hasKind(why, "disconnected", "daemon_missing", "timeout", "draining", "internal")) {
          this.#end(why);
          return this.onLost(why);
        }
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
  }
}
