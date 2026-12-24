//! Claude Code, through `claude -p` and its stream-json control channel: the prompt, the system prompt and the schema go
//! in through stdin, and every tool it wants to use comes out as a question (`can_use_tool`) that waits for an answer.
//!
//! What holds it, checked with 2.1.327 and a scripted model that tries to get out:
//! - `--setting-sources ""`, `--restricted`, `--safe-mode`, `--strict-mcp-config`: no settings, hooks, memory files,
//!   plugins, skills or MCP servers of the user or the project, so none of their `allow` rules either
//! - `--tools ""` alone isn't enough: an `@path` in a prompt still attaches that file. `Read` is denied and mentions are
//!   switched off
//! - an `ask` rule for every tool: without it, commands it takes for harmless (`echo`, `ls`) run unasked
//! - `--restricted` keeps the file tools in the folder, through links too
//! - for a task that may only read, `--tools` leaves only those that do; the others are denied, and refused if it asks

use super::agent::{ASKED, Agent, Answer, Held, Job, Run, Silence, TICK, Work, converse, failure};
use super::child::{self, Child, Input, Next};
use super::find;
use daepilot_protocol::{ErrorKind, Failure};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const TOOLS: &[&str] = &[
    "Read",
    "Glob",
    "Grep",
    "Edit",
    "Write",
    "NotebookEdit",
    "Bash",
    "PowerShell",
];
/// Those that only read. They come first in `TOOLS`.
const READS: usize = 3;
/// The tool it answers a schema with; it does nothing.
const ANSWER: &str = "StructuredOutput";
/// What it is told when it may not.
const NO: &str = "The user didn't allow this.";
const ONLY_READS: &str = "This task may only read, and only in its folder.";

pub struct Claude;

impl Agent for Claude {
    fn id(&self) -> &'static str {
        "claude"
    }

    fn name(&self) -> &'static str {
        "Claude Code"
    }

    fn command(&self) -> Option<Vec<String>> {
        find::command("claude", &[".claude/local"])
    }

    fn held(&self, _work: Work) -> Held {
        Held::Strict
    }

    fn logged_in(&self, command: &[String]) -> Option<bool> {
        let (_, said) = child::ask(command, &["auth", "status", "--json"], ASKED)?;
        // (the rest of it names the account)
        serde_json::from_str::<Value>(&said[said.find('{')?..]).ok()?["loggedIn"].as_bool()
    }

    fn run(&self, command: &[String], job: &Job, run: &Arc<Run>) -> Result<Answer, Failure> {
        let session = new_uuid();
        let cwd = job.folder.as_ref().unwrap_or(&job.empty);
        let env = [("CLAUDE_CODE_DISABLE_FILE_MENTIONS", "1")];
        let child = Child::start(command, &args(job, &session), cwd, &env).map_err(|e| {
            Failure::new(
                ErrorKind::AgentFailed,
                format!("Claude Code didn't start: {e}"),
            )
        })?;
        run.holds(&child.tree);
        let mut talk = Talk {
            child,
            job,
            run,
            asks: Arc::default(),
            tools: HashMap::new(),
            sound: false,
        };
        talk.child.input.line(&initialize(job));
        // (the tool it answers with takes only an object)
        let first = match job.schema.as_ref().filter(|s| !s.is_object()) {
            Some(s) => format!("{}\n\n{}", job.prompt, s.instruction()),
            None => job.prompt.clone(),
        };
        let (text, data) = converse(job, &first, run, |p| talk.turn(p))?;
        // it saves the conversation on its way out
        talk.child.leave(Duration::from_secs(5));
        Ok(Answer {
            text,
            data,
            session,
        })
    }
}

/// The tools a task has, and those it hasn't.
fn tools(job: &Job) -> (&'static [&'static str], &'static [&'static str]) {
    TOOLS.split_at(match job.work() {
        Work::Answers => 0,
        Work::ReadOnly => READS,
        Work::Folder => TOOLS.len(),
    })
}

