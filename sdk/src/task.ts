import { resolve } from "node:path";
import { DaepilotError } from "./error.ts";
import type { Link } from "./link.ts";
import { callback, quiet } from "./listeners.ts";
import { fromWire } from "./socket.ts";
import type { TaskInfo } from "./wire.ts";

const WAIT_MS = 60_000;

export interface RunOptions {
  /** Instructions that come before the prompt. */
  system?: string;
  /** "claude", "codex" or "pi". Without it: the first one installed. */
  agent?: string;
  model?: string;
  /** The folder it may work in (needs the `folder` grant). Without it, it only answers. */
  folder?: string;
  /** The id of an earlier task whose conversation goes on. */
  continue?: string;
}

export type JsonSchema = { readonly [key: string]: unknown };

/** What zod 4.2, ArkType and others offer (standardschema.dev): a validator that can give its JSON Schema. */
export interface StandardSchema<T> {
  readonly "~standard": {
    readonly validate: (value: unknown) => Validated<T> | Promise<Validated<T>>;
    readonly types?: { readonly output: T } | undefined;
    readonly jsonSchema: { readonly input: (options: { readonly target: "draft-2020-12" }) => JsonSchema };
  };
}

type Validated<T> =
  | { readonly value: T; readonly issues?: undefined }
  | { readonly issues: ReadonlyArray<{ readonly message: string }> };

export type AnySchema = JsonSchema | StandardSchema<unknown>;

const isStandard = (schema: AnySchema): schema is StandardSchema<unknown> => "~standard" in schema;

function jsonSchema(schema: AnySchema): JsonSchema {
  if (!isStandard(schema)) return schema;
  if (!schema["~standard"].jsonSchema) {
    throw new DaepilotError("invalid", "this schema can't give its JSON Schema: pass a JSON Schema instead");
  }
  return schema["~standard"].jsonSchema.input({ target: "draft-2020-12" });
}

interface Reader {
  read: (text: string, at: number) => void;
  at: number;
}

export class Task<T = string> {
  readonly id: string;
  #link: Link;
  #live: Map<string, Set<Task<any>>>;
  #schema: AnySchema | undefined;
  #ended: Promise<TaskInfo> | undefined;
  /** The answer as far as it is known. */
  #text = "";
  #readers = new Set<Reader>();
  #over = false;
  #looking = false;
  #lookAgain = false;

  /** @internal */
  constructor(link: Link, live: Map<string, Set<Task<any>>>, id: string, schema?: AnySchema) {
    this.#link = link;
    this.#live = live;
    this.id = id;
    this.#schema = schema;
  }

