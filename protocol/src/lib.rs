//! The messages between an app and the daemon. `docs/protocol.md` says what each one means; the TypeScript SDK mirrors
//! these types by hand.

#![warn(missing_docs)]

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
    /// a parameter is wrong; the message says which
    Invalid,
    /// no such method: a daemon older than its client
    UnknownMethod,
    /// a token that isn't known, or no longer
    Unauthorized,
    /// the app doesn't hold the grant for it
    Forbidden,
    /// no task, process or prompt by this name or id
    NotFound,
    /// a process of this name runs already
    Exists,
    /// the user said no
    ConsentDenied,
    /// a newer daemon takes over: ask again at the next connection
    Draining,
    /// no agent is installed that does the task
    AgentMissing,
    /// the agent isn't logged in
    AgentLogin,
    /// the limit of the user's plan is reached
    AgentLimit,
    /// the agent ended with an error of its own; the message has its words
    AgentFailed,
    /// the answer doesn't match the schema, asked for twice
    BadAnswer,
    /// the task was cancelled
    Cancelled,
    /// the daemon stopped while it ran
    Interrupted,
    /// it took too long
    Timeout,
    /// this agent, or this computer, can't do it
    Unsupported,
    /// a bug, or a failure of the system
    Internal,
}

impl ErrorKind {
    /// JSON-RPC's `error.code` for it.
    pub fn code(self) -> i64 {
        match self {
            ErrorKind::Invalid => -32602,
            ErrorKind::UnknownMethod => -32601,
            ErrorKind::Internal => -32603,
            _ => -32000,
        }
    }
}

/// Why a request or a task failed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Failure {
    /// what to decide by
    pub kind: ErrorKind,
    /// for people; its words may change
    pub message: String,
}

impl Failure {
    /// One of this kind, in these words.
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Failure {
        Failure {
            kind,
            message: message.into(),
        }
    }
    /// `Invalid`, because of `message`.
    pub fn invalid(message: impl std::fmt::Display) -> Failure {
        Failure::new(ErrorKind::Invalid, message.to_string())
    }
    /// `Internal`, because of `message`.
    pub fn internal(message: impl std::fmt::Display) -> Failure {
        Failure::new(ErrorKind::Internal, message.to_string())
    }
    /// JSON-RPC's `error` member.
    pub fn to_wire(&self) -> Value {
        json!({ "code": self.kind.code(), "message": self.message, "data": { "kind": self.kind } })
    }
    /// What `to_wire` made. One of a kind this version doesn't know is `Internal`.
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

/// The size of a terminal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Terminal {
    /// columns
    pub cols: u16,
    /// lines
    pub rows: u16,
}

/// `process.start`.
#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessStart {
    /// the app's own name for it, unique among the app's running processes
    pub name: String,
    /// the program, found in `PATH` or by its full path, and its arguments
    pub command: Vec<String>,
    /// where it runs; absent = the user's home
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

impl ProcessStart {
    /// With plain pipes, in the user's home, with the user's environment.
    pub fn new<S: Into<String>>(name: &str, command: impl IntoIterator<Item = S>) -> ProcessStart {
        ProcessStart {
            name: name.into(),
            command: command.into_iter().map(Into::into).collect(),
            ..ProcessStart::default()
        }
    }
}

/// Whether a process's environment can have a variable of this name. Windows has some that begin with `=`: `=C:` is
/// where it is on that drive.
#[doc(hidden)]
pub fn is_env_name(name: &str) -> bool {
    let name = name
        .strip_prefix('=')
        .filter(|_| cfg!(windows))
        .unwrap_or(name);
    !name.is_empty() && !name.contains(['=', '\0'])
}

/// What stands for a quote in a line for `cmd.exe`, see `line_for_cmd`: a variable of its environment, and its value.
#[doc(hidden)]
pub const CMD_QUOTE: (&str, &str) = ("DAEPILOT_QUOTE", "\"");

