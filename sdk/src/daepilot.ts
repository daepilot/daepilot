import { DaepilotError, hasKind } from "./error.ts";
import type { ConnectionState, Link } from "./link.ts";
import { Listeners, quiet } from "./listeners.ts";
import { check } from "./options.ts";
import { Processes } from "./process.ts";
import type { Socket } from "./socket.ts";
import { Tasks, type AnySchema, type JsonSchema, type RunOptions, type StandardSchema, type Task } from "./task.ts";
import { VERSION } from "./version.ts";
import {
  PROTOCOL,
  type AgentInfo,
  type AgentWay,
  type Answer,
  type Approval,
  type ApprovalAsk,
  type Choice,
  type DaemonStatus,
  type DeviceInfo,
  type ExtensionInfo,
  type Grant,
  type Hello,
  type Invite,
  type LogLine,
  type RemoteInfo,
  type RemoteOptions,
  type TaskInfo,
} from "./wire.ts";

const REMOTE_OPTIONS: Record<keyof RemoteOptions, true> = { port: true, lan: true, relay: true, relayToken: true };
const HELLO_MS = 10_000;
const APPROVAL_WAIT_MS = 60_000;
const LOOK_MS = 50;
/** What is said of a kind of task that the daemon doesn't know. */
const TOO_OLD: AgentWay = { hold: "no", why: "This daepilot is older than such tasks." };

/** @internal `heard` gets the answer before any event that follows it. */
export function sayHello(socket: Socket, who: object, heard = (_: Hello) => {}): Promise<Hello> {
  const client = { name: "@daepilot/sdk", version: VERSION };
  const take = (hello: Hello) => (heard(hello), hello);
  return soon(socket.request("hello", { protocol: PROTOCOL, ...who, client }, take));
}

/** @internal For what is asked before the connection is in use: nothing else notices a silent daemon then. */
export async function soon<T>(answer: Promise<T>): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const late = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new DaepilotError("timeout", "the daemon doesn't answer")), HELLO_MS);
  });
  try {
    return await Promise.race([answer, late]);
  } finally {
    clearTimeout(timer);
  }
}

/** A connection to the daemon. It comes back by itself; what is asked meanwhile waits. */
export class Daepilot {
  /** Programs and terminals that outlive the app's window. Needs the `process` grant. */
  readonly process: Processes;
  readonly approvals: Approvals;
  /** Needs the `extension` grant. */
  readonly extensions: Extensions;
  /** Needs the `remote` grant. */
  readonly remote: Remote;
  #link: Link;
  #tasks: Tasks;
  #state: ConnectionState = "connecting";
  #onState = new Listeners<[state: ConnectionState, why?: DaepilotError]>();
  #onTask = new Listeners<[task: TaskInfo]>();

  /** @internal */
  constructor(link: Link) {
    this.#link = link;
    link.onState = (state, why) => {
      this.#state = state;
      if (state === "ended") this.#tasks.gone();
      // Those of a phone that was removed go on, and that one is `ended`.
      if ((state === "connecting" && why?.reason === "removed") || hasKind(why, "consent_denied")) this.process._removed();
      this.#onState.emit(state, why);
    };
    this.#tasks = new Tasks(link);
    this.process = new Processes(link);
    this.approvals = new Approvals(link);
    this.extensions = new Extensions(link);
    this.remote = new Remote(link);
    link.onBack = () => {
      this.process._back();
      this.#tasks.back();
      this.approvals._back();
    };
    link.onEvent = (method, params) => {
      switch (method) {
        case "process.output":
          return this.process._output(params);
        case "process.exit":
          return this.process._exit(params);
        case "process.changed":
          return this.process._changed(params.process);
        case "task.changed":
          this.#tasks.changed(params);
          return this.#onTask.emit(params.task);
        case "task.text":
          return this.#tasks.wrote(params);
        case "approval.requested":
          return this.approvals._asked(params.approval);
        case "approval.resolved":
          return this.approvals._settled(params.id, params.choice);
        case "extension.event":
          return this.extensions._event.emit(params.name, params.event, params.params);
        case "extension.changed":
          return this.extensions._changed.emit(params.extension);
      }
    };
  }

  get state(): ConnectionState {
    return this.#state;
  }

  /**
   * - `connected`: also after each reconnect. Events of the time between are not made up for, so lists the app shows are
   *   to be asked for again.
   * - `connecting`: with the error after each try that failed. Its `reason` says what the user did, if that is why:
   *   `stopped`, `remote_off`, or `removed`. An app that was stopped or removed stays so until it asks for something
   *   new, such as a task: then daepilot is started, or the user asked again.
   * - `ended`: it won't come back; `connect` makes a new one. With `closed` the app called `close()`; with
   *   `consent_denied` the user removed the app and said no when it asked again; with `unauthorized` and `removed` a
   *   device is no longer paired.
   */
  onState(listener: (state: ConnectionState, why?: DaepilotError) => void): () => void {
    return this.#onState.add(listener);
  }

