//! The Rust client: what an app written in Rust uses to talk to the daemon. Threads and blocking calls, no async.
//! `docs/rust.md` is the guide to it, from an empty folder to shipping the app.
//!
//! ```no_run
//! use daepilot_client::{Client, Error, Options, protocol::Grant};
//!
//! fn main() -> Result<(), Error> {
//!     let options = Options::new("my-app", "My App", "1.0.0", &[Grant::Run]);
//!     let daepilot = Client::new(options, |_, _| {});
//!     let task = daepilot.run("Name three rivers in Europe.")?;
//!     println!("{}", task.result()?);
//!     Ok(())
//! }
//! ```
//!
//! A `Client` keeps one connection for as long as it lives: it finds the daemon or starts it, asks the user once to
//! let the app in, and connects again after a drop. A process started or opened through it goes on across drops: its
//! output continues at the byte where it stopped, nothing lost (as far back as the daemon keeps it) and nothing twice.
//!
//! A daemon the user stopped isn't started again by itself, only when the app wants something new of it (gives a
//! task, starts a process, puts a prompt up). Nor is a user who removed the app asked before that. What is about tasks
//! waits for the connection. Any other request fails with `Error::Offline` while there is none.
//!
//! Output and events are handed over on the connection's reading thread. A callback may send (`write`, `resize`) but
//! not wait for an answer: a request made there fails.

#![warn(missing_docs)]

mod approvals;
mod home;
mod link;
mod task;
#[cfg(feature = "testing")]
pub mod testing;
mod ws;

/// The guide's code compiles.
#[cfg(doctest)]
#[doc = include_str!("../../docs/rust.md")]
pub struct Guide;

pub use daepilot_protocol as protocol;
pub use home::{DaemonInfo, binary, default_home, info as daemon_info};
pub use task::Task;

use daepilot_protocol::{
    AgentInfo, Approval, ApprovalAsk, Choice, End, ErrorKind, Failure, Grant, Process,
    ProcessStart, TaskRun, Terminal,
};
use link::Inner;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long an ordinary request may take.
const WAIT: Duration = Duration::from_secs(30);

const STOPPED: &str = "daepilot was stopped";
const REMOVED: &str = "the user removed this app from daepilot";

/// What the user did so that there is no connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// stopped daepilot
    Stopped,
    /// removed the app
    Removed,
}

/// Why something didn't work.
#[derive(Clone, Debug, PartialEq)]
pub enum Error {
    /// no daemon runs and none could be started: what it ran is gone
    NoDaemon(String),
    /// `Options::check` refused the program at the other end; it was told nothing
    Untrusted(String),
    /// not connected: the request wasn't sent
    Offline(String),
    /// the connection ended before the answer: the daemon may have done it
    Lost,
    /// no answer in time: the daemon may still do it
    Timeout,
    /// the daemon said no
    Refused(Failure),
}

impl Error {
    pub(crate) fn removed() -> Error {
        Error::Refused(Failure::new(ErrorKind::Unauthorized, REMOVED))
    }
    /// What the daemon said, to decide by. None: it said nothing.
    pub fn kind(&self) -> Option<ErrorKind> {
        match self {
            Error::Refused(f) => Some(f.kind),
            _ => None,
        }
    }
    /// When there is no connection because the user wanted it so. None: a crash, for one.
    pub fn reason(&self) -> Option<Reason> {
        match self {
            Error::NoDaemon(why) if why == STOPPED => Some(Reason::Stopped),
            Error::Refused(f) if f.message == REMOVED => Some(Reason::Removed),
            _ => None,
        }
    }
    /// Whether the daemon may have done what was asked.
    pub fn maybe_done(&self) -> bool {
        matches!(self, Error::Lost | Error::Timeout)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Error::NoDaemon(why) | Error::Untrusted(why) | Error::Offline(why) => f.write_str(why),
            Error::Lost => f.write_str("the connection to daepilot ended"),
            Error::Timeout => f.write_str("daepilot didn't answer in time"),
            Error::Refused(failure) => failure.fmt(f),
        }
    }
}
impl std::error::Error for Error {}

/// Looks at a new connection before anything is sent on it: whether the program at the other end is the daemon.
pub type Check = Arc<dyn Fn(&TcpStream) -> Result<(), String> + Send + Sync>;