/// `cmd.exe` doesn't read a command line as other programs do: in an argument quoted for those, its quotes come out
/// wrong, and there is no right way to write them. But it puts variables in before it looks at quotes. So in the one
/// argument after its `/c` or `/k`, a whole line, each quote becomes `CMD_QUOTE`. False: this isn't such a command.
#[doc(hidden)]
pub fn line_for_cmd(command: &mut [String]) -> bool {
    let [program, options @ .., line] = command else {
        return false;
    };
    let program = program.rsplit(['/', '\\']).next().unwrap_or_default();
    let runs = |o: &String| o.eq_ignore_ascii_case("/c") || o.eq_ignore_ascii_case("/k");
    let is = cfg!(windows)
        && ["cmd", "cmd.exe"]
            .iter()
            .any(|c| program.eq_ignore_ascii_case(c))
        && options.iter().position(runs) == options.len().checked_sub(1)
        && !options.is_empty()
        && line.contains('"');
    if is {
        *line = line.replace('"', &format!("%{}%", CMD_QUOTE.0));
        // one at the end would be taken together with the quote around the line
        if line.ends_with('\\') {
            line.push(' ');
        }
    }
    is
}

/// A process as the daemon knows it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Process {
    /// `ProcessStart::name`
    pub name: String,
    /// this run of it: a later process of the same name has another id
    pub id: String,
    /// the system's number for it; null when that can't be told
    pub pid: Option<u32>,
    /// `ProcessStart::command`
    pub command: Vec<String>,
    /// `ProcessStart::folder`
    pub folder: Option<String>,
    /// its size now; null = plain pipes
    pub terminal: Option<Terminal>,
    /// `ProcessStart::keep`
    pub keep: bool,
    /// in ms since 1970
    pub started_at: u64,
    /// false: it has ended
    pub running: bool,
    /// null = it runs, or a signal ended it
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

/// How far a task is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskState {
    /// waits for a place: only a few run at a time
    Queued,
    /// the agent works on it
    Running,
    /// the answer is there
    Done,
    /// `Task::error` says why
    Failed,
    /// the app or the user ended it
    Cancelled,
}

impl TaskState {
    /// Whether nothing more will come of it.
    pub fn ended(self) -> bool {
        matches!(
            self,
            TaskState::Done | TaskState::Failed | TaskState::Cancelled
        )
    }
}

/// `task.run` and `task.runReadOnly`.
#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskRun {
    /// what the agent is asked
    pub prompt: String,
    /// a JSON Schema the answer must match
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<Value>,
    /// what holds for the whole conversation, such as the tone
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// an id of `agent.list`; absent = the first installed one that does this task strictly
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// one of the agent's own names; absent = what the agent takes by itself
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// the folder it may work in; absent = it only answers
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// it may only read in `folder`: all else is refused, and nobody is asked. To be sent with `task.runReadOnly`,
    /// which an older daemon doesn't know: it would pass over this
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    /// an earlier task of this app whose conversation goes on
    #[serde(default, rename = "continue", skip_serializing_if = "Option::is_none")]
    pub continues: Option<String>,
    /// an agent that does this task only loosely will do; the user agrees to that once
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub loose: bool,
    /// the app's own word for it, given back in `Task`; the agent isn't told
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// before the app's other tasks that wait
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub first: bool,
}

impl TaskRun {
    /// Only an answer to `prompt`, from the first agent that does it strictly.
    pub fn new(prompt: impl Into<String>) -> TaskRun {
        TaskRun {
            prompt: prompt.into(),
            ..TaskRun::default()
        }
    }
}

impl From<&str> for TaskRun {
    fn from(prompt: &str) -> TaskRun {
        TaskRun::new(prompt)
    }
}

impl From<String> for TaskRun {
    fn from(prompt: String) -> TaskRun {
        TaskRun::new(prompt)
    }
}

/// A task as the daemon knows it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    /// given by the daemon; an app keeps it to find the task again
    pub id: String,
    /// what the app gave it
    #[serde(default)]
    pub label: Option<String>,
    /// the id of the agent that does it
    pub agent: String,
    /// how far it is
    pub state: TaskState,
    /// in ms since 1970
    pub created_at: u64,
    /// in ms since 1970; null = it hasn't ended
    pub ended_at: Option<u64>,
    /// the answer; while it runs, what is written so far
    pub text: Option<String>,
    /// the answer as data, when a schema was given
    pub data: Option<Value>,
    /// why it failed
    pub error: Option<Failure>,
}

