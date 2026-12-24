//! The messages between an app and the daemon. `docs/protocol.md` says what each one means; the TypeScript SDK mirrors
//! these types by hand.

mod proof;
pub use proof::{proof, same};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Bumped when a message changes shape. The daemon goes on speaking all before it.
pub const PROTOCOL: u32 = 1;

/// The WebSocket close code of a daemon that the user stopped: a client doesn't start it again by itself.
pub const CLOSE_STOPPED: u16 = 4000;
/// To a device: remote access was turned off. It stays paired.
pub const CLOSE_REMOTE_OFF: u16 = 4001;
/// To a device: it isn't paired any more.
pub const CLOSE_REMOVED: u16 = 4002;

/// Why a request failed. On the wire: JSON-RPC's `error` with `data.kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    Invalid,
    UnknownMethod,
    Unauthorized,
    Forbidden,
    NotFound,
    Exists,
    ConsentDenied,
    Draining,
    AgentMissing,
    AgentLogin,
    AgentLimit,
    AgentFailed,
    BadAnswer,
    Cancelled,
    Interrupted,
    Timeout,
    Unsupported,
    Internal,
}

impl ErrorKind {
    pub fn code(self) -> i64 {
        match self {
            ErrorKind::Invalid => -32602,
            ErrorKind::UnknownMethod => -32601,
            ErrorKind::Internal => -32603,
            _ => -32000,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Failure {
    pub kind: ErrorKind,
    pub message: String,
}

impl Failure {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Failure {
        Failure {
            kind,
            message: message.into(),
        }
    }
    pub fn invalid(message: impl std::fmt::Display) -> Failure {
        Failure::new(ErrorKind::Invalid, message.to_string())
    }
    pub fn internal(message: impl std::fmt::Display) -> Failure {
        Failure::new(ErrorKind::Internal, message.to_string())
    }
    /// JSON-RPC's `error` member.
    pub fn to_wire(&self) -> Value {
        json!({ "code": self.kind.code(), "message": self.message, "data": { "kind": self.kind } })
    }
    pub fn from_wire(v: &Value) -> Failure {
        let kind = serde_json::from_value(v["data"]["kind"].clone()).unwrap_or(ErrorKind::Internal);
        Failure::new(kind, v["message"].as_str().unwrap_or(""))
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for Failure {}

/// What the user let an app do. Asked for in `app.register`, agreed to once by the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Grant {
    /// give the user's agent a task that only answers
    Run,
    /// let a task work in a folder (each change or command is still approved)
    Folder,
    /// start any program, and answer its own approval prompts
    Process,
    /// install and use extensions
    Extension,
    /// open the daemon to paired devices
    Remote,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Terminal {
    pub cols: u16,
    pub rows: u16,
}

/// `process.start`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessStart {
    /// the app's own name for it, unique among the app's running processes
    pub name: String,
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// changes to the environment: a value sets, null removes
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, Option<String>>,
    /// the whole environment to start from; absent = the user's
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_env: Option<BTreeMap<String, String>>,
    /// in a pseudo terminal of this size; absent = plain pipes
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<Terminal>,
    /// stays when the app's connections are gone
    #[serde(default)]
    pub keep: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Process {
    pub name: String,
    /// this run of it: a later process of the same name has another id
    pub id: String,
    pub pid: Option<u32>,
    pub command: Vec<String>,
    pub folder: Option<String>,
    pub terminal: Option<Terminal>,
    pub keep: bool,
    pub started_at: u64,
    pub running: bool,
    pub exit_code: Option<i64>,
    /// why it ended; null = it runs, or a daemon from before this was told
    #[serde(default)]
    pub end: Option<End>,
    /// nothing it started is left either; null = can't tell
    pub tree_gone: Option<bool>,
    /// connections getting its output now
    pub attached: usize,
    /// per stream: the offset of the oldest byte still kept, and of the next byte
    pub kept: Vec<[u64; 2]>,
}

/// Why a process has ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum End {
    /// by itself, or by somebody else's doing: the daemon had no part in it
    Exited,
    /// the app had it asked to, and it did in time
    Stopped,
    /// the app had it killed, or nobody was attached to it any more
    Killed,
    /// the daemon was stopped
    Daemon,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskState {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl TaskState {
    pub fn ended(self) -> bool {
        matches!(
            self,
            TaskState::Done | TaskState::Failed | TaskState::Cancelled
        )
    }
}

/// `task.run`.
#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskRun {
    pub prompt: String,
    /// a JSON Schema the answer must match
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// an id of `agent.list`; absent = the first installed one that does this task strictly
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// the folder it may work in; absent = it only answers
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// an earlier task of this app whose conversation goes on
    #[serde(default, rename = "continue", skip_serializing_if = "Option::is_none")]
    pub continues: Option<String>,
    /// an agent that does this task only loosely will do; the user agrees to that once
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub loose: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: String,
    pub agent: String,
    pub state: TaskState,
    pub created_at: u64,
    pub ended_at: Option<u64>,
    /// the answer; while it runs, what is written so far
    pub text: Option<String>,
    /// the answer as data, when a schema was given
    pub data: Option<Value>,
    pub error: Option<Failure>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInfo {
    pub id: String,
    pub name: String,
    pub installed: bool,
    pub version: Option<String>,
    /// null = can't tell without running it
    pub logged_in: Option<bool>,
    /// tasks without a folder
    pub answers: Way,
    /// tasks in a folder
    pub folder: Way,
}

/// How far an agent can be held to what a task promises (docs/protocol.md, "Tasks").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Hold {
    Strict,
    /// not to all of it: runs only with `loose`
    Loose,
    /// it can't do such a task
    No,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Way {
    pub hold: Hold,
    /// what it can't be held to, in a sentence for people; null when `strict`
    pub why: Option<String>,
}

/// What wants a yes: a tool the agent is about to use.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalAsk {
    pub tool: String,
    pub input: Value,
    #[serde(default)]
    pub can_always: bool,
    /// the asker's own data, given back untouched
    #[serde(default)]
    pub context: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Approval {
    pub id: String,
    #[serde(flatten)]
    pub ask: ApprovalAsk,
    /// the task it belongs to, when the daemon asks for one
    pub task: Option<String>,
    #[serde(default)]
    pub answered_by: AnsweredBy,
    pub asked_at: u64,
}

/// Who may answer a prompt.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnsweredBy {
    /// the app, with `approval.answer`
    #[default]
    App,
    /// only the person at the computer, in the daemon's own dialog
    Dialog,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Choice {
    Allow,
    Always,
    Deny,
    /// not an answer: the asker stopped waiting
    Withdrawn,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_survives_the_wire() {
        let f = Failure::new(ErrorKind::AgentLogin, "log in first");
        assert_eq!(f.to_wire()["data"]["kind"], "agent_login");
        assert_eq!(Failure::from_wire(&f.to_wire()), f);
    }

    #[test]
    fn a_start_with_only_what_is_needed() {
        let s: ProcessStart = serde_json::from_value(
            json!({ "name": "a", "command": ["x"], "env": { "A": "1", "B": null } }),
        )
        .unwrap();
        assert!(!s.keep && s.terminal.is_none() && s.env["B"].is_none());
        let t: TaskRun =
            serde_json::from_value(json!({ "prompt": "p", "continue": "t1" })).unwrap();
        assert_eq!(t.continues.as_deref(), Some("t1"));
    }
}