/// Who the app is, what it needs, and how it finds the daemon. `new` has what most apps take.
#[derive(Clone)]
pub struct Options {
    /// the app's id: 1 to 64 of `a-z 0-9 . _ -`
    pub app: String,
    /// what the user knows the app as
    pub name: String,
    /// the app's own, for the page that shows the user what is connected
    pub version: String,
    /// what the app needs; the user is asked for it once
    pub grants: Vec<Grant>,
    /// `~/.daepilot`
    pub home: PathBuf,
    /// start the daemon when none runs
    pub start: bool,
    /// The `daepilot` program the app brought with it, installed when there is none or an older one. The daemon is
    /// started from where it's installed, never from here. Not looked at when `DAEPILOT_BIN` is set.
    pub program: Option<PathBuf>,
    /// how long the daemon may be out of reach before the app's processes there count as ended
    pub lost_after: Duration,
    /// looks at each new connection first; None: whoever holds the daemon's secret is the daemon
    pub check: Option<Check>,
}

impl Options {
    /// The usual home, the daemon started when none runs, no program brought.
    pub fn new(app: &str, name: &str, version: &str, grants: &[Grant]) -> Options {
        Options {
            app: app.into(),
            name: name.into(),
            version: version.into(),
            grants: grants.to_vec(),
            home: default_home(),
            start: true,
            program: None,
            lost_after: Duration::from_secs(12),
            check: None,
        }
    }
}

/// The environment of this app, for `ProcessStart::base_env`: a process then has what it would have if the app had
/// started it by itself. Names and values that aren't Unicode are left out.
pub fn own_env() -> BTreeMap<String, String> {
    let text = |(k, v): (OsString, OsString)| Some((k.into_string().ok()?, v.into_string().ok()?));
    std::env::vars_os().filter_map(text).collect()
}

/// What the connection is doing. Told on the thread that keeps it: until the callback returns, no reconnect.
#[derive(Clone, Debug, PartialEq)]
pub enum Link {
    /// the user is being asked to let the app in
    Asking,
    /// connected, and the processes from before the drop go on
    Up {
        /// the daemon at the other end
        daemon: DaemonInfo,
    },
    /// not connected (told at every try that fails); tried again until `close`
    Down(Error),
}

/// A piece of a process's output.
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    /// 0: a terminal, or stdout; 1: stderr
    pub stream: usize,
    /// the offset of its first byte. Past the end of the piece before: the daemon no longer had what was between.
    pub at: u64,
    /// the bytes as they came: a character may be cut in two
    pub data: Vec<u8>,
    /// The size its terminal had. Drawn at that size, all of it reads as it did when it was written. None: no
    /// terminal, or the daemon is older than this.
    pub size: Option<Terminal>,
}

impl Exit {
    pub(crate) const LOST: Exit = Exit {
        code: None,
        lost: true,
        end: None,
    };
}

/// How a process ended.
#[derive(Clone, Debug, PartialEq)]
pub struct Exit {
    /// None: ended by a signal, or `lost`
    pub code: Option<i64>,
    /// the daemon is gone, no longer knows the process, or was out of reach for `Options::lost_after`
    pub lost: bool,
    /// why it ended. None: `lost`, or the daemon is older than this
    pub end: Option<End>,
}

/// Where `open` starts.
#[derive(Clone, Debug, PartialEq)]
pub enum From {
    /// everything the daemon still has
    Oldest,
    /// only what comes from now on
    Now,
    /// an offset per stream
    At(Vec<u64>),
}

/// Called on the reading thread, in order: it may send, not wait.
pub type OnOutput = Box<dyn FnMut(Output) + Send>;
/// Called once, on a thread of its own, after the last output.
pub type OnExit = Box<dyn FnOnce(Exit) + Send>;

/// The app's connection to the daemon. Clones share it; `close` ends it.
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

impl Client {
    /// Connects in the background and stays connected. `on_link` hears how it goes.
    pub fn new(
        options: Options,
        on_link: impl Fn(&Client, Link) + Send + Sync + 'static,
    ) -> Client {
        let client = Client {
            inner: Inner::new(options),
        };
        let me = client.clone();
        std::thread::spawn(move || me.inner.clone().keep(&|link| on_link(&me, link)));
        client
    }

    /// Waits until it is connected, the user's answer included, for at most `max`: at the start, and after the
    /// connection was lost. It fails at once when waiting doesn't help: the user said no, no daemon runs and none can
    /// be started, the user stopped it or removed the app. Waiting alone neither starts it nor asks them.
    pub fn wait(&self, max: Duration) -> Result<(), Error> {
        self.inner.wait(max)
    }

