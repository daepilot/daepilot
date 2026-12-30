import { fromBase64, toBase64 } from "./bytes.ts";
import { DaepilotError, hasKind } from "./error.ts";
import type { Link } from "./link.ts";
import { Listeners, quiet } from "./listeners.ts";
import { check } from "./options.ts";
import { Utf8 } from "./utf8.ts";
import type { ProcessEnd, ProcessInfo, TerminalSize } from "./wire.ts";

/** Output that came before anyone listened: at most this much is held. */
const HELD_BYTES = 8 * 1024 * 1024;
const WRITE_BYTES = 1024 * 1024;

export interface StartOptions {
  /** The app's own name for it, unique among its running processes. */
  name: string;
  command: string[];
  folder?: string;
  /** Changes to the environment: a value sets, null removes. */
  env?: Record<string, string | null>;
  /**
   * The whole environment to start from, `process.env` for the app's own. Without it: the user's, as a
   * new terminal has it.
   */
  baseEnv?: Record<string, string | undefined>;
  /** In a terminal of this size. Without it: plain pipes. */
  terminal?: TerminalSize;
  /** Stays when the app is gone. */
  keep?: boolean;
}

const OPTIONS: Record<keyof StartOptions, true> = {
  name: true,
  command: true,
  folder: true,
  env: true,
  baseEnv: true,
  terminal: true,
  keep: true,
};

export interface Output {
  /** 0: the terminal, or stdout. 1: stderr. */
  stream: number;
  /** Offset of the first byte. A jump: the daemon no longer had what came before. */
  at: number;
  /**
   * The size the terminal had. Drawn at that size, all of it reads as it did when it was written. Missing: no terminal,
   * or the daemon is older than this.
   */
  size?: TerminalSize;
}

interface Piece extends Output {
  bytes: Uint8Array;
}

export class Process {
  /** As it was when started or opened. */
  readonly info: ProcessInfo;
  #link: Link;
  #live: Set<Process>;
  #coming: Map<string, number>;
  /** Per stream: the offset of the next byte the app hasn't got. */
  #next: number[];
  #held: Piece[] = [];
  #heldBytes = 0;
  #exit: { code: number | null; end: ProcessEnd | null } | undefined;
  #onOutput = new Listeners<[bytes: Uint8Array, output: Output]>();
  #onExit = new Listeners<[code: number | null, end: ProcessEnd | null]>();

  /** @internal */
  constructor(link: Link, live: Set<Process>, coming: Map<string, number>, info: ProcessInfo, from: number[]) {
    this.#link = link;
    this.#live = live;
    this.#coming = coming;
    this.info = info;
    // an offset after the end is from an earlier process of this name
    this.#next = info.kept.map(([oldest, end], stream) => Math.min(from[stream] ?? oldest, end));
    live.add(this);
  }

  get name(): string {
    return this.info.name;
  }

  get id(): string {
    return this.info.id;
  }