fn args(job: &Job, session: &str) -> Vec<String> {
    let (given, kept) = tools(job);
    let tools = given.join(",");
    let settings = json!({ "permissions": { "ask": given, "deny": kept } }).to_string();
    let fixed = "-p --verbose --include-partial-messages --input-format stream-json --output-format stream-json \
                 --strict-mcp-config --safe-mode --restricted --disable-slash-commands --permission-mode manual \
                 --permission-prompt-tool stdio --system-prompt-snapshot off";
    let mut a: Vec<String> = fixed.split_whitespace().map(String::from).collect();
    let more = [
        "--setting-sources",
        "",
        "--tools",
        &tools,
        "--settings",
        &settings,
        "--session-id",
        session,
    ];
    a.extend(more.map(String::from));
    if let Some(earlier) = &job.resume {
        a.extend(["--resume".into(), earlier.clone(), "--fork-session".into()]);
    }
    if let Some(m) = &job.model {
        a.extend(["--model".into(), m.clone()]);
    }
    a
}

/// The first message: what would be too long, or too private, for a command line.
fn initialize(job: &Job) -> Value {
    let mut request = json!({ "subtype": "initialize" });
    if job.folder.is_none() {
        request["systemPrompt"] = json!(job.answering());
    } else if let Some(s) = &job.system {
        request["appendSystemPrompt"] = json!(s);
    }
    if let Some(s) = job.schema.as_ref().filter(|s| s.is_object()) {
        let mut schema = s.raw.clone();
        // it silently drops a schema that names a draft
        schema.as_object_mut().unwrap().shift_remove("$schema");
        request["jsonSchema"] = schema;
    }
    json!({ "type": "control_request", "request_id": "init", "request": request })
}

/// The questions it has asked.
#[derive(Default)]
struct Asks {
    open: AtomicUsize,
    /// `tool_use_id`s that got a yes
    agreed: Mutex<HashSet<String>>,
    /// `request_id`s it took back
    withdrawn: Mutex<HashSet<String>>,
    over: AtomicBool,
}

struct Talk<'a> {
    child: Child,
    job: &'a Job,
    run: &'a Arc<Run>,
    asks: Arc<Asks>,
    /// `tool_use_id` → tool
    tools: HashMap<String, String>,
    /// it said what it holds, and that was as it should be
    sound: bool,
}

impl Drop for Talk<'_> {
    fn drop(&mut self) {
        self.asks.over.store(true, Ordering::SeqCst);
    }
}

