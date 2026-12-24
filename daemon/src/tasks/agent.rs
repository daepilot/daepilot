//! What an agent is to the daemon: a program that is found, asked, and answers. claude.rs, codex.rs and pi.rs are one
//! each; acp.rs is all that speak the Agent Client Protocol.

use super::child::{self, Tree};
use super::find;
use super::schema::Schema;
use super::store;
use crate::module::{Approver, Outbox};
use daepilot_protocol::{ApprovalAsk, Choice, ErrorKind, Failure, Grant, Hold, Way};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// An agent that says nothing for this long, with no approval open, has hung.
const SILENCE: Duration = Duration::from_secs(30 * 60);
/// How often a waiting runner looks up.
pub const TICK: Duration = Duration::from_millis(500);
/// How long an agent has to say its version, or whether it is logged in.
pub const ASKED: Duration = Duration::from_secs(8);

/// The kinds of tasks, by what the agent may do in them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Work {
    /// it only answers
    Answers,
    /// it reads in a folder, and nobody is asked for more
    ReadOnly,
    /// it reads in a folder, and asks before the rest
    Folder,
}

/// How far an agent can be held to a kind of task.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Held {
    Strict,
    /// what it may do that it shouldn't, in English and Korean: the user agrees to these words
    Loose(&'static str, &'static str),
    /// why it can't do it at all
    No(&'static str),
}

impl Work {
    pub fn of(folder: bool, read_only: bool) -> Work {
        match (folder, read_only) {
            (false, _) => Work::Answers,
            (true, true) => Work::ReadOnly,
            (true, false) => Work::Folder,
        }
    }
}

impl Held {
    pub fn way(self) -> Way {
        let (hold, why) = match self {
            Held::Strict => (Hold::Strict, None),
            Held::Loose(why, _) => (Hold::Loose, Some(why)),
            Held::No(why) => (Hold::No, Some(why)),
        };
        Way {
            hold,
            why: why.map(String::from),
        }
    }
}

pub trait Agent: Send + Sync {
    fn id(&self) -> &'static str;
    fn name(&self) -> &'static str;
    /// The argv prefix that starts it. None: not installed.
    fn command(&self) -> Option<Vec<String>>;
    /// How far it is held to such a task. The user agrees to `Loose` for all kinds at once, and isn't told of
    /// `ReadOnly`: there it is as for `Folder`, or doesn't do it.
    fn held(&self, work: Work) -> Held;
    /// Whether two tasks can go on from the same one, neither knowing of the other.
    fn forks(&self) -> bool {
        true
    }
    /// The version from which on that is so. An older one is given nothing.
    fn oldest(&self) -> &'static str {
        "0.0.0"
    }
    /// Asked of the agent itself; its login is never read. None: it doesn't say.
    fn logged_in(&self, command: &[String]) -> Option<bool>;
    /// Does the task, to its answer. Ends everything it started.
    fn run(&self, command: &[String], job: &Job, run: &Arc<Run>) -> Result<Answer, Failure>;

    fn version(&self, command: &[String]) -> Option<String> {
        child::ask(command, &["--version"], ASKED).and_then(|(_, s)| find::version_in(&s))
    }
}

const ANSWERING: &str = "Answer the request directly. You have no tools: you can't read files, run commands or look anything up.";

/// What to do.
pub struct Job {
    pub prompt: String,
    pub system: Option<String>,
    pub model: Option<String>,
    pub schema: Option<Schema>,
    /// where it may work; None = it only answers
    pub folder: Option<PathBuf>,
    /// it may only read there
    pub read_only: bool,
    /// the daemon's own, with nothing in it for an agent
    pub home: PathBuf,
    /// an empty folder to answer in
    pub empty: PathBuf,
    /// the task's own files start with this
    pub files: PathBuf,
    /// the conversation that goes on, as `Answer::session` gave it
    pub resume: Option<String>,
    /// `files` of the task it is from
    pub before: Option<PathBuf>,
    /// the app takes an agent that isn't held to all of it
    pub loose: bool,
}

impl Job {
    pub fn work(&self) -> Work {
        Work::of(self.folder.is_some(), self.read_only)
    }

