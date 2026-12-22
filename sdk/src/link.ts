import { setTimeout as sleep } from "node:timers/promises";
import { DaepilotError, hasKind } from "./error.ts";
import { makeCall, type Call, type Handlers, type Socket } from "./socket.ts";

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
    if (!this.#ended) void this.#comeBack();
  }

  async #comeBack(): Promise<void> {
    const since = performance.now();
    for (let wait = 50; !this.#ended; wait = Math.min(wait * 2, SLOWEST_RETRY_MS)) {
      try {
        await sleep(wait, undefined, { signal: this.#abort.signal });
        return this.#use(await this.#open(performance.now() - since));
      } catch (error) {
        if (this.#ended) return;
        const why = error instanceof DaepilotError ? error : new DaepilotError("internal", String(error));
        if (!hasKind(why, "disconnected", "daemon_missing", "timeout", "draining", "internal")) {
          this.#end(why);
          return this.onLost(why);
        }
        if (performance.now() - since > PATIENCE_MS) for (const call of this.#waiting.splice(0)) call.fail(why);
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
