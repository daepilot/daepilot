/** The messages of docs/protocol.md, mirrored by hand from protocol/src/lib.rs. */

export const PROTOCOL = 1;

/** What the user lets an app do. Asked once, in a system dialog. */
export type Grant = "run" | "folder" | "process" | "extension" | "remote";

export interface Hello {
  protocol: number;
  version: string;
  app: string;
  grants: Grant[];
  /** For a device: where the daemon is now, best first. */
  urls?: string[];
}

export interface DaemonStatus {
  version: string;
  protocol: number;
  pid: number;
  startedAt: number;
  connections: number;
  busy: number;
  draining: boolean;
  /** Why nobody can be asked for consent there (no screen, say), so that it is always denied. */
  cannotAsk?: string | null;
}

export interface TerminalSize {
  cols: number;
  rows: number;
}

/**
 * `exited`: by itself. `stopped`: the app had it asked to, and it did in time. `killed`: the app had it killed, or nobody was attached to it any more.
 * `daemon`: the daemon was stopped.
 */
export type ProcessEnd = "exited" | "stopped" | "killed" | "daemon";

export interface ProcessInfo {
  name: string;
  /** This run of it: a later process of the same name has another id. */
  id: string;
  pid: number | null;
  command: string[];
  folder: string | null;
  terminal: TerminalSize | null;
  keep: boolean;
  startedAt: number;
  running: boolean;
  exitCode: number | null;
  /** Why it ended. null: it runs. Missing: the daemon is older than this. */
  end?: ProcessEnd | null;
  /** Nothing it started is left either; null: can't tell. */
  treeGone: boolean | null;
  attached: number;
  /** Per stream: the offset of the oldest byte still kept, and of the next byte. */
  kept: [oldest: number, next: number][];
}

export type TaskState = "queued" | "running" | "done" | "failed" | "cancelled";

export interface TaskInfo {
  id: string;
  /** What the app gave it. */
  label: string | null;
  agent: string;
  state: TaskState;
  createdAt: number;
  endedAt: number | null;
  text: string | null;
  data: unknown;
  error: { kind: string; message: string } | null;
}

export interface AgentInfo {
  id: string;
  name: string;
  installed: boolean;
  version: string | null;
  /** null: can't tell without running it. */
  loggedIn: boolean | null;
  /** Tasks without a folder. */
  answers: AgentWay;
  /** Tasks in a folder. */
  folder: AgentWay;
  /** Tasks in a folder with `readOnly`. `no` with a daemon that is older than those. */
  readOnly: AgentWay;
  /**
   * You can go on from the same task twice, for two different ways. false: its conversation only gets longer, and the
   * second way knows what was said in the first. Also with a daemon that is too old to say it.
   */
  forks: boolean;
}

/** How far an agent can be held to what a task promises. */
export interface AgentWay {
  /** `loose`: not to all of it, so it runs only with `loose: true`. `no`: it can't do such a task. */
  hold: "strict" | "loose" | "no";
  /** What it can't be held to, for people. null: strict. */
  why: string | null;
}

export interface ApprovalAsk {
  tool: string;
  input: unknown;
  canAlways?: boolean;
  /** The asker's own data, given back untouched. */
  context?: unknown;
}

export interface Approval extends ApprovalAsk {
  id: string;
  /** The task it belongs to, when the daemon asks for one. */
  task: string | null;
  /** `dialog`: only the person at the computer, in the system's own dialog. The app shows no buttons then. */
  answeredBy: "app" | "dialog";
  askedAt: number;
}

export type Answer = "allow" | "always" | "deny";
/** `withdrawn`: nobody waits for the answer any more. */
export type Choice = Answer | "withdrawn";

export interface ExtensionInfo {
  name: string;
  version: string;
  app: string;
  state: "stopped" | "starting" | "running" | "failed";
  error: string | null;
  /** Why it ended last, or didn't start, since the daemon started. Stays when it runs again. */
  lastError?: { at: number; message: string } | null;
  grants: Grant[];
  /** The folder it keeps things in, as `Extension.data`. */
  data?: string;
  /** It has `autostart`, and the daemon starts when the user logs in. False: it waits until an app is opened. */
  startsAtLogin?: boolean;
}

/** A line of an extension's log. */
export interface LogLine {
  at: number;
  /** `daepilot`: what the daemon did with it, and why. */
  from: "stdout" | "stderr" | "daepilot";
  text: string;
}

/** The ways in for devices. The computer's Tailscale addresses always are one. What is left out stays as it is. */
export interface RemoteOptions {
  /** Without it the daemon picks one, and keeps it. */
  port?: number;
  /** Also from the network the computer is in, at its private addresses. */
  lan?: boolean;
  /** Also through this `daepilot-relay`: its address, `wss://…`. null: through none any more. */
  relay?: string | null;
  /** For a relay that takes only daemons that know it. */
  relayToken?: string;
}

export interface RemoteInfo {
  enabled: boolean;
  /** Best first. */
  urls: string[];
  /** The daemon's public key, by which a device knows it. */
  key: string;
  lan: boolean;
  relay: { url: string; connected: boolean } | null;
}

export interface Invite {
  code: string;
  expiresAt: number;
  urls: string[];
  key: string;
  /** All of it in one text, for `pair` in `@daepilot/sdk/device`. */
  link: string;
}

export interface DeviceInfo {
  id: string;
  app: string;
  name: string;
  grants: Grant[];
  pairedAt: number;
  seenAt: number | null;
  connected: boolean;
}