    /// The system prompt of a task that only answers.
    pub fn answering(&self) -> &str {
        self.system.as_deref().unwrap_or(ANSWERING)
    }

    /// The system prompt, if there is one to give.
    pub fn instructions(&self) -> Option<&str> {
        match self.folder {
            Some(_) => self.system.as_deref(),
            None => Some(self.answering()),
        }
    }

    /// `files` with `end` put after it.
    pub fn file(&self, end: &str) -> PathBuf {
        let mut name = self.files.clone().into_os_string();
        name.push(end);
        name.into()
    }

    /// A folder in which the agent keeps what it keeps, for this task alone: with it goes the conversation. One that
    /// goes on starts with a copy, so the earlier one can go on again.
    pub fn own(&self) -> std::io::Result<PathBuf> {
        let dir = self.file(store::OWN);
        crate::safe::create_dir(&dir)?;
        if let Some(before) = &self.before {
            let mut from = before.clone().into_os_string();
            from.push(store::OWN);
            if Path::new(&from).is_dir() {
                store::copy(from.as_ref(), &dir)?;
            }
        }
        Ok(dir)
    }
}

#[derive(Debug)]
pub struct Answer {
    pub text: String,
    pub data: Option<Value>,
    /// what goes on when a later task continues this one
    pub session: String,
}

/// One task as it runs: how a runner reaches the app and the person, and how it is stopped.
pub struct Run {
    pub app: String,
    pub task: String,
    out: Arc<dyn Outbox>,
    approver: Arc<dyn Approver>,
    cancelled: AtomicBool,
    tree: Mutex<Option<Arc<Tree>>>,
    /// the answer as far as it is written, and its UTF-16 units: where the next piece goes
    written: Mutex<(String, usize)>,
}

impl Run {
    pub fn new(
        app: &str,
        task: &str,
        out: Arc<dyn Outbox>,
        approver: Arc<dyn Approver>,
    ) -> Arc<Run> {
        Arc::new(Run {
            app: app.into(),
            task: task.into(),
            out,
            approver,
            cancelled: AtomicBool::new(false),
            tree: Mutex::new(None),
            written: Mutex::default(),
        })
    }

    pub fn stopped(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(t) = &*self.tree.lock().unwrap() {
            t.kill();
        }
    }

    /// What `cancel` ends from now on.
    pub fn holds(&self, tree: &Arc<Tree>) {
        *self.tree.lock().unwrap() = Some(tree.clone());
        if self.stopped() {
            tree.kill();
        }
    }

    /// Its runner is done: there is nothing left to end, and the process id may soon be another's.
    pub fn let_go(&self) {
        *self.tree.lock().unwrap() = None;
    }

    /// A piece of the answer as it is written. Kept and sent under one lock, so `written` fits what comes next.
    pub fn text(&self, text: &str) {
        let mut w = self.written.lock().unwrap();
        if text.is_empty() || self.stopped() {
            return;
        }
        let params = json!({ "id": self.task, "at": w.1, "text": text });
        w.0.push_str(text);
        w.1 += text.encode_utf16().count();
        self.out
            .to_app(&self.app, Some(Grant::Run), "task.text", params);
    }

    /// The answer as far as it is written.
    pub fn written(&self) -> Option<String> {
        Some(self.written.lock().unwrap().0.clone()).filter(|t| !t.is_empty())
    }

    /// What was written so far doesn't count any more: it goes on after a tool, or tries again.
    pub fn anew(&self) {
        *self.written.lock().unwrap() = Default::default();
    }

    /// Asks the person, after what was asked before. What it gives waits for the answer: it blocks, and is false also
    /// when nobody waits any more.
    pub fn ask(
        self: &Arc<Run>,
        tool: &str,
        input: Value,
    ) -> impl FnOnce(&dyn Fn() -> bool) -> bool + Send + use<> {
        let ask = ApprovalAsk {
            tool: tool.into(),
            input,
            can_always: true,
            context: Value::Null,
        };
        let answer = (!self.stopped()).then(|| self.approver.ask(&self.app, &self.task, ask));
        let run = self.clone();
        move |still| {
            let waiting = || !run.stopped() && still();
            let choice = answer.map(|a| a(&waiting));
            matches!(choice, Some(Choice::Allow | Choice::Always)) && waiting()
        }
    }
}