    /// Why it isn't connected. None: it is, or the first try isn't over.
    pub fn error(&self) -> Option<Error> {
        self.inner.error()
    }

    /// Tries again now, whatever ended the last try, for a button of the app: after a no the user is asked once more,
    /// after they removed the app too, and a daemon that they stopped is started. Never by itself, or the user is asked
    /// without end. `wait` and `on_link` say how it goes.
    pub fn retry(&self) {
        self.inner.retry()
    }

    /// Whether there is a connection now.
    pub fn connected(&self) -> bool {
        self.inner.conn().is_some()
    }

    /// Ends the connection for good. Processes without `keep` end 10 s later, the others go on; no callback is called
    /// any more.
    pub fn close(&self) {
        self.inner.close()
    }

    /// Lets go of the connection and stays away until `offline(false)`.
    #[doc(hidden)]
    pub fn offline(&self, away: bool) {
        self.inner.offline(away)
    }

    /// Any request of the protocol.
    pub fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        params: impl Serialize,
        max: Duration,
    ) -> Result<T, Error> {
        let params =
            serde_json::to_value(params).map_err(|e| Error::Refused(Failure::invalid(e)))?;
        let answer = self.inner.live_for(method)?.call(method, params, max)?;
        serde_json::from_value(answer)
            .map_err(|e| Error::Refused(Failure::internal(format!("{method}: {e}"))))
    }

    /// Sends without waiting for an answer.
    pub fn notify(&self, method: &str, params: Value) -> Result<(), Error> {
        self.inner.live()?.notify(method, params)
    }

    /// Every event of the daemon, by its name.
    pub fn on_event(&self, f: impl Fn(&str, &Value) + Send + Sync + 'static) {
        self.inner.on_event(Arc::new(f))
    }

    // ---- tasks ----

    /// Gives the user's agent a task: a prompt alone, or a `TaskRun` with more. Needs the grant `run`, for one in a
    /// folder `folder` too. This and all about tasks waits for a connection, for a minute at most. A `loose` agent
    /// takes as long as the user does to say yes. One that is `read_only` is `unknown_method` to a daemon that is
    /// older than that: nothing runs.
    pub fn run(&self, what: impl Into<TaskRun>) -> Result<Task, Error> {
        let mut what = what.into();
        what.folder = what.folder.map(full).transpose()?;
        let tasks = self.inner.tasks.clone();
        // known before its first event is looked at
        let take = move |answer: Value| {
            if let Ok(one) = task::One::deserialize(&answer) {
                tasks.new_one(&one.task);
            }
            answer
        };
        let method = if what.read_only {
            "task.runReadOnly"
        } else {
            "task.run"
        };
        let one: task::One = self.inner.ask(method, json!(what), Duration::MAX, take)?;
        Ok(self.task(&one.task.id))
    }

    /// A task of this app by its id, also one from before the app was started again. Nothing is asked of the daemon
    /// yet: one it doesn't know is `not_found` later.
    pub fn task(&self, id: &str) -> Task {
        Task::new(self.inner.clone(), self.inner.tasks.known(id))
    }

    /// The app's tasks, newest first: all that run, and those that ended in the last 30 days, at most 200.
    pub fn tasks(&self) -> Result<Vec<protocol::Task>, Error> {
        #[derive(Deserialize)]
        struct All {
            tasks: Vec<protocol::Task>,
        }
        let all: All = self.inner.ask("task.list", json!({}), WAIT, |v| v)?;
        Ok(all.tasks)
    }

    /// The agents daepilot knows, installed or not, and what each can do. Takes a moment: they are asked.
    pub fn agents(&self) -> Result<Vec<AgentInfo>, Error> {
        #[derive(Deserialize)]
        struct All {
            agents: Vec<AgentInfo>,
        }
        let all: All = self
            .inner
            .ask("agent.list", json!({}), Duration::from_secs(60), |v| v)?;
        Ok(all.agents)
    }

    // ---- processes ----

    /// Starts a process. When this fails with `maybe_done`, the process is ended as soon as the daemon can be told:
    /// it's never left running unknown.
    pub fn start(
        &self,
        what: &ProcessStart,
        on_output: OnOutput,
        on_exit: OnExit,
    ) -> Result<Proc, Error> {
        let mut params = json!(what);
        if let Some(folder) = &what.folder {
            params["folder"] = json!(full(folder.clone())?);
        }
        let process = self.inner.attach(
            "process.start",
            params,
            &what.name,
            vec![],
            on_output,
            on_exit,
        )?;
        Ok(self.proc(process))
    }

    /// Takes up a process that runs already: one an earlier run of the app started with `keep`.
    pub fn open(
        &self,
        name: &str,
        from: From,
        on_output: OnOutput,
        on_exit: OnExit,
    ) -> Result<Proc, Error> {
        let from = match from {
            From::Oldest => vec![],
            From::At(at) => at,
            From::Now => self.process(name)?.kept.iter().map(|k| k[1]).collect(),
        };
        let mut params = json!({ "name": name });
        if !from.is_empty() {
            params["from"] = json!(from);
        }
        let process = self
            .inner
            .attach("process.open", params, name, from, on_output, on_exit)?;
        Ok(self.proc(process))
    }

    fn proc(&self, process: Process) -> Proc {
        Proc {
            client: self.clone(),
            process,
        }
    }

    /// One of the app's processes as it is now.
    pub fn process(&self, name: &str) -> Result<Process, Error> {
        self.call::<One<Process>>("process.get", json!({ "name": name }), WAIT)
            .map(|p| p.process)
    }

    /// All the app's processes: those of its other runs too, and those that ended lately.
    pub fn processes(&self) -> Result<Vec<Process>, Error> {
        #[derive(serde::Deserialize)]
        struct All {
            processes: Vec<Process>,
        }
        self.call::<All>("process.list", json!({}), WAIT)
            .map(|p| p.processes)
    }

    /// Hears of each of the app's processes that is started, resized or has ended, whichever window or run of the app
    /// did it: `processes`, kept up to date. Nothing is told while there is no connection, so ask again at `Link::Up`.
    pub fn on_process(&self, f: impl Fn(&Process) + Send + Sync + 'static) {
        self.on_event(move |event, params| {
            if event == "process.changed"
                && let Ok(process) = Process::deserialize(&params["process"])
            {
                f(&process);
            }
        });
    }

    /// Asks a process to end, as Ctrl+C or a closed window does, and waits until it has. What is left of it after `max`
    /// (a minute at most) is killed; `Process::end` says which it was.
    pub fn stop(&self, name: &str, max: Duration) -> Result<Process, Error> {
        self.stop_this(json!({ "name": name }), max)
    }

    fn stop_this(&self, mut params: Value, max: Duration) -> Result<Process, Error> {
        params["waitMs"] = json!(max.as_millis() as u64);
        self.call::<One<Process>>("process.stop", params, max.saturating_add(WAIT))
            .map(|p| p.process)
    }

    /// Ends a process and all it started.
    pub fn kill(&self, name: &str) -> Result<(), Error> {
        self.call::<Value>("process.kill", json!({ "name": name }), WAIT)
            .map(drop)
    }

    // ---- approvals ----

    /// The prompts that wait for an answer: the app's own, and those of its tasks.
    pub fn approvals(&self) -> Result<Vec<Approval>, Error> {
        let all: approvals::All = self.inner.ask("approval.list", json!({}), WAIT, |v| v)?;
        Ok(all.approvals)
    }

    /// Hears of all prompts that wait for an answer, the oldest first: now, after every change, and after each
    /// reconnect. An app with the grant `process` shows those with `AnsweredBy::App` and gives its `answer`; the
    /// others are up in a dialog of the system. Called on the reading thread, as output is.
    pub fn on_waiting(&self, f: impl Fn(&[Approval]) + Send + Sync + 'static) {
        self.inner.prompts.add(Arc::new(f));
        if let Some(conn) = self.inner.conn() {
            self.inner.prompts.back(&conn);
        }
    }

    /// Puts a prompt up. An app with the `process` grant answers it itself, from any of its connections and devices.
    pub fn ask(&self, ask: &ApprovalAsk) -> Result<Approval, Error> {
        #[derive(serde::Deserialize)]
        struct Asked {
            approval: Approval,
        }
        self.call::<Asked>("approval.ask", ask, WAIT)
            .map(|a| a.approval)
    }

    /// Waits for the answer for at most `max`. None: not yet.
    pub fn wait_answer(&self, id: &str, max: Duration) -> Result<Option<Choice>, Error> {
        #[derive(serde::Deserialize)]
        struct Answer {
            choice: Option<Choice>,
        }
        // the daemon holds a wait for a minute at most
        let until = link::until(max);
        loop {
            let left = until
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(60));
            let params = json!({ "id": id, "waitMs": left.as_millis() as u64 });
            let choice = self
                .call::<Answer>("approval.wait", params, left + WAIT)?
                .choice;
            if choice.is_some() || Instant::now() >= until {
                return Ok(choice);
            }
        }
    }

    /// The user's answer. `not_found`: it was answered elsewhere, or nobody waits for it any more.
    pub fn answer(&self, id: &str, choice: Choice) -> Result<(), Error> {
        self.call::<Value>(
            "approval.answer",
            json!({ "id": id, "choice": choice }),
            WAIT,
        )
        .map(drop)
    }

    /// Takes a prompt down that nobody waits for any more.
    pub fn withdraw(&self, id: &str) -> Result<(), Error> {
        self.call::<Value>("approval.withdraw", json!({ "id": id }), WAIT)
            .map(drop)
    }

    /// Opens a page in the user's browser with all apps that use daepilot, what they run and how much, and the paired
    /// devices. The user can stop and remove them there.
    pub fn open_dashboard(&self) -> Result<(), Error> {
        self.call::<Value>("dashboard.open", json!({}), WAIT)
            .map(drop)
    }
}