  /** Waits for the end: the data when there is a schema, else the text. Fails with the task's own error. */
  async result(): Promise<T> {
    const task = await this.#wait();
    if (task.state === "cancelled") throw new DaepilotError("cancelled", "the task was cancelled");
    if (task.state === "failed") throw fromWire(task.error ?? {});
    if (this.#schema === undefined) return (task.data ?? task.text ?? "") as T;
    if (!isStandard(this.#schema)) return task.data as T;
    const checked = await this.#schema["~standard"].validate(task.data);
    if (checked.issues) throw new DaepilotError("bad_answer", checked.issues.map((i) => i.message).join("; "));
    return checked.value as T;
  }

  /**
   * The answer from its beginning, as it is written. `at` counts what came before; it goes back when the agent starts
   * its answer over.
   */
  onText(listener: (text: string, at: number) => void): () => void {
    const reader = { read: listener, at: 0 };
    this.#readers.add(reader);
    queueMicrotask(() => this.#deliver());
    if (!this.#over) {
      this._follow();
      this._look();
      this.#wait().catch(() => {});
    }
    return () => void this.#readers.delete(reader);
  }

  cancel(): Promise<void> {
    return quiet(this.#link.request("task.cancel", { id: this.id }, ({ task }) => this._changed(task)));
  }

  /** How it stands now. */
  info(): Promise<TaskInfo> {
    return this.#link.request("task.get", { id: this.id }, ({ task }) => task);
  }

  #wait(): Promise<TaskInfo> {
    return (this.#ended ??= this.#untilEnded().catch((error) => {
      this.#ended = undefined;
      throw error;
    }));
  }

  async #untilEnded(): Promise<TaskInfo> {
    for (;;) {
      const task: TaskInfo = await this.#link.request("task.get", { id: this.id, waitMs: WAIT_MS }, ({ task }) => {
        this._changed(task);
        return task;
      });
      if (hasEnded(task)) return task;
    }
  }

  /** @internal */
  _follow(): void {
    const same = this.#live.get(this.id);
    if (same) same.add(this);
    else this.#live.set(this.id, new Set([this]));
  }

  /** @internal */
  _changed(task: TaskInfo): void {
    // an answer from just before the last piece we heard says nothing new
    const old = !hasEnded(task) && this.#text.startsWith(task.text ?? "");
    if (task.text != null && !old) this.#replace(task.text);
    this.#deliver();
    if (!hasEnded(task)) return;
    this.#over = true;
    this.#live.get(this.id)?.delete(this);
    if (!this.#live.get(this.id)?.size) this.#live.delete(this.id);
  }

  /** @internal Asks for what is written so far, if somebody reads it. */
  _look(): void {
    if (this.#over || !this.#readers.size) return;
    this.#lookAgain = this.#looking;
    if (this.#looking) return;
    this.#looking = true;
    this.info()
      .then((task) => this._changed(task))
      .catch(() => {})
      .finally(() => {
        this.#looking = false;
        if (this.#lookAgain) this._look();
      });
  }

  #replace(text: string): void {
    const known = this.#text;
    let same = 0;
    while (same < known.length && same < text.length && known[same] === text[same]) same++;
    // not between the halves of one character
    if (same < known.length && /[\ud800-\udbff]/.test(known[same - 1] ?? "")) same--;
    this.#text = text;
    for (const reader of this.#readers) reader.at = Math.min(reader.at, same);
  }

  /** @internal */
  _wrote(at: number, text: string): void {
    const known = this.#text;
    // a gap: something was written while there was no connection
    if (at > known.length) return this._look();
    const overlap = Math.min(known.length - at, text.length);
    if (known.slice(at, at + overlap) !== text.slice(0, overlap)) {
      this.#text = known.slice(0, at) + text;
      for (const reader of this.#readers) reader.at = Math.min(reader.at, at);
    } else {
      this.#text += text.slice(overlap);
    }
    this.#deliver();
  }

  #deliver(): void {
    for (const reader of [...this.#readers]) {
      const { at } = reader;
      if (at >= this.#text.length) continue;
      reader.at = this.#text.length;
      callback(() => reader.read(this.#text.slice(at), at));
    }
  }
}

function hasEnded(task: TaskInfo): boolean {
  return task.state !== "queued" && task.state !== "running";
}

/** The tasks somebody here follows, by id. */
export class Tasks {
  #link: Link;
  #live = new Map<string, Set<Task<any>>>();

  constructor(link: Link) {
    this.#link = link;
  }

  async run(prompt: string, { schema, ...options }: RunOptions & { schema?: AnySchema }): Promise<Task<any>> {
    const folder = options.folder === undefined ? undefined : resolve(options.folder);
    const params = { ...options, prompt, folder, schema: schema && jsonSchema(schema) };
    return this.#link.request("task.run", params, ({ task }) => {
      const mine = this.get(task.id, schema);
      mine._follow();
      mine._changed(task);
      return mine;
    });
  }

  get(id: string, schema?: AnySchema): Task<any> {
    return new Task(this.#link, this.#live, id, schema);
  }

  changed({ task }: { task: TaskInfo }): void {
    for (const t of [...(this.#live.get(task.id) ?? [])]) t._changed(task);
  }

  /** Connected again. */
  back(): void {
    for (const same of this.#live.values()) for (const task of same) task._look();
  }

  wrote({ id, at, text }: { id: string; at: number; text: string }): void {
    for (const t of [...(this.#live.get(id) ?? [])]) t._wrote(at, text);
  }
}