impl Talk<'_> {
    /// A message, to its `result`.
    fn turn(&mut self, prompt: &str) -> Result<(String, Option<Value>), Failure> {
        // (one that starts with a slash would be taken for a command of its own)
        let lead = if prompt.trim_start().starts_with('/') {
            "\n"
        } else {
            ""
        };
        // (when it has ended already, the loop below says why)
        self.child.input.line(&json!({
            "type": "user", "session_id": "", "parent_tool_use_id": null,
            "message": { "role": "user", "content": format!("{lead}{prompt}") },
        }));
        let mut silence = Silence::new();
        // the last thing that went wrong, in its own category
        let mut trouble: Option<ErrorKind> = None;
        loop {
            let v = match self.child.next(TICK) {
                Next::Line(v) => v,
                Next::Quiet => {
                    if self.asks.open.load(Ordering::SeqCst) > 0 {
                        silence.heard();
                    }
                    silence.check()?;
                    continue;
                }
                Next::End => return Err(failure(&self.child.complaint())),
            };
            silence.heard();
            match v["type"].as_str().unwrap_or("") {
                "system" if v["subtype"] == "init" => self.inspect(&v)?,
                "system" if v["subtype"] == "api_retry" => {
                    // it would go on for minutes with a login that isn't one
                    if v["error"] == "authentication_failed" && v["attempt"].as_u64() >= Some(3) {
                        let words = "Claude Code isn't logged in: its login was refused";
                        return Err(Failure::new(ErrorKind::AgentLogin, words));
                    }
                }
                "stream_event" if v["parent_tool_use_id"].is_null() => {
                    let e = &v["event"];
                    if e["type"] == "message_start" {
                        self.run.anew();
                    } else if e["delta"]["type"] == "text_delta" {
                        self.run.text(e["delta"]["text"].as_str().unwrap_or(""));
                    }
                }
                "assistant" => {
                    trouble = v["error"].as_str().map(kind_of);
                    for c in v["message"]["content"].as_array().into_iter().flatten() {
                        if let (Some(id), Some(name)) = (c["id"].as_str(), c["name"].as_str()) {
                            self.tools.insert(id.into(), name.into());
                        }
                    }
                }
                "user" => self.used(&v)?,
                "control_request" if v["request"]["subtype"] == "can_use_tool" => self.asked(&v),
                "control_request" => {
                    let error = json!({ "subtype": "error", "request_id": v["request_id"], "error": "unsupported" });
                    self.child
                        .input
                        .line(&json!({ "type": "control_response", "response": error }));
                }
                "control_cancel_request" => {
                    let id = v["request_id"].as_str().unwrap_or("").to_string();
                    self.asks.withdrawn.lock().unwrap().insert(id);
                }
                "result" => return self.result(&v, trouble),
                _ => {}
            }
        }
    }

    /// What it says it holds, before the model answers. More than it was given: a version or a policy that doesn't
    /// keep to it.
    fn inspect(&mut self, init: &Value) -> Result<(), Failure> {
        let names = |v: &Value| -> Vec<String> {
            let one = |t: &Value| t.as_str().or(t["name"].as_str()).unwrap_or("?").to_string();
            v.as_array().into_iter().flatten().map(one).collect()
        };
        let (given, _) = tools(self.job);
        let mut extra = names(&init["tools"]);
        extra.retain(|t| t != ANSWER && !given.contains(&t.as_str()));
        extra.extend(names(&init["mcp_servers"]));
        let mode = init["permissionMode"].as_str().unwrap_or("?");
        if !["default", "manual"].contains(&mode) {
            extra.push(format!("permission mode {mode}"));
        }
        if extra.is_empty() {
            self.sound = true;
            return Ok(());
        }
        let words = format!(
            "this Claude Code can't be held to the task: it still has {}",
            extra.join(", ")
        );
        Err(Failure::new(ErrorKind::AgentFailed, words))
    }

    /// Results of tools. One that ran without a yes ends the task.
    fn used(&self, v: &Value) -> Result<(), Failure> {
        for c in v["message"]["content"].as_array().into_iter().flatten() {
            if c["type"] != "tool_result" || c["is_error"] == true {
                continue;
            }
            let id = c["tool_use_id"].as_str().unwrap_or("");
            let tool = self.tools.get(id).map_or("a tool", String::as_str);
            // (a yes for reading isn't one for whatever comes with the same id)
            let agreed =
                tools(self.job).0.contains(&tool) && self.asks.agreed.lock().unwrap().contains(id);
            if tool != ANSWER && !agreed {
                let words = format!("Claude Code used {tool} without asking and was ended");
                return Err(Failure::new(ErrorKind::AgentFailed, words));
            }
        }
        Ok(())
    }

    /// A tool wants to be used: reading in the folder is fine, the rest is asked. Each waits for its answer on a thread
    /// of its own, and the answer goes to that question alone: several may be open.
    fn asked(&self, v: &Value) {
        let text = |v: &Value| v.as_str().unwrap_or("").to_string();
        let (request, tool) = (text(&v["request_id"]), text(&v["request"]["tool_name"]));
        let id = text(&v["request"]["tool_use_id"]);
        let given = v["request"]["input"].clone();
        let (asks, input) = (self.asks.clone(), self.child.input.clone());
        let no = if self.job.read_only { ONLY_READS } else { NO };
        let folder = self
            .job
            .folder
            .as_ref()
            .filter(|_| tools(self.job).0.contains(&tool.as_str()));
        let Some(folder) = folder else {
            return answer(&input, &asks, &request, &id, given, Err(no));
        };
        if reads_inside(&tool, &given, folder) && spares(&tool, &given, folder, &self.job.home) {
            return answer(&input, &asks, &request, &id, given, Ok(()));
        }
        if self.job.read_only {
            return answer(&input, &asks, &request, &id, given, Err(no));
        }
        asks.open.fetch_add(1, Ordering::SeqCst);
        let answered = self.run.ask(&tool, given.clone());
        thread::spawn(move || {
            let still = || {
                !asks.over.load(Ordering::SeqCst)
                    && !asks.withdrawn.lock().unwrap().contains(&request)
            };
            let yes = answered(&still);
            if still() {
                let yes = if yes { Ok(()) } else { Err(no) };
                answer(&input, &asks, &request, &id, given, yes);
            }
            asks.open.fetch_sub(1, Ordering::SeqCst);
        });
    }

    fn result(
        &self,
        v: &Value,
        trouble: Option<ErrorKind>,
    ) -> Result<(String, Option<Value>), Failure> {
        let text = v["result"].as_str().unwrap_or("").to_string();
        if v["subtype"] == "error_max_structured_output_retries" {
            return Ok((text, None));
        }
        if v["is_error"] == true || v["subtype"] != "success" {
            let errors: Vec<&str> = v["errors"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let mut f = failure(
                if text.is_empty() {
                    errors.join("\n")
                } else {
                    text
                }
                .as_str(),
            );
            if let Some(kind) = trouble.filter(|k| *k != ErrorKind::AgentFailed) {
                f.kind = kind;
            }
            return Err(f);
        }
        if !self.sound {
            return Err(Failure::new(
                ErrorKind::AgentFailed,
                "Claude Code didn't say which tools it has",
            ));
        }
        Ok((
            text,
            v.get("structured_output").filter(|d| !d.is_null()).cloned(),
        ))
    }
}

