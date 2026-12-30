import { DaepilotError, type ErrorKind } from "./error.ts";

export const MAX_FRAME = 16 * 1024 * 1024;
const OPEN_MS = 5_000;
const TICK_MS = 30_000;
/** How long a connection that may be dead has to show that it isn't. */
const CHECK_MS = 5_000;
const CLOSE_MS = 1_000;

/** A request on its way. It can outlive its socket: see `Link`. */
export interface Call {
  id: number;
  method: string;
  frame: string;
  sent: boolean;
  /** Aborted: nobody waits for it. It isn't sent any more, and an answer that still comes only goes to `take`. */
  signal: AbortSignal | undefined;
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
  signal?: AbortSignal,
): Call {
  const id = ++lastId;
  const frame = JSON.stringify({ jsonrpc: "2.0", id, method, params });
  // A character is at most three bytes: only a large one is counted.
  const large = frame.length * 3 > MAX_FRAME && new TextEncoder().encode(frame).length > MAX_FRAME;
  if (large) throw new DaepilotError("invalid", `${method}: larger than 16 MB`);
  return {
    id,
    method,
    frame,
    sent: false,
    signal,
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
  /** The connection was closed, with this code if one is known. */
  closed?(code?: number): void;
}

/** For people: the rest of a relay's address is a long number. */
export const origin = (url: string): string => url.replace(/\/v1\b.*$/, "");

/** What is needed of a WebSocket. */
export interface Wire {
  readonly url: string;
  readonly readyState: number;
  onopen: ((event: any) => void) | null;
  onmessage: ((event: any) => void) | null;
  onerror: ((event: any) => void) | null;
  onclose: ((event: any) => void) | null;
  send(text: string): void;
  close(): void;
  /** Why it didn't open, or ended, when it knows. */
  readonly why?: string | undefined;
  /** It notices by itself when the other end is gone. */
  readonly keepsAlive?: boolean;
}

/** One connection to the daemon: JSON-RPC over a WebSocket. */
export class Socket {
  #ws: Wire;
  #handlers: Handlers;
  #calls = new Map<number, Call>();
  #timer: ReturnType<typeof setInterval> | undefined;
  #quietTicks = 0;
  #heardAt = 0;
  #closed: Promise<void>;
  #over = false;
  #whenOver: ((unanswered: Call[]) => void) | undefined;
  /** Until then nothing it sends is passed on. */
  #proven = false;

  /**
   * Fails with `disconnected` when nothing answers there, or when `prove` fails, which runs before anything else is
   * sent or believed. Aborting `signal` ends the connection, open or not.
   */
  static open(
    to: string | Wire,
    handlers: Handlers,
    signal: AbortSignal,
    prove?: (socket: Socket) => Promise<void>,
    openMs = OPEN_MS,
  ): Promise<Socket> {
    return new Promise((resolve, reject) => {
      const ws: Wire = typeof to === "string" ? new WebSocket(to) : to;
      let socket: Socket | undefined;
      const failed = () => {
        clearTimeout(timer);
        signal.removeEventListener("abort", failed);
        ws.onopen = ws.onerror = null;
        if (!socket) ws.onclose = null;
        ws.close();
        reject(new DaepilotError("disconnected", ws.why ?? `nothing answers at ${origin(ws.url)}`));
      };
      const timer = setTimeout(failed, openMs);
      signal.addEventListener("abort", failed);
      ws.onerror = ws.onclose = failed;
      ws.onopen = async () => {
        const opened = (socket = new Socket(ws, handlers, signal));
        try {
          await prove?.(opened);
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

  private constructor(ws: Wire, handlers: Handlers, signal: AbortSignal) {
    this.#ws = ws;
    this.#handlers = handlers;
    const abort = () => void this.close();
    signal.addEventListener("abort", abort);
    ws.onmessage = (message) => this.#read(String(message.data));
    ws.onerror = null;
    this.#closed = new Promise((closed) => {
      ws.onclose = ({ code }) => {
        if (!this.#over) handlers.closed?.(code);
        signal.removeEventListener("abort", abort);
        this.#end();
        closed();
      };
    });
  }

  /** To be called after `hello`. `whenOver` runs once, with the calls that got no answer. */
  use(whenOver: (unanswered: Call[]) => void): void {
    if (this.#over) return whenOver([]);
    this.#whenOver = whenOver;
    if (this.#ws.keepsAlive) return;
    this.#timer = setInterval(() => this.#tick(), TICK_MS);
    // Node only: this alone doesn't keep a program running.
    if (typeof this.#timer === "object") this.#timer.unref();
  }

  send(call: Call): void {
    if (this.#over) return call.fail(new DaepilotError("disconnected", `${call.method}: the connection was lost`));
    this.#calls.set(call.id, call);
    // A closing socket would drop it silently; it comes back unsent when it is over.
    if (this.#ws.readyState !== WebSocket.OPEN) return;
    call.sent = true;
    this.#ws.send(call.frame);
  }

  get url(): string {
    return this.#ws.url;
  }

  request<R = any>(method: string, params: object = {}, take: (result: any) => R = (r) => r as R): Promise<R> {
    return new Promise((resolve, reject) => this.send(makeCall(method, params, take, resolve, reject)));
  }

  /** What was sent before still arrives. Done when the connection is gone, or the daemon doesn't react. */
  close(): Promise<void> {
    const ws = this.#ws;
    if (ws.readyState === WebSocket.CLOSED) return Promise.resolve();
    return new Promise((resolve) => {
      const timer = setTimeout(resolve, CLOSE_MS);
      void this.#closed.then(() => {
        clearTimeout(timer);
        resolve();
      });
      ws.close();
    });
  }

  /** Ends the connection unless it is heard from soon. */
  check(): void {
    if (this.#over) return;
    const asked = performance.now();
    const timer = setTimeout(() => {
      if (this.#heardAt < asked) this.#drop();
    }, CHECK_MS);
    this.request("daemon.status")
      .catch(() => {})
      .finally(() => clearTimeout(timer));
  }

  #read(data: string): void {
    this.#quietTicks = 0;
    this.#heardAt = performance.now();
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
    if (this.#quietTicks >= 3) this.#drop();
    else this.request("daemon.status").catch(() => {});
  }

  /** Without waiting for the other end. */
  #drop(): void {
    this.#ws.close();
    this.#end();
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
