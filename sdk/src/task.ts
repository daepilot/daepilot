import { DaepilotError, hasKind } from "./error.ts";
import type { Link } from "./link.ts";
import { callback, Listeners, quiet } from "./listeners.ts";
import { check, invalid } from "./options.ts";
import { fromWire } from "./socket.ts";
import { cancellable } from "./sleep.ts";
import type { TaskInfo, TaskState } from "./wire.ts";

const WAIT_MS = 60_000;
/** The daemon refuses more than 256 slow requests of a connection at once: this many short ones, and as many waits. */
const AT_ONCE = 100;

/** Lets `AT_ONCE` run at a time, the rest in the order they came. */
class Turns {
  #free = AT_ONCE;
  #next: (() => void)[] = [];

  async take<R>(run: () => R | Promise<R>): Promise<R> {
    if (this.#free > 0) this.#free--;
    else await new Promise<void>((turn) => this.#next.push(turn));
    try {
      return await run();
    } finally {
      const next = this.#next.shift();
      if (next) next();
      else this.#free++;
    }
  }
}

/** What the tasks of one connection share. */
interface Shared {
  link: Link;
  /** The tasks somebody here follows, by id. */
  live: Map<string, Set<Task<any>>>;
  asks: Turns;
  waits: Turns;
}

export interface RunOptions {
  /** Instructions that come before the prompt. */
  system?: string;
  /** An `id` of `agents()`. Without it: the first one installed that does this task strictly. */
  agent?: string;
  model?: string;
  /** The folder it may work in (needs the `folder` grant). Without it, it only answers. */
  folder?: string;
  /**
   * It may only read in `folder`: whatever else the agent wants is refused, and nobody is asked. How far each agent can
   * be held to that says `readOnly` in `AgentInfo`. A daemon that is too old for it runs nothing: `unknown_method`.
   */
  readOnly?: boolean;
  /** The id of an earlier task whose conversation goes on. */
  continue?: string;
  /**
   * Takes an agent that does this task only loosely, see `AgentInfo`. The user is asked once, in a system dialog, and
   * `run` waits for that; a no is `consent_denied`.
   */
  loose?: boolean;
  /**
   * Your own mark on it, at most 200 characters: it comes back in `TaskInfo`, so you know the task by it in `tasks()`.
   * The agent isn't told.
   */
  label?: string;
  /** Before your app's other tasks that wait, for what the user is waiting for. One that runs isn't interrupted. */
  first?: boolean;
  /** Cancels the task when it is aborted. `run`, if it is still waiting, or else `result` fails with `cancelled`. */
  signal?: AbortSignal;
}

const OPTIONS: Record<keyof RunOptions | "schema", true> = {
  system: true,
  agent: true,
  model: true,
  folder: true,
  readOnly: true,
  continue: true,
  loose: true,
  label: true,
  first: true,
  signal: true,
  schema: true,
};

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

/** Those of draft 2020-12, and `definitions` from before. */
const KEYWORDS = new Set(
  `$schema $id $ref $anchor $dynamicRef $dynamicAnchor $defs $comment $vocabulary definitions
  title description default examples deprecated readOnly writeOnly type enum const
  allOf anyOf oneOf not if then else dependentSchemas dependentRequired
  properties patternProperties additionalProperties unevaluatedProperties propertyNames required minProperties maxProperties
  items prefixItems contains minContains maxContains unevaluatedItems minItems maxItems uniqueItems
  minimum maximum exclusiveMinimum exclusiveMaximum multipleOf minLength maxLength pattern format
  contentEncoding contentMediaType contentSchema`.split(/\s+/),
);

function jsonSchema(schema: AnySchema): JsonSchema {
  if (!schema || !["object", "function"].includes(typeof schema)) {
    throw invalid(`schema: a schema of zod or a JSON Schema is expected, not ${JSON.stringify(schema)}`);
  }
  if (!isStandard(schema)) {
    // JSON Schema passes over a keyword it doesn't know: this would allow any answer.
    const names = Object.keys(schema);
    const field = names.find((name) => isObject(schema[name]) && "~standard" in schema[name]);
    const wrong = field ?? (names.some((name) => KEYWORDS.has(name)) ? undefined : names[0]);
    if (wrong !== undefined) throw invalid(`schema: "${wrong}" is no keyword of JSON Schema: did you forget z.object(…) around it?`);
    return schema;
  }
  if (!schema["~standard"].jsonSchema) {
    throw invalid("schema: this one can't give its JSON Schema: pass a JSON Schema instead");
  }
  return schema["~standard"].jsonSchema.input({ target: "draft-2020-12" });
}

const isObject = (value: unknown): value is object => typeof value === "object" && value !== null;

interface Reader {
  read: (text: string, added: string) => void;
  /** How much of the text it has. */
  at: number;
}

export class Task<T = string> {
  readonly id: string;
  #shared: Shared;
  #schema: AnySchema | undefined;
  #ended: Promise<TaskInfo> | undefined;
  /** The answer as far as it is known. */
  #text = "";
  #readers = new Set<Reader>();
  #state: TaskState | undefined;
  #onState = new Listeners<[state: TaskState]>();
  #final: TaskInfo | undefined;
  #finish!: (task: TaskInfo) => void;
  /** Told by an event, maybe before its turn to wait comes. */
  #finished = new Promise<TaskInfo>((done) => (this.#finish = done));
  #looking = false;
  #lookAgain = false;
  /** The app's: aborted when the task is to end. */
  #signal: AbortSignal | undefined;
  #unbind = () => {};

  /** @internal */
  constructor(shared: Shared, id: string, schema?: AnySchema) {
    this.#shared = shared;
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
   * The answer as it is written: each time all of it so far, and what was added since the last time. An agent starts
   * its answer over when it has used a tool: `added` is then the whole text again.
   */
  onText(listener: (text: string, added: string) => void): () => void {
    const reader = { read: listener, at: 0 };
    this.#readers.add(reader);
    queueMicrotask(() => this.#deliver());
    if (!this.#final) {
      this._look();
      this.#wait().catch(() => {});
    }
    return () => void this.#readers.delete(reader);
  }

  /** How it stands, now and after each change: `queued` while others are before it, `running`, and how it ended. */
  onState(listener: (state: TaskState) => void): () => void {
    let told: TaskState | undefined;
    const tell = (state: TaskState) => {
      if (state !== told) listener((told = state));
    };
    const stop = this.#onState.add(tell);
    if (this.#state) queueMicrotask(() => callback(() => tell(this.#state!)));
    if (!this.#final) {
      this._look();
      this.#wait().catch(() => {});
    }
    return stop;
  }

  cancel(): Promise<void> {
    return quiet(this.#shared.link.request("task.cancel", { id: this.id }, ({ task }) => this._changed(task)));
  }

  /** How it stands now. */
  info(): Promise<TaskInfo> {
    return this.#shared.asks.take(() => this.#shared.link.request("task.get", { id: this.id }, ({ task }) => task));
  }

  #wait(): Promise<TaskInfo> {
    if (!this.#final) this._follow();
    return (this.#ended ??= Promise.race([this.#finished, this.#untilEnded()]).catch((error) => {
      this.#ended = undefined;
      throw error;
    }));
  }

  async #untilEnded(): Promise<TaskInfo> {
    const { link, waits } = this.#shared;
    while (!this.#final) {
      await waits.take(() => {
        if (this.#final) return;
        return link.request("task.get", { id: this.id, waitMs: WAIT_MS }, ({ task }) => this._changed(task));
      });
    }
    return this.#final;
  }

  /** @internal */
  _endsWith(signal: AbortSignal): void {
    if (this.#final) return;
    const cancel = () => void this.cancel();
    signal.addEventListener("abort", cancel);
    this.#signal = signal;
    this.#unbind = () => signal.removeEventListener("abort", cancel);
    if (signal.aborted) cancel();
  }

  /** @internal Connected again. */
  _back(): void {
    // It may have been given up for longer than a request waits for a connection.
    if (this.#signal?.aborted) void this.cancel();
    else this._look();
  }

  /** @internal There won't be a connection again. */
  _gone(): void {
    this.#unbind();
  }

  /** @internal */
  _follow(): void {
    const { live } = this.#shared;
    const same = live.get(this.id);
    if (same) same.add(this);
    else live.set(this.id, new Set([this]));
  }

  /** @internal */
  _changed(task: TaskInfo): void {
    // an answer from just before the last piece we heard says nothing new
    const old = !hasEnded(task) && this.#text.startsWith(task.text ?? "");
    if (task.text != null && !old) this.#replace(task.text);
    this.#deliver();
    this.#moved(task.state);
    if (!hasEnded(task)) return;
    this.#final = task;
    this.#finish(task);
    this.#unbind();
    const { live } = this.#shared;
    live.get(this.id)?.delete(this);
    if (!live.get(this.id)?.size) live.delete(this.id);
  }

  /** An answer may be from before the last event: it never goes back. */
  #moved(state: TaskState): void {
    if (this.#final || state === this.#state || (state === "queued" && this.#state)) return;
    this.#state = state;
    this.#onState.emit(state);
  }

  /** @internal Asks how it stands, if somebody wants to know. */
  _look(): void {
    if (this.#final || !(this.#readers.size || this.#onState.size || this.#signal)) return;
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
    this.#text = text;
    // Only less white space at the end is nothing to tell.
    if (!text.startsWith(known) && text !== known.trimEnd()) this.#over();
  }

  #over(): void {
    for (const reader of this.#readers) reader.at = 0;
  }

  /** @internal */
  _wrote(at: number, text: string): void {
    const known = this.#text;
    // a gap: something was written while there was no connection
    if (at > known.length) return this._look();
    const overlap = Math.min(known.length - at, text.length);
    if (known.slice(at, at + overlap) !== text.slice(0, overlap)) {
      this.#text = known.slice(0, at) + text;
      this.#over();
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
      const text = this.#text;
      callback(() => reader.read(text, text.slice(at)));
    }
  }
}

function hasEnded(task: TaskInfo): boolean {
  return task.state !== "queued" && task.state !== "running";
}

export class Tasks {
  #shared: Shared;

  constructor(link: Link) {
    this.#shared = { link, live: new Map(), asks: new Turns(), waits: new Turns() };
  }

  async run(prompt: string, given: RunOptions & { schema?: AnySchema }): Promise<Task<any>> {
    check("run", given, OPTIONS);
    const { schema, signal, ...options } = given;
    const { link, asks } = this.#shared;
    const folder = options.folder === undefined ? undefined : link.folder(options.folder);
    const params = { ...options, prompt, folder, schema: schema === undefined ? undefined : jsonSchema(schema) };
    const take = ({ task }: { task: TaskInfo }) => {
      const mine = this.get(task.id, schema);
      mine._follow();
      mine._changed(task);
      // It may begin a moment after nobody waits for it any more.
      if (signal) mine._endsWith(signal);
      return mine;
    };
    // A method of its own: an older daemon would pass over the option, and let the agent write.
    const method = options.readOnly ? "task.runReadOnly" : "task.run";
    try {
      return await cancellable(signal, () => asks.take(() => link.request(method, params, take, signal)));
    } catch (error) {
      if (!options.readOnly || !hasKind(error, "unknown_method")) throw error;
      throw new DaepilotError("unknown_method", "run: the daepilot that runs is older than `readOnly`, so the task wasn't started");
    }
  }

  get(id: string, schema?: AnySchema): Task<any> {
    return new Task(this.#shared, id, schema);
  }

  changed({ task }: { task: TaskInfo }): void {
    for (const t of [...(this.#shared.live.get(task.id) ?? [])]) t._changed(task);
  }

  /** Connected again. */
  back(): void {
    for (const task of this.#live()) task._back();
  }

  /** Not connected again. */
  gone(): void {
    for (const task of this.#live()) task._gone();
  }

  #live(): Task<any>[] {
    return [...this.#shared.live.values()].flatMap((same) => [...same]);
  }

  wrote({ id, at, text }: { id: string; at: number; text: string }): void {
    for (const t of [...(this.#shared.live.get(id) ?? [])]) t._wrote(at, text);
  }
}