/// Fails a runner whose agent has gone silent.
pub struct Silence(Instant);

impl Silence {
    pub fn new() -> Silence {
        Silence(Instant::now())
    }

    pub fn heard(&mut self) {
        self.0 = Instant::now();
    }

    pub fn check(&self) -> Result<(), Failure> {
        if self.0.elapsed() < SILENCE {
            return Ok(());
        }
        Err(Failure::new(
            ErrorKind::AgentFailed,
            "the agent said nothing for 30 minutes and was ended",
        ))
    }
}

/// The prompt, then once more if the answer doesn't match the schema. `turn` sends a message and gives the answer: its
/// text, and its data when the agent has a way of its own to give that.
pub fn converse(
    job: &Job,
    first: &str,
    run: &Run,
    mut turn: impl FnMut(&str) -> Result<(String, Option<Value>), Failure>,
) -> Result<(String, Option<Value>), Failure> {
    let (text, data) = turn(first)?;
    let Some(schema) = &job.schema else {
        return Ok((text, None));
    };
    match schema.check(&text, data) {
        Ok(data) => Ok(with_text(text, data)),
        Err(why) => {
            run.anew();
            let again = format!(
                "Your answer doesn't match: {why}.\n{}",
                schema.instruction()
            );
            let (text, data) = turn(&again)?;
            schema
                .check(&text, data)
                .map(|data| with_text(text, data))
                .map_err(|why| {
                    Failure::new(
                        ErrorKind::BadAnswer,
                        format!("the answer doesn't match the schema: {why}"),
                    )
                })
        }
    }
}

/// The text stays as it was streamed; an agent that only gave data has none.
fn with_text(text: String, data: Value) -> (String, Option<Value>) {
    (
        if text.is_empty() {
            data.to_string()
        } else {
            text
        },
        Some(data),
    )
}

/// An agent's own words about why it failed, with what they mean.
pub fn failure(words: &str) -> Failure {
    let words = words.trim();
    let short: String = words.chars().take(600).collect();
    Failure::new(
        meaning(words),
        if short.is_empty() {
            "the agent failed".into()
        } else {
            short
        },
    )
}

fn meaning(words: &str) -> ErrorKind {
    let low = words.to_lowercase();
    let any = |list: &[&str]| list.iter().any(|w| low.contains(w));
    let code = |n: &str| low.split(|c: char| !c.is_alphanumeric()).any(|w| w == n);
    let limit = [
        "usage limit",
        "rate limit",
        "rate_limit",
        "too many requests",
        "hit your limit",
        "quota",
        "credit balance",
        "billing",
    ];
    let login = [
        "not logged in",
        "/login",
        "log in",
        "sign in",
        "no api key",
        "invalid api key",
        "incorrect api key",
        "invalid x-api-key",
        "authentication",
        "unauthorized",
        "token has expired",
    ];
    if any(&limit) || code("429") {
        ErrorKind::AgentLimit
    } else if any(&login) || code("401") {
        ErrorKind::AgentLogin
    } else {
        ErrorKind::AgentFailed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agents_words_have_a_meaning() {
        for (words, kind) in [
            ("Not logged in · Please run /login", ErrorKind::AgentLogin),
            (
                "No API key found for anthropic.\n\nUse /login",
                ErrorKind::AgentLogin,
            ),
            ("401 Incorrect API key provided", ErrorKind::AgentLogin),
            (
                "unexpected status 401 Unauthorized: bad key",
                ErrorKind::AgentLogin,
            ),
            ("You've hit your limit · resets 3pm", ErrorKind::AgentLimit),
            (
                "Claude AI usage limit reached|1797945030",
                ErrorKind::AgentLimit,
            ),
            ("API Error: Request rejected (429)", ErrorKind::AgentLimit),
            (
                "error: unknown option '--restricted'",
                ErrorKind::AgentFailed,
            ),
            ("port 4290 is in use", ErrorKind::AgentFailed),
            ("", ErrorKind::AgentFailed),
        ] {
            assert_eq!(failure(words).kind, kind, "{words}");
        }
    }
}