  /** Gives the user's agent a task. With a `schema` the result is data that matches it, without one it is text. */
  run<T>(prompt: string, options: RunOptions & { schema: StandardSchema<T> }): Promise<Task<T>>;
  run<T = unknown>(prompt: string, options: RunOptions & { schema: JsonSchema }): Promise<Task<T>>;
  run(prompt: string, options?: RunOptions): Promise<Task>;
  run(prompt: string, options: RunOptions & { schema?: AnySchema } = {}): Promise<Task<any>> {
    return this.#tasks.run(prompt, options);
  }

  /** An earlier task of this app, also from before it was restarted. */
  task<T>(id: string, options: { schema: StandardSchema<T> }): Task<T>;
  task<T = string>(id: string, options?: { schema?: JsonSchema }): Task<T>;
  task(id: string, options: { schema?: AnySchema } = {}): Task<any> {
    return this.#tasks.get(id, options.schema);
  }

  /** This app's tasks, newest first. */
  tasks(): Promise<TaskInfo[]> {
    return this.#link.request("task.list", {}, ({ tasks }) => tasks);
  }

  /**
   * Each change of state of any of this app's tasks, also of those that another copy of it or a phone gave. What
   * changed while there was no connection isn't made up for: ask `tasks()` when it is there again.
   */
  onTask(listener: (task: TaskInfo) => void): () => void {
    return this.#onTask.add(listener);
  }

  /** The agents daepilot knows, installed or not. */
  agents(): Promise<AgentInfo[]> {
    const known = (agent: object) => ({ readOnly: TOO_OLD, forks: false, ...agent }) as AgentInfo;
    return this.#link.request("agent.list", {}, ({ agents }) => agents.map(known));
  }

  status(): Promise<DaemonStatus> {
    return this.#link.request("daemon.status");
  }

  /**
   * Opens a page in the user's browser with all apps that use daepilot, what they run and how much, and the paired
   * devices. The user can stop and remove them there. `unsupported` when no browser can be opened.
   */
  openDashboard(): Promise<void> {
    return this.#link.request("dashboard.open", {}, () => {});
  }

  /** Ends the connection. Tasks and kept processes go on. */
  close(): Promise<void> {
    return this.#link.close();
  }
}

/** Questions that wait for a yes. Asking and answering need the `process` grant. */
export class Approvals {
  #requested = new Listeners<[approval: Approval]>();
  #resolved = new Listeners<[id: string, choice: Choice]>();
  #onWaiting = new Listeners<[waiting: Approval[]]>();
  /** Those that wait, once somebody wants to know. */
  #waiting: Map<string, Approval> | undefined;
  #link: Link;

  /** @internal */
  constructor(link: Link) {
    this.#link = link;
  }

  list(): Promise<Approval[]> {
    return this.#link.request("approval.list", {}, ({ approvals }) => approvals);
  }

