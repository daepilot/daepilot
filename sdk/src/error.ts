/** Why something failed. The last three come from the SDK itself, the rest from the daemon. */
export type ErrorKind =
  | "invalid"
  | "unknown_method"
  | "unauthorized"
  | "forbidden"
  | "not_found"
  | "exists"
  | "consent_denied"
  | "draining"
  | "agent_missing"
  | "agent_login"
  | "agent_limit"
  | "agent_failed"
  | "bad_answer"
  | "cancelled"
  | "interrupted"
  | "timeout"
  | "unsupported"
  | "internal"
  /** daepilot isn't installed, or its daemon doesn't start */
  | "daemon_missing"
  /** the connection was lost before the answer came: it may or may not have been done */
  | "disconnected"
  /** `close()` was called */
  | "closed";

/** What the user did so that there is no connection. */
export type Reason =
  /** stopped daepilot */
  | "stopped"
  /** turned remote access off: this is a device */
  | "remote_off"
  /** removed the app, or this device */
  | "removed";

export class DaepilotError extends Error {
  override readonly name = "DaepilotError";
  readonly kind: ErrorKind;
  /** When there is no connection because the user wanted it so. Without it: a crash, or the network. */
  readonly reason?: Reason;

  constructor(kind: ErrorKind, message: string, reason?: Reason) {
    super(message || kind);
    this.kind = kind;
    if (reason) this.reason = reason;
  }
}

export function hasKind(error: unknown, ...kinds: ErrorKind[]): error is DaepilotError {
  return error instanceof DaepilotError && kinds.includes(error.kind);
}
