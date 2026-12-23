import { resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { daemonToken, reach, readToken, saveToken } from "./daemon.ts";
import { DaepilotError, hasKind } from "./error.ts";
import { Link, type Dial } from "./link.ts";
import { Listeners, quiet } from "./listeners.ts";
import { Processes } from "./process.ts";
import { Socket } from "./socket.ts";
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
  type TaskInfo,
} from "./wire.ts";

const HELLO_MS = 10_000;
/** A daemon that restarts gets this long to come back by itself before it is started from here. */
const RESTART_MS = 1_500;
/** How long another copy of the app may take to save the token it was given. */
const OTHER_COPY_MS = 2_000;
const APPROVAL_WAIT_MS = 60_000;

export interface ConnectOptions {
  /** The app's id: 1 to 64 of `a-z 0-9 . _ -`. */
  app: string;
  /** What the user sees, at most 60 characters. */
  name: string;
  /** What the app may do. The user is asked once, and again when it wants more. Default: `["run"]`. */
  grants?: Grant[];
  /**
   * The `daepilot` program the app brings, as a full path. Needed only when the app is packed in a way that
   * `@daepilot/bin-<platform>-<arch>` isn't found in, or can't be run from: bundled into one file, or in an Electron
   * `app.asar`. Ship `bin/daepilot` (`daepilot.exe` on Windows) of that package beside the app, in Electron with
   * `asarUnpack` or `extraResources`, and give its path there.
   */
  program?: string;
}

/**
 * Connects to the daemon, installing and starting it when it isn't there. The first time, the user is asked to agree.
 */
export async function connect({ app, name, grants = ["run"], program }: ConnectOptions): Promise<Daepilot> {
  // Checked here because the id becomes a file name.
  if (!/^[a-z0-9._-]{1,64}$/.test(app) || /^\.+$/.test(app)) {
    throw new DaepilotError("invalid", `not an app id: "${app}" (use 1 to 64 of a-z 0-9 . _ -)`);
  }
  const link = new Link(dialAsApp(app, name, grants, program));
  const daepilot = new Daepilot(link);
  await link.start();
  return daepilot;
}

function dialAsApp(app: string, name: string, grants: Grant[], program: string | undefined): Dial {
  return async (handlers, signal, downMs, stopped) => {
    const start = !stopped && (downMs === 0 || downMs > RESTART_MS);
    const open = () => reach(start, handlers, signal, program);
    let wanted = grants;
    let refused: string | undefined;
    for (let registered = false; ; registered = true) {
      for (let token = await readToken(app); token; token = await otherToken(app, refused)) {
        const socket = await open();
        try {
          const { grants: has } = await sayHello(socket, { app, token });
          if (registered || grants.every((g) => has.includes(g))) return socket;
          // With what it has: else two copies that want different things would take it from each other for ever.
          wanted = [...new Set([...has, ...grants])];
          void socket.close();
          break;
        } catch (error) {
          void socket.close();
          if (!hasKind(error, "unauthorized")) throw error;
          refused = token;
        }
      }
      if (registered) throw new DaepilotError("unauthorized", "the daemon refuses the token it just gave");
      const socket = await open();
      try {
        const params = { daemonToken: await daemonToken(), app, name, grants: wanted };
        const { token } = await socket.request("app.register", params);
        await saveToken(app, token);
      } finally {
        void socket.close();
      }
    }
  };
}

/**
 * The token that replaces a refused one. Registering replaces the token of every running copy of the app, so another
 * copy may be about to save the new one: asking the user again would shut that copy out in turn.
 */
async function otherToken(app: string, refused: string | undefined): Promise<string | undefined> {
  for (const end = performance.now() + OTHER_COPY_MS; performance.now() < end; await sleep(50)) {
    const token = await readToken(app);
    if (token && token !== refused) return token;
  }
  return undefined;
}

/** @internal */
export async function sayHello(socket: Socket, who: object): Promise<Hello> {
  let timer: NodeJS.Timeout | undefined;
  const late = new Promise<never>((_, reject) => {
    timer = setTimeout(() => reject(new DaepilotError("timeout", "the daemon doesn't answer")), HELLO_MS);
  });
  const client = { name: "@daepilot/sdk", version: VERSION };
  try {
    return await Promise.race([socket.request<Hello>("hello", { protocol: PROTOCOL, ...who, client }), late]);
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

  /** @internal */
  constructor(link: Link) {
    this.#link = link;
    this.#tasks = new Tasks(link);
    this.process = new Processes(link);
    this.approvals = new Approvals(link);
    this.extensions = new Extensions(link);
    this.remote = new Remote(link);
    link.onBack = () => {
      this.process._back();
      this.#tasks.back();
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
          return this.approvals._requested.emit(params.approval);
        case "approval.resolved":
          return this.approvals._resolved.emit(params.id, params.choice);
        case "extension.event":
          return this.extensions._event.emit(params.name, params.event, params.params);
      }
    };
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
  /** @internal */
  readonly _requested = new Listeners<[approval: Approval]>();
  /** @internal */
  readonly _resolved = new Listeners<[id: string, choice: Choice]>();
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

  onRequested(listener: (approval: Approval) => void): () => void {
    return this._requested.add(listener);
  }

  onResolved(listener: (id: string, choice: Choice) => void): () => void {
    return this._resolved.add(listener);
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
    return this.#link.request("extension.install", { path: resolve(folder) }, ({ extension }) => extension);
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

  /** The user is asked to agree the first time. */
  enable(options: { port?: number } = {}): Promise<RemoteInfo> {
    return this.#link.request("remote.enable", options, ({ remote }) => remote);
  }

  disable(): Promise<RemoteInfo> {
    return this.#link.request("remote.disable", {}, ({ remote }) => remote);
  }

  status(): Promise<RemoteInfo> {
    return this.#link.request("remote.status", {}, ({ remote }) => remote);
  }

  /** A code that pairs one device. A new one replaces the app's last. */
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