/// `may`: or why not, in words for the model.
fn answer(
    input: &Input,
    asks: &Asks,
    request: &str,
    id: &str,
    given: Value,
    may: Result<(), &str>,
) {
    let response = match may {
        Ok(()) => {
            asks.agreed.lock().unwrap().insert(id.into());
            json!({ "behavior": "allow", "updatedInput": given })
        }
        Err(why) => json!({ "behavior": "deny", "message": why }),
    };
    let response = json!({ "subtype": "success", "request_id": request, "response": response });
    input.line(&json!({ "type": "control_response", "response": response }));
}

/// Its own categories of failure (`error` of a message).
fn kind_of(error: &str) -> ErrorKind {
    match error {
        "authentication_failed" | "oauth_org_not_allowed" => ErrorKind::AgentLogin,
        "rate_limit" | "billing_error" => ErrorKind::AgentLimit,
        _ => ErrorKind::AgentFailed,
    }
}

/// Whether this only reads, and only in `folder`.
fn reads_inside(tool: &str, input: &Value, folder: &Path) -> bool {
    let inside = |v: &Value| v.is_null() || v.as_str().is_some_and(|p| is_inside(folder, p));
    match tool {
        "Read" => input["file_path"].is_string() && inside(&input["file_path"]),
        "Grep" => inside(&input["path"]),
        // (a pattern is a path too)
        "Glob" => {
            inside(&input["path"]) && input["pattern"].is_string() && inside(&input["pattern"])
        }
        _ => false,
    }
}

/// Whether what it reads in `folder` isn't the daemon's own, as `keeps_out` says.
fn spares(tool: &str, input: &Value, folder: &Path, home: &Path) -> bool {
    let file = input["file_path"].as_str().filter(|_| tool == "Read");
    keeps_out(home, folder, file)
}

/// Whether reading `path` in `folder` shows nothing of `home`, the daemon's own: its token, other apps' tasks. None: it
/// searches. That is for the person to say wherever the home is in the folder: a search may be told to look anywhere.
pub fn keeps_out(home: &Path, folder: &Path, path: Option<&str>) -> bool {
    let folder = plain(folder);
    if !under(home, &folder) {
        return true;
    }
    let real = path.and_then(|p| folder.join(p).canonicalize().ok());
    real.is_some_and(|real| !under(&plain(&real), home))
}