  /** What came before the first listener is held for it. */
  onOutput(listener: (bytes: Uint8Array, output: Output) => void): () => void {
    const stop = this.#onOutput.add(listener);
    queueMicrotask(() => this.#deliver());
    return stop;
  }

  /** The output as text, also when a character is split over two pieces. */
  onText(listener: (text: string, stream: number) => void): () => void {
    const decoders: { decoder: Utf8; next: number }[] = [];
    return this.onOutput((bytes, { stream, at }) => {
      let state = decoders[stream];
      if (state?.next !== at) state = decoders[stream] = { decoder: new Utf8(), next: at };
      state.next += bytes.length;
      const text = state.decoder.decode(bytes, true);
      if (text) listener(text, stream);
    });
  }

  /**
   * After the last output, also when it ended before this call. `code` null: ended without a code, or lost with the
   * daemon. `end` null: lost, or ended because the user removed the app, or the daemon is too old to say why.
   */
  onExit(listener: (code: number | null, end: ProcessEnd | null) => void): () => void {
    const stop = this.#onExit.add(listener);
    queueMicrotask(() => this.#deliver());
    return stop;
  }

  /** Waits for its end: the exit code, or null as in `onExit`. */
  ended(): Promise<number | null> {
    return new Promise((resolve) => this.onExit(resolve));
  }

  /** Done when the daemon has it. After `disconnected` it may or may not have been written. */
  write(data: string | Uint8Array): Promise<void> {
    const bytes = typeof data === "string" ? new TextEncoder().encode(data) : data;
    const parts: Promise<void>[] = [];
    for (let i = 0; i < bytes.length; i += WRITE_BYTES) {
      parts.push(this.#ask("process.write", { b64: toBase64(bytes.subarray(i, i + WRITE_BYTES)) }));
    }
    return quiet(Promise.all(parts).then(() => {}));
  }

  resize(cols: number, rows: number): Promise<void> {
    return this.#ask("process.resize", { cols, rows });
  }

  closeInput(): Promise<void> {
    return this.#ask("process.closeInput");
  }

  /**
   * Asks it to end, as Ctrl+C or a closed window does, and waits until it has. What is left of it after `waitMs`
   * (5000 unless given, 60000 at most) is killed.
   */
  stop(waitMs?: number): Promise<void> {
    return this.#exit ? Promise.resolve() : this.#ask("process.stop", { waitMs });
  }

  /** Ends it and everything it started. When it has ended already: what it left behind. */
  kill(): Promise<void> {
    if (!this.#exit) return this.#ask("process.kill");
    // Gone with its daemon, or that is too old to know by the `id` which one is meant.
    if (!this.#exit.end) return Promise.resolve();
    const { name, id } = this;
    return quiet(
      this.#link.request("process.kill", { name, id }, () => {}).catch((error) => {
        // Forgotten, or the name is a later one's.
        if (!hasKind(error, "not_found")) throw error;
      }),
    );
  }

  /** Stops getting its output. Without `keep` it ends when nobody is left. */
  detach(): Promise<void> {
    this.#live.delete(this);
    const others = this.#coming.has(this.name) || [...this.#live].some((other) => other.name === this.name);
    if (this.#exit || others) return Promise.resolve();
    return this.#ask("process.detach");
  }

  /** Never after its end: the name may belong to a later process, and an older daemon doesn't look at the `id`. */
  #ask(method: string, params: object = {}): Promise<void> {
    if (this.#exit) return quiet(Promise.reject(new DaepilotError("not_found", `${this.name} has ended`)));
    return quiet(this.#link.request(method, { name: this.name, id: this.id, ...params }, () => {}));
  }

  /** @internal */
  _next(): readonly number[] {
    return this.#next;
  }

  /** @internal */
  _output(stream: number, at: number, bytes: Uint8Array, size?: TerminalSize): void {
    const next = this.#next[stream] ?? at;
    if (at + bytes.length <= next) return;
    if (at < next) {
      bytes = bytes.subarray(next - at);
      at = next;
    }
    this.#next[stream] = at + bytes.length;
    this.#held.push({ stream, at, bytes, size });
    this.#heldBytes += bytes.length;
    while (this.#heldBytes > HELD_BYTES) this.#heldBytes -= this.#held.shift()!.bytes.length;
    this.#deliver();
  }

  /** @internal */
  _ended(code: number | null, end: ProcessEnd | null = null): void {
    if (this.#exit) return;
    this.#exit = { code, end };
    this.#live.delete(this);
    this.#deliver();
  }

  #deliver(): void {
    if (this.#onOutput.size) {
      this.#heldBytes = 0;
      for (const { bytes, ...output } of this.#held.splice(0)) this.#onOutput.emit(bytes, output);
    }
    if (this.#exit) {
      const listeners = this.#onExit;
      this.#onExit = new Listeners();
      listeners.emit(this.#exit.code, this.#exit.end);
    }
  }
}

export class Processes {
  #link: Link;
  #live = new Set<Process>();
  /** Names being started or opened, how often: `detach` would end what is about to arrive. */
  #coming = new Map<string, number>();
  #onChange = new Listeners<[process: ProcessInfo]>();

  /** @internal */
  constructor(link: Link) {
    this.#link = link;
  }

  async start(options: StartOptions): Promise<Process> {
    check("process.start", options, OPTIONS);
    const folder = options.folder === undefined ? undefined : this.#link.folder(options.folder);
    return this.#attach("process.start", { ...options, folder }, []);
  }

  /** Attaches to a process of this app. Its output comes from the oldest kept byte, or from these offsets, one per stream. */
  open(name: string, options: { from?: number[] } = {}): Promise<Process> {
    const from = options.from && this.#from(name, options.from);
    return this.#attach("process.open", { name, from }, options.from ?? []);
  }

  get(name: string): Promise<ProcessInfo> {
    return this.#link.request("process.get", { name }, ({ process }) => process);
  }

  list(): Promise<ProcessInfo[]> {
    return this.#link.request("process.list", {}, ({ processes }) => processes);
  }

  /**
   * Each of the app's processes that is started, resized or has ended, whichever window or run of the app did it:
   * `list`, kept up to date. Nothing is told while there is no connection.
   */
  onChange(listener: (process: ProcessInfo) => void): () => void {
    return this.#onChange.add(listener);
  }

  /** Drops an ended process and its output. */
  forget(name: string): Promise<void> {
    return this.#link.request("process.forget", { name }, () => {});
  }

  async #attach(method: string, params: { name: string; [key: string]: unknown }, from: number[]): Promise<Process> {
    const { name } = params;
    this.#coming.set(name, (this.#coming.get(name) ?? 0) + 1);
    try {
      return await this.#link.request(
        method,
        params,
        ({ process }) => new Process(this.#link, this.#live, this.#coming, process, from),
      );
    } finally {
      const left = this.#coming.get(name)! - 1;
      if (left) this.#coming.set(name, left);
      else this.#coming.delete(name);
    }
  }

  /** The daemon sends one connection's output once: from the earliest offset anyone here still needs. */
  #from(name: string, from: readonly number[] = []): number[] {
    const wanted = [from, ...[...this.#live].filter((p) => p.name === name).map((p) => p._next())];
    const streams = Math.max(...wanted.map((w) => w.length));
    return Array.from({ length: streams }, (_, i) => Math.min(...wanted.flatMap((w) => w[i] ?? [])));
  }

  /** @internal */
  _output({ id, stream, at, b64, size }: Output & { id: string; b64: string }): void {
    const bytes = fromBase64(b64);
    for (const p of [...this.#live]) if (p.id === id) p._output(stream, at, bytes, size);
  }

  /** @internal */
  _exit({ id, code, end }: { id: string; code: number | null; end?: ProcessEnd }): void {
    for (const p of [...this.#live]) if (p.id === id) p._ended(code, end);
  }

  /** @internal */
  _changed(process: ProcessInfo): void {
    this.#onChange.emit(process);
  }

  /** @internal The user removed the app: the daemon ended them all, after it had closed the connection. */
  _removed(): void {
    for (const p of [...this.#live]) p._ended(null);
  }

  /** @internal Connected again: goes on where the output stopped. */
  _back(): void {
    for (const name of new Set([...this.#live].map((p) => p.name))) {
      const mine = [...this.#live].filter((p) => p.name === name);
      const lost = (id?: string) => mine.forEach((p) => p.id !== id && p._ended(null));
      this.#link
        .request("process.open", { name, from: this.#from(name) }, ({ process }) => lost(process.id))
        .catch((error) => {
          if (!hasKind(error, "disconnected", "closed")) lost();
        });
    }
  }
}
