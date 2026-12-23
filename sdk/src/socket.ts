import { createHmac, randomBytes, timingSafeEqual } from "node:crypto";
import { DaepilotError, type ErrorKind } from "./error.ts";

const MAX_FRAME = 16 * 1024 * 1024;
const OPEN_MS = 5_000;
const TICK_MS = 30_000;
const CLOSE_MS = 1_000;

/** A request on its way. It can outlive its socket: see `Link`. */
export interface Call {
  id: number;
  method: string;
  frame: string;
  sent: boolean;
  done(result: unknown): void;
  fail(error: unknown): void;
}

let lastId = 0;

/** `take` runs before the next message is looked at, so nothing that follows an answer is missed. */
export function makeCall<R>(
  method: string,
  params: object,
  take: (result: any) => R,
  resolve: (value: R) => void,
  reject: (error: unknown) => void,
): Call {
  const id = ++lastId;
  const frame = JSON.stringify({ jsonrpc: "2.0", id, method, params });
  if (Buffer.byteLength(frame) > MAX_FRAME) throw new DaepilotError("invalid", `${method}: larger than 16 MB`);
  return {
    id,
    method,
    frame,
    sent: false,
    done(result) {
      try {
        resolve(take(result));
      } catch (error) {
        reject(error);
      }
    },
    fail: reject,
  };
}

export interface Handlers {
  event(method: string, params: any): void;
  /** A request from the daemon. */
  request(method: string, params: any): unknown;
  /** The daemon ended the connection, with this code. */
  closed?(code: number): void;
}

/** One connection to the daemon: JSON-RPC over a WebSocket. */
export class Socket {
  #ws: WebSocket;
  #handlers: Handlers;
  #calls = new Map<number, Call>();
  #timer: NodeJS.Timeout | undefined;
  #quietTicks = 0;
  #over = false;
  #whenOver: ((unanswered: Call[]) => void) | undefined;
  /** Until then nothing it sends is passed on. */
  #proven = false;

  /**
   * Fails with `disconnected` when nothing answers there, or something that doesn't know the daemon's `key`, which
   * then has been told nothing. Aborting `signal` ends the connection, open or not.
   */
  static open(url: string, handlers: Handlers, signal: AbortSignal, key?: string): Promise<Socket> {
    return new Promise((resolve, reject) => {
      const ws = new WebSocket(url);
      let socket: Socket | undefined;
      const failed = () => {
        clearTimeout(timer);
        signal.removeEventListener("abort", failed);
        ws.onopen = ws.onerror = null;
        if (!socket) ws.onclose = null;
        ws.close();
        reject(new DaepilotError("disconnected", `nothing answers at ${url}`));
      };
      const timer = setTimeout(failed, OPEN_MS);
      signal.addEventListener("abort", failed);
      ws.onerror = ws.onclose = failed;
      ws.onopen = async () => {
        const opened = (socket = new Socket(ws, handlers, signal));
        try {
          if (key !== undefined) await opened.#prove(key);
        } catch {
          return failed();
        }
        opened.#proven = true;
        clearTimeout(timer);
        signal.removeEventListener("abort", failed);
        resolve(opened);
      };
      if (signal.aborted) failed();
    });
  }

  private constructor(ws: WebSocket, handlers: Handlers, signal: AbortSignal) {
    this.#ws = ws;
    this.#handlers = handlers;
    const abort = () => void this.close();
    signal.addEventListener("abort", abort);
    ws.onmessage = (message) => this.#read(String(message.data));
    ws.onerror = null;
    ws.onclose = ({ code }) => {
      handlers.closed?.(code);
      signal.removeEventListener("abort", abort);
      this.#end();
    };
  }

  async #prove(key: string): Promise<void> {
    const nonce = randomBytes(32).toString("base64url");
    const { proof } = await this.request("daemon.prove", { nonce });
    const right = createHmac("sha256", key).update(`daepilot-daemon-v1:${new URL(this.#ws.url).port}:${nonce}`).digest();
    const given = Buffer.from(String(proof), "base64url");
    if (given.length !== right.length || !timingSafeEqual(given, right)) throw new Error("not the daemon");
  }

  /** To be called after `hello`. `whenOver` runs once, with the calls that got no answer. */
  use(whenOver: (unanswered: Call[]) => void): void {
    if (this.#over) return whenOver([]);
    this.#whenOver = whenOver;
    this.#timer = setInterval(() => this.#tick(), TICK_MS).unref();
  }

  send(call: Call): void {
    if (this.#over) return call.fail(new DaepilotError("disconnected", `${call.method}: the connection was lost`));
    this.#calls.set(call.id, call);
    // A closing socket would drop it silently; it comes back unsent when it is over.
    if (this.#ws.readyState !== WebSocket.OPEN) return;
    call.sent = true;
    this.#ws.send(call.frame);
  }

  request<R = any>(method: string, params: object = {}): Promise<R> {
    return new Promise((resolve, reject) => this.send(makeCall(method, params, (r) => r as R, resolve, reject)));
  }

  /** What was sent before still arrives. Done when the connection is gone, or the daemon doesn't react. */
  close(): Promise<void> {
    const ws = this.#ws;
    if (ws.readyState === WebSocket.CLOSED) return Promise.resolve();
    return new Promise((resolve) => {
      const timer = setTimeout(resolve, CLOSE_MS);
      ws.addEventListener("close", () => {
        clearTimeout(timer);
        resolve();
      });
      ws.close();
    });
  }

  #read(data: string): void {
    this.#quietTicks = 0;
    let message: any;
    try {
      message = JSON.parse(data);
    } catch {
      // not a daemon
    }
    if (typeof message !== "object" || message === null) return this.#ws.close();
    if (message.method !== undefined) {
      if (!this.#proven) return;
      if (message.id === undefined) this.#handlers.event(message.method, message.params);
      else void this.#answer(message);
      return;
    }
    const call = this.#calls.get(message.id);
    if (!call) return;
    this.#calls.delete(message.id);
    if (message.error) call.fail(fromWire(message.error));
    else call.done(message.result);
  }

  async #answer({ id, method, params }: { id: unknown; method: string; params: unknown }): Promise<void> {
    let answer: object;
    try {
      answer = { result: (await this.#handlers.request(method, params)) ?? null };
    } catch (error) {
      const kind: ErrorKind = error instanceof DaepilotError ? error.kind : "internal";
      const text = error instanceof Error ? error.message : String(error);
      answer = { error: { code: -32000, message: text, data: { kind } } };
    }
    if (this.#ws.readyState === WebSocket.OPEN) this.#ws.send(JSON.stringify({ jsonrpc: "2.0", id, ...answer }));
  }

  /** The daemon's pings don't show in this WebSocket API, so a quiet connection is asked for a sign of life. */
  #tick(): void {
    this.#quietTicks++;
    if (this.#quietTicks >= 3) {
      this.#ws.close();
      this.#end();
    } else {
      this.request("daemon.status").catch(() => {});
    }
  }

  #end(): void {
    if (this.#over) return;
    this.#over = true;
    clearInterval(this.#timer);
    this.#ws.onmessage = null;
    const unanswered = [...this.#calls.values()];
    this.#calls.clear();
    if (this.#whenOver) this.#whenOver(unanswered);
    else for (const call of unanswered) call.fail(new DaepilotError("disconnected", `${call.method}: the connection was lost`));
  }
}

export function fromWire(error: { message?: string; data?: { kind?: string }; kind?: string }): DaepilotError {
  const kind = (error.data?.kind ?? error.kind ?? "internal") as ErrorKind;
  return new DaepilotError(kind, error.message ?? "");
}