/// A folder as the daemon wants it, which knows nothing of this app's own.
fn full(folder: String) -> Result<String, Error> {
    let path = std::path::Path::new(&folder);
    if path.is_absolute() {
        return Ok(folder);
    }
    let full = std::path::absolute(path).map_err(|e| Error::Refused(Failure::invalid(e)))?;
    Ok(full.to_string_lossy().into_owned())
}

#[derive(serde::Deserialize)]
struct One<T> {
    process: T,
}

/// A process in the daemon. Dropping this changes nothing about it. Only this one is ever meant: once a later process
/// has its name, what is asked of it is `not_found`.
#[derive(Clone)]
pub struct Proc {
    client: Client,
    /// as it was when it was started or opened
    pub process: Process,
}

impl std::fmt::Debug for Proc {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        self.process.fmt(f)
    }
}

impl Proc {
    /// `params`, and which process they are for.
    fn this(&self, mut params: Value) -> Value {
        params["name"] = json!(self.process.name);
        params["id"] = json!(self.process.id);
        params
    }

    fn notify(&self, method: &str, params: Value) -> Result<(), Error> {
        self.client.notify(method, self.this(params))
    }

    fn call<T: DeserializeOwned>(&self, method: &str) -> Result<T, Error> {
        self.client.call(method, self.this(json!({})), WAIT)
    }

