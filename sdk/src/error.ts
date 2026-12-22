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

export class DaepilotError extends Error {
  override readonly name = "DaepilotError";
  readonly kind: ErrorKind;

  constructor(kind: ErrorKind, message: string) {
    super(message || kind);
    this.kind = kind;
  }
}

export function hasKind(error: unknown, ...kinds: ErrorKind[]): error is DaepilotError {
  return error instanceof DaepilotError && kinds.includes(error.kind);
}
