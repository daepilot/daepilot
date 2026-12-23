export { connect } from "./client.ts";
export type { Approvals, ConnectOptions, Daepilot, Extensions, Question, Remote } from "./client.ts";
export { DaepilotError } from "./error.ts";
export type { ErrorKind } from "./error.ts";
export { extension } from "./extension.ts";
export type { Extension, ExtensionOptions } from "./extension.ts";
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
  ProcessInfo,
  RemoteInfo,
  TaskInfo,
  TaskState,
  TerminalSize,
} from "./wire.ts";