/// Whether `path` is `folder` or in it, as written.
fn under(path: &Path, folder: &Path) -> bool {
    let low = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
    if cfg!(windows) {
        low(path).starts_with(low(folder))
    } else {
        path.starts_with(folder)
    }
}

/// Whether `path` is in `folder` (a canonical one), as written and after links. A path that is outside as written isn't
/// touched: on Windows, looking at one can sign in to a server.
pub fn is_inside(folder: &Path, path: &str) -> bool {
    let folder = plain(folder);
    // (Claude Code, for one, takes spaces around a path away before it reads)
    leads_inside(&folder, path) && (path.trim() == path || leads_inside(&folder, path.trim()))
}

fn leads_inside(folder: &Path, path: &str) -> bool {
    let mut full = PathBuf::new();
    for part in folder.join(path).components() {
        match part {
            Component::ParentDir => {
                full.pop();
            }
            Component::CurDir => {}
            p => full.push(p),
        }
    }
    if path.starts_with('~') || !under(&full, folder) {
        return false;
    }
    // what doesn't exist yet is where its nearest existing folder is
    full.ancestors()
        .find_map(|a| a.canonicalize().ok())
        .is_some_and(|real| under(&plain(&real), folder))
}

/// A canonical path the way programs write it (Windows: without `\\?\`).
pub fn plain(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}").into();
    }
    s.strip_prefix(r"\\?\")
        .map_or_else(|| path.to_path_buf(), PathBuf::from)
}

fn new_uuid() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("the system has random numbers");
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    [&h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..]].join("-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_reading_in_the_folder_goes_unasked() {
        let dir = crate::tasks::fake::temp();
        let folder = dir.path().join("in");
        std::fs::create_dir_all(folder.join("sub")).unwrap();
        std::fs::create_dir_all(dir.path().join("in-not")).unwrap();
        std::fs::write(dir.path().join("out.txt"), "x").unwrap();
        let folder = folder.canonicalize().unwrap();
        let here = plain(&folder);
        let out = plain(&dir.path().canonicalize().unwrap()).join("out.txt");
        let read = |p: &str| reads_inside("Read", &json!({ "file_path": p }), &folder);
        assert!(read("a.txt") && read("sub/../a.txt") && read(&here.join("sub").to_string_lossy()));
        assert!(!read("../out.txt") && !read("sub/../../out.txt") && !read("../in-not/x"));
        // some agents take the spaces around a path away
        assert!(!read(" ../out.txt") && !read(&format!("\t{}", out.display())) && !read(" ~/x"));
        assert!(read(" a.txt "));
        assert!(!read(&out.to_string_lossy()) && !read("~/x") && !read("//server/share/x"));
        assert!(!reads_inside("Read", &json!({}), &folder));
        assert!(reads_inside("Grep", &json!({ "pattern": "../x" }), &folder));
        assert!(!reads_inside(
            "Grep",
            &json!({ "pattern": "x", "path": ".." }),
            &folder
        ));
        assert!(reads_inside(
            "Glob",
            &json!({ "pattern": "**/*.rs" }),
            &folder
        ));
        assert!(!reads_inside(
            "Glob",
            &json!({ "pattern": "../*" }),
            &folder
        ));
        for tool in ["Bash", "Write", "Edit", "WebFetch"] {
            assert!(!reads_inside(
                tool,
                &json!({ "file_path": "a.txt" }),
                &folder
            ));
        }
        // a link out of the folder is outside
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path(), folder.join("link")).unwrap();
        #[cfg(windows)]
        {
            let mut link = std::process::Command::new("cmd");
            link.args(["/c", "mklink", "/J"])
                .arg(here.join("link"))
                .arg(dir.path())
                .output()
                .unwrap();
        }
        assert!(folder.join("link").join("out.txt").exists());
        assert!(!read("link/out.txt"));
    }

    #[test]
    fn ids_are_uuids() {
        let id = new_uuid();
        assert_eq!((id.len(), &id[14..15]), (36, "4"));
        assert_ne!(id, new_uuid());
    }
}