/// An agent that daepilot knows.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInfo {
    /// for `TaskRun::agent`
    pub id: String,
    /// for people
    pub name: String,
    /// whether its program was found
    pub installed: bool,
    /// null when it didn't say in time
    pub version: Option<String>,
    /// null = can't tell without running it
    pub logged_in: Option<bool>,
    /// tasks without a folder
    pub answers: Way,
    /// tasks in a folder
    pub folder: Way,
    /// tasks that may only read in their folder; `No` from a daemon that is older than those
    #[serde(default = "too_old")]
    pub read_only: Way,
    /// an ended task can be gone on from twice, each time from where it ended. False: its conversation only gets
    /// longer, and the second to go on knows what the first did; also from a daemon from before this was told
    #[serde(default)]
    pub forks: bool,
}

/// How an agent does a kind of task that its daemon doesn't know.
fn too_old() -> Way {
    Way {
        hold: Hold::No,
        why: Some("This daepilot is older than such tasks.".into()),
    }
}

/// How far an agent can be held to what a task promises (docs/protocol.md, "Tasks").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Hold {
    /// to all of it
    Strict,
    /// not to all of it: runs only with `loose`
    Loose,
    /// it can't do such a task
    No,
}

/// How an agent does one kind of task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Way {
    /// how far it can be held to its limits
    pub hold: Hold,
    /// what it can't be held to, in a sentence for people; null when `strict`
    pub why: Option<String>,
}

/// What wants a yes: a tool the agent is about to use.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalAsk {
    /// its name, as the agent calls it: `Write`, `Bash`
    pub tool: String,
    /// what it is to do, in the tool's own form: this is what the user agrees to
    pub input: Value,
    /// `Choice::Always` may be the answer
    #[serde(default)]
    pub can_always: bool,
    /// the asker's own data, given back untouched
    #[serde(default)]
    pub context: Value,
}

/// A prompt that waits for an answer, or did.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Approval {
    /// for `approval.answer`
    pub id: String,
    /// what is asked
    #[serde(flatten)]
    pub ask: ApprovalAsk,
    /// the task it belongs to, when the daemon asks for one
    pub task: Option<String>,
    /// who may answer it
    #[serde(default)]
    pub answered_by: AnsweredBy,
    /// in ms since 1970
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

/// The answer to a prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Choice {
    /// this once
    Allow,
    /// this tool, for the rest of the conversation
    Always,
    /// no: the agent goes on without it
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
    fn names_a_system_can_take() {
        assert!(is_env_name("PATH") && is_env_name("ProgramFiles(x86)"));
        for no in ["", "=", "a=b", "==", "a\0"] {
            assert!(!is_env_name(no), "{no:?}");
        }
        assert_eq!(is_env_name("=C:"), cfg!(windows));
    }

    #[cfg(windows)]
    #[test]
    fn only_a_line_for_cmd_is_one() {
        let line = |command: &[&str]| {
            let mut command: Vec<String> = command.iter().map(|c| c.to_string()).collect();
            line_for_cmd(&mut command).then(|| command.pop().unwrap())
        };
        let quoted = "echo %DAEPILOT_QUOTE%a b%DAEPILOT_QUOTE%";
        for cmd in ["cmd", r"C:\Windows\System32\CMD.EXE"] {
            assert_eq!(line(&[cmd, "/d", "/C", r#"echo "a b""#]).unwrap(), quoted);
        }
        assert!(
            line(&["cmd", "/k", r#"dir "a"\"#])
                .unwrap()
                .ends_with("\\ ")
        );
        for not in [
            &["cmd", "/c", "echo a"][..],
            &["cmd", "/c", "echo", r#""a""#],
            &["cmd", r#""a""#],
            &["node", "/c", r#""a""#],
            &["cmd"],
            &[],
        ] {
            assert_eq!(line(not), None, "{not:?}");
        }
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

    #[test]
    fn an_agent_as_an_older_daemon_tells_it() {
        let strict = json!({ "hold": "strict", "why": null });
        let a: AgentInfo = serde_json::from_value(json!({
            "id": "claude", "name": "Claude Code", "installed": true, "version": null, "loggedIn": null,
            "answers": strict, "folder": strict,
        }))
        .unwrap();
        assert!(!a.forks && a.read_only.hold == Hold::No && a.read_only.why.is_some());
    }
}