  async ask(ask: ApprovalAsk): Promise<Question> {
    const { id } = await this.#link.request("approval.ask", ask, ({ approval }) => approval as Approval);
    return {
      id,
      answer: async () => {
        for (;;) {
          const { choice } = await this.#link.request("approval.wait", { id, waitMs: APPROVAL_WAIT_MS });
          if (choice) return choice;
        }
      },
      withdraw: () => quiet(this.#link.request("approval.withdraw", { id }, () => {})),
    };
  }

  /** `not_found` when it was answered elsewhere, or nobody waits any more. */
  answer(id: string, choice: Answer): Promise<void> {
    return quiet(this.#link.request("approval.answer", { id, choice }, () => {}));
  }

  /** All that wait for an answer, the oldest first: now, after every change, and after the connection was lost. */
  onWaiting(listener: (waiting: Approval[]) => void): () => void {
    const stop = this.#onWaiting.add(listener);
    this.#look();
    return stop;
  }

  /** Each new one, not those that wait already. */
  onRequested(listener: (approval: Approval) => void): () => void {
    return this.#requested.add(listener);
  }

  onResolved(listener: (id: string, choice: Choice) => void): () => void {
    return this.#resolved.add(listener);
  }

  /** The answer comes in order with the events, so what they add to it is right. */
  #look(): void {
    const take = ({ approvals }: { approvals: Approval[] }) => {
      this.#waiting = new Map(approvals.map((approval) => [approval.id, approval]));
      this.#tell();
    };
    void quiet(this.#link.request("approval.list", {}, take));
  }

  #tell(): void {
    this.#onWaiting.emit([...this.#waiting!.values()]);
  }

  /** @internal */
  _asked(approval: Approval): void {
    if (this.#waiting?.set(approval.id, approval)) this.#tell();
    this.#requested.emit(approval);
  }

  /** @internal */
  _settled(id: string, choice: Choice): void {
    if (this.#waiting?.delete(id)) this.#tell();
    this.#resolved.emit(id, choice);
  }

  /** @internal Connected again. */
  _back(): void {
    if (this.#onWaiting.size) this.#look();
  }
}

export interface Question {
  id: string;
  /** Waits for the answer. */
  answer(): Promise<Choice>;
  withdraw(): Promise<void>;
}

/** Programs the daemon keeps running while the app is closed. */
export class Extensions {
  /** @internal */
  readonly _event = new Listeners<[name: string, event: string, params: any]>();
  /** @internal */
  readonly _changed = new Listeners<[extension: ExtensionInfo]>();
  #link: Link;

  /** @internal */
  constructor(link: Link) {
    this.#link = link;
  }

  /**
   * From a folder with a `daepilot.json`. The user is asked to agree, each time; with `ifChanged` only when a file is
   * another one than those installed, so an app can call it whenever it starts. Done when it runs, or has an `error`,
   * or stays `stopped`: without `autostart`, and after a `stop`.
   */
  install(folder: string, { ifChanged = false }: { ifChanged?: boolean } = {}): Promise<ExtensionInfo> {
    return this.#begin("extension.install", { path: this.#link.folder(folder), ifChanged });
  }

  remove(name: string): Promise<void> {
    return this.#link.request("extension.remove", { name }, () => {});
  }

  list(): Promise<ExtensionInfo[]> {
    return this.#link.request("extension.list", {}, ({ extensions }) => extensions);
  }

  /** The last lines of what it wrote, and when and why it started and ended. Also from before an update. */
  log(name: string, { lines = 200 }: { lines?: number } = {}): Promise<LogLine[]> {
    return this.#link.request("extension.log", { name, lines }, (log) => log.lines);
  }

  /** Done when it runs, or has an `error`. */
  start(name: string): Promise<ExtensionInfo> {
    return this.#begin("extension.start", { name });
  }

  stop(name: string): Promise<ExtensionInfo> {
    return this.#link.request("extension.stop", { name }, ({ extension }) => extension);
  }

  /**
   * Asks the extension itself. While it starts this waits, up to a minute, and then up to a minute for the answer.
   * `unsupported` when it doesn't run and won't by itself; `interrupted` when it ended before it answered.
   */
  call<T = unknown>(name: string, method: string, params: unknown = {}): Promise<T> {
    return this.#link.request("extension.call", { name, method, params });
  }

  /** What the extension sends with `emit`. What it sends while the app isn't connected is lost. */
  onEvent(listener: (name: string, event: string, params: any) => void): () => void {
    return this._event.add(listener);
  }

  /** An extension's state, error or version is another one now. Not for one that was removed. */
  onChanged(listener: (extension: ExtensionInfo) => void): () => void {
    return this._changed.add(listener);
  }

  /** The daemon gives it 30 s to start, and then says what is wrong. */
  async #begin(method: string, params: object): Promise<ExtensionInfo> {
    let extension: ExtensionInfo = await this.#link.request(method, params, (result) => result.extension);
    while (extension.state === "starting" && !extension.error) {
      await new Promise((done) => setTimeout(done, LOOK_MS));
      const now = (await this.list()).find(({ name }) => name === extension.name);
      if (!now) throw new DaepilotError("not_found", `${extension.name} was removed`);
      extension = now;
    }
    return extension;
  }
}

/** The user's other devices. On or off for all apps together. */
export class Remote {
  #link: Link;

  /** @internal */
  constructor(link: Link) {
    this.#link = link;
  }

  /** The user is asked to agree the first time, and again for other options, which take the place of the old. */
  async enable(options: RemoteOptions = {}): Promise<RemoteInfo> {
    check("remote.enable", options, REMOTE_OPTIONS);
    return this.#link.request("remote.enable", options, ({ remote }) => remote);
  }

  /** Closes every device's connection. They stay paired; `lan` and `relay` are to be given again to `enable`. */
  disable(): Promise<RemoteInfo> {
    return this.#link.request("remote.disable", {}, ({ remote }) => remote);
  }

  status(): Promise<RemoteInfo> {
    return this.#link.request("remote.status", {}, ({ remote }) => remote);
  }

  /** What pairs one device, once and within minutes; for a phone, show `link` as a QR code. A new one replaces the app's last. */
  invite(grants: Grant[]): Promise<Invite> {
    return this.#link.request("remote.invite", { grants });
  }

  devices(): Promise<DeviceInfo[]> {
    return this.#link.request("device.list", {}, ({ devices }) => devices);
  }

  removeDevice(id: string): Promise<void> {
    return this.#link.request("device.remove", { id }, () => {});
  }
}
