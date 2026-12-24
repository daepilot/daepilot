export { connect } from "./client.ts";
export type { ConnectOptions } from "./client.ts";
export type { Approvals, Daepilot, Extensions, Question, Remote } from "./daepilot.ts";
export { DaepilotError, hasKind } from "./error.ts";
export type { ErrorKind, Reason } from "./error.ts";
export { extension } from "./extension.ts";
export type { Extension, ExtensionOptions } from "./extension.ts";
export type { ConnectionState } from "./link.ts";
export type { Output, Process, Processes, StartOptions } from "./process.ts";
export type { JsonSchema, RunOptions, StandardSchema, Task } from "./task.ts";
export { VERSION } from "./version.ts";
export type {
  AgentInfo,
  AgentWay,
  Answer,
  Approval,
  ApprovalAsk,
  Choice,
  DaemonStatus,
  DeviceInfo,
  ExtensionInfo,
  Grant,
  Invite,
  LogLine,
  ProcessEnd,
  ProcessInfo,
  RemoteInfo,
  RemoteOptions,
  TaskInfo,
  TaskState,
  TerminalSize,
} from "./wire.ts";
