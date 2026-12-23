import { DaepilotError } from "./error.ts";
import type { ConnectionState, Link } from "./link.ts";
import { Listeners, quiet } from "./listeners.ts";
import { Processes } from "./process.ts";
import type { Socket } from "./socket.ts";
import { Tasks, type AnySchema, type JsonSchema, type RunOptions, type StandardSchema, type Task } from "./task.ts";
import { VERSION } from "./version.ts";
import {
  PROTOCOL,
  type AgentInfo,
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
  type RemoteInfo,
  type RemoteOptions,
  type TaskInfo,
} from "./wire.ts";

const HELLO_MS = 10_000;
const APPROVAL_WAIT_MS = 60_000;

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

  /** @internal */
  constructor(link: Link) {
    this.#link = link;
    link.onState = (state, why) => {
      this.#state = state;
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
        case "task.changed":
          return this.#tasks.changed(params);
        case "task.text":
          return this.#tasks.wrote(params);
        case "approval.requested":
          return this.approvals._asked(params.approval);
        case "approval.resolved":
          return this.approvals._settled(params.id, params.choice);
        case "extension.event":
          return this.extensions._event.emit(params.name, params.event, params.params);
      }
    };
  }

  get state(): ConnectionState {
    return this.#state;
  }

  /**
   * - `connected`: also after each reconnect. Events of the time between are not made up for, so lists the app shows are
   *   to be asked for again.
   * - `connecting`: with the reason after each try that failed.
   * - `ended`: it won't come back. With `closed` the app called `close()`; with `consent_denied` the user removed the
   *   app and said no when it asked again; with `unauthorized` a device is no longer paired.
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

  /** The agents daepilot knows, installed or not. */
  agents(): Promise<AgentInfo[]> {
    return this.#link.request("agent.list", {}, ({ agents }) => agents);
  }

  status(): Promise<DaemonStatus> {
    return this.#link.request("daemon.status");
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

  answer(id: string, choice: Answer): Promise<void> {
    return this.#link.request("approval.answer", { id, choice }, () => {});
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
  #link: Link;

  /** @internal */
  constructor(link: Link) {
    this.#link = link;
  }

  /** From a folder with a `daepilot.json`. The user is asked to agree. */
  install(folder: string): Promise<ExtensionInfo> {
    return this.#link.request("extension.install", { path: this.#link.folder(folder) }, ({ extension }) => extension);
  }

  remove(name: string): Promise<void> {
    return this.#link.request("extension.remove", { name }, () => {});
  }

  list(): Promise<ExtensionInfo[]> {
    return this.#link.request("extension.list", {}, ({ extensions }) => extensions);
  }

  start(name: string): Promise<ExtensionInfo> {
    return this.#link.request("extension.start", { name }, ({ extension }) => extension);
  }

  stop(name: string): Promise<ExtensionInfo> {
    return this.#link.request("extension.stop", { name }, ({ extension }) => extension);
  }

  /** Asks the extension itself. `unsupported` while it isn't connected. */
  call<T = unknown>(name: string, method: string, params: unknown = {}): Promise<T> {
    return this.#link.request("extension.call", { name, method, params });
  }

  onEvent(listener: (name: string, event: string, params: any) => void): () => void {
    return this._event.add(listener);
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
  enable(options: RemoteOptions = {}): Promise<RemoteInfo> {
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