    /// `ProcessStart::name`.
    pub fn name(&self) -> &str {
        &self.process.name
    }

    /// To its terminal or stdin, in the order written. Not kept for later when the connection is down: an error.
    pub fn write(&self, data: &[u8]) -> Result<(), Error> {
        use base64::Engine as _;
        // well below the largest frame
        for part in data.chunks(1024 * 1024) {
            let b64 = base64::engine::general_purpose::STANDARD.encode(part);
            self.notify("process.write", json!({ "b64": b64 }))?;
        }
        Ok(())
    }

    /// The new size of its terminal. What it draws from then on has this `Output::size`.
    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), Error> {
        self.notify("process.resize", json!({ "cols": cols, "rows": rows }))
    }

    /// Its stdin ends.
    pub fn close_input(&self) -> Result<(), Error> {
        self.notify("process.closeInput", json!({}))
    }

    /// Asks it to end, and kills what is left of it after `max`: see `Client::stop`.
    pub fn stop(&self, max: Duration) -> Result<Process, Error> {
        self.client.stop_this(self.this(json!({})), max)
    }

    /// Ends it and all it started. When the daemon can't be told now (or from a callback), it is as soon as it can.
    pub fn kill(&self) -> Result<(), Error> {
        let done = self.call::<Value>("process.kill").map(drop);
        if done.as_ref().is_err_and(|e| e.kind().is_none()) {
            self.client.inner.doom(self.this(json!({})));
        }
        done
    }

    /// As it is now.
    pub fn get(&self) -> Result<Process, Error> {
        self.call::<One<Process>>("process.get").map(|p| p.process)
    }

    /// No more output from here on; it goes on running if it was started with `keep`.
    pub fn detach(&self) -> Result<(), Error> {
        self.client.inner.untrack(self.name(), &self.process.id);
        self.call::<Value>("process.detach").map(drop)
    }

    /// Its output and exit code are no longer needed. For one that has ended.
    pub fn forget(&self) -> Result<(), Error> {
        self.notify("process.forget", json!({}))
    }
}
