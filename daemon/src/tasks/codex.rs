//! Codex, through `codex app-server`: JSON-RPC over stdio, the protocol its editor extension uses.
//!
//! What holds it, checked with 0.167.0 and a scripted model that tries to get out:
//! - without an environment (`environments: []`) and with the features below off, no shell, patch or script runs, the
//!   user's MCP servers don't start, and no instructions, skills or settings of a project count.
//! - skills are switched off one by one: else `$name` in a prompt brings in the user's, or the folder's
//! - its own AGENTS.md, the user's, is always there: no switch takes it out. With one, it isn't held to only answering
//! - in a folder `untrusted` asks before each command, reading ones too, but not before typing into one that runs: so
//!   none gets a terminal, and without one its input is closed. And the user's own rules (`rules/*.rules`) let
//!   commands through, and outside Windows so does Codex for those it takes for harmless
//! - it reads with commands, and nothing tells one that only reads from another: so it does no task that may only read

use super::agent::{
    ASKED, Agent, Answer, Held, Job, Run, Silence, Work, converse, failure as meaning_of,
};
use super::child::{self, Child};
use super::find;
use super::rpc::{Peer, Question, Rpc, words};
use crate::safe;
use daepilot_protocol::{ErrorKind, Failure};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Off for every task.
const OFF: [&str; 13] = [
    "apps",
    "plugins",
    "multi_agent",
    "multi_agent_v2",
    "image_generation",
    "view_image",
    "goals",
    "sleep_tool",
    "hooks",
    "tool_suggest",
    "skill_search",
    "memories",
    // what is typed into a terminal isn't asked about
    "unified_exec_tty",
];
/// Off for one that only answers.
const SHELL: [&str; 3] = ["shell_tool", "unified_exec", "code_mode_host"];
const SETTINGS: [&str; 5] = [
    // (the features `multi_agent` leave it its tools for sub-agents)
    "agents.enabled=false",
    "project_doc_max_bytes=0",
    "web_search=\"disabled\"",
    "notify=[]",
    "developer_instructions=\"\"",
];
/// The conversation, in the task's own folder: Codex gets it back to go on with it.
const TALK: &str = "talk.json";
/// How long it may take to start, and to make a thread.
const SETUP: Duration = Duration::from_secs(120);

/// With the folder of the user's own settings for it, if that isn't theirs.
pub struct Codex(pub Option<PathBuf>);

impl Codex {
    pub fn new() -> Codex {
        Codex(None)
    }

    /// Looked up when it's needed: the daemon may still wait for the user's environment.
    fn settings(&self) -> Option<PathBuf> {
        let named = || crate::env::var("CODEX_HOME").map(PathBuf::from);
        let own = self.0.clone().or_else(named);
        own.or_else(|| Some(find::home()?.join(".codex")))
    }
}

impl Agent for Codex {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn name(&self) -> &'static str {
        "Codex"
    }

    fn command(&self) -> Option<Vec<String>> {
        // the desktop app keeps a copy per build
        find::command("codex", &["AppData/Local/OpenAI/Codex/bin/*"])
    }

    fn held(&self, work: Work) -> Held {
        if work == Work::ReadOnly {
            return Held::No(
                "It reads by running commands, and what a command does besides can't be told.",
            );
        }
        if work == Work::Folder {
            return Held::Loose(
                "It runs commands that your own rules for Codex let through, and on macOS and Linux those it takes for harmless, and follows your own AGENTS.md for Codex, without asking.",
                "내가 Codex 규칙으로 허용해 둔 명령(macOS와 Linux에서는 스스로 해가 없다고 판단한 명령도)을 묻지 않고 실행하고, 내 Codex용 AGENTS.md 지침을 따라요.",
            );
        }
        let there = |f: &str| {
            let own = self.settings().map(|d| std::fs::metadata(d.join(f)));
            own.is_some_and(|m| m.is_ok_and(|m| m.len() > 0))
        };
        if there("AGENTS.md") || there("AGENTS.override.md") {
            return Held::Loose(
                "It follows your own AGENTS.md for Codex.",
                "내 Codex용 AGENTS.md 지침을 따라요.",
            );
        }
        Held::Strict
    }

    fn oldest(&self) -> &'static str {
        "0.167.0"
    }

    fn logged_in(&self, command: &[String]) -> Option<bool> {
        match child::ask(command, &["login", "status"], ASKED)?.0? {
            0 => Some(true),
            1 => Some(false),
            _ => None,
        }
    }

    fn run(&self, command: &[String], job: &Job, run: &Arc<Run>) -> Result<Answer, Failure> {
        let folder = job.folder.as_ref().unwrap_or(&job.empty);
        let own = job.own();
        let talk_file = own.map_err(|e| failed(e.to_string()))?.join(TALK);
        let child = Child::start(command, &args(job), folder, &[])
            .map_err(|e| failed(format!("Codex didn't start: {e}")))?;
        run.holds(&child.tree);
        let mut talk = Talk {
            job,
            rpc: Rpc::new(child, run),
            heard: Heard {
                strict: self.held(job.work()) == Held::Strict,
                in_folder: job.folder.is_some(),
                run: run.clone(),
                thread: String::new(),
                changes: HashMap::new(),
                items: vec![],
                awaited: None,
                message: String::new(),
                text: String::new(),
                turn: String::new(),
                trouble: None,
                over: None,
            },
        };
        talk.open(folder, &talk_file)?;
        // (it takes a schema, but only one of the strict kind: each property required, no others)
        let first = match &job.schema {
            Some(s) => format!("{}\n\n{}", job.prompt, s.instruction()),
            None => job.prompt.clone(),
        };
        let (text, data) = converse(job, &first, run, |p| talk.turn(p).map(|t| (t, None)))?;
        talk.rpc.child.leave(Duration::from_secs(5));
        let items = json!(talk.heard.items).to_string();
        safe::write_bytes(&talk_file, items.as_bytes())
            .map_err(|e| failed(format!("the conversation isn't saved: {e}")))?;
        Ok(Answer {
            text,
            data,
            session: talk.heard.thread,
        })
    }
}

fn failed(words: impl Into<String>) -> Failure {
    Failure::new(ErrorKind::AgentFailed, words)
}

fn args(job: &Job) -> Vec<String> {
    let mut a = vec!["app-server".to_string()];
    let shell: &[&str] = if job.folder.is_some() { &[] } else { &SHELL };
    for f in OFF.iter().chain(shell) {
        a.extend(["--disable".into(), f.to_string()]);
    }
    for s in SETTINGS {
        a.extend(["-c".into(), s.into()]);
    }
    a
}

struct Talk<'a> {
    job: &'a Job,
    rpc: Rpc,
    heard: Heard,
}

impl Talk<'_> {
    fn call(&mut self, method: &str, params: Value) -> Result<Value, Failure> {
        let answer = self
            .rpc
            .call(&mut self.heard, method, params, Some(SETUP))?;
        answer.map_err(|e| meaning_of(&words(&e)))
    }

    /// To a thread that is as it should be.
    fn open(&mut self, folder: &Path, talk: &Path) -> Result<(), Failure> {
        let who = json!({ "name": "daepilot", "title": "daepilot", "version": env!("CARGO_PKG_VERSION") });
        let hello = self.call(
            "initialize",
            json!({ "clientInfo": who, "capabilities": { "experimentalApi": true } }),
        )?;
        // `daepilot/0.167.0 (…)`
        let agent = hello["userAgent"].as_str().unwrap_or("");
        let version = agent
            .split_once('/')
            .and_then(|(_, v)| find::version_in(v))
            .ok_or_else(|| failed("Codex doesn't say its version"))?;
        let oldest = Codex(None).oldest();
        if find::older(&version, oldest) {
            return Err(failed(format!(
                "Codex {version} is too old: update it to {oldest} or later"
            )));
        }
        self.rpc.tell("initialized", json!({}));
        let account = self.call("account/read", json!({}))?;
        if account["account"].is_null() && account["requiresOpenaiAuth"] == true {
            let words = "Codex isn't logged in: run `codex login`";
            return Err(Failure::new(ErrorKind::AgentLogin, words));
        }

        // there is no switch for all of them
        let read = self.call("config/read", json!({ "cwd": folder }))?;
        let servers = read["config"]["mcp_servers"].as_object();
        let off: Map<String, Value> = servers
            .into_iter()
            .flat_map(|s| s.keys())
            .map(|name| (name.clone(), json!({ "enabled": false })))
            .collect();
        // a skill comes into the conversation when the prompt has its name, whatever else is off
        let ask = json!({ "cwds": [folder], "forceReload": true });
        let found = self.call("skills/list", ask)?;
        let lists = found["data"].as_array().into_iter().flatten();
        let skills: Vec<Value> = lists
            .flat_map(|l| l["skills"].as_array().into_iter().flatten())
            .map(|s| json!({ "name": s["name"], "enabled": false }))
            .collect();
        let skills = json!({ "include_instructions": false, "config": skills });
        let mut config = json!({ "mcp_servers": off, "skills": skills });
        // (one that is saved is in the user's own list of conversations, prompts and all, for good)
        let mut params = json!({
            "cwd": folder, "approvalPolicy": "untrusted", "sandbox": "read-only",
            "ephemeral": true, "experimentalRawEvents": true, "approvalsReviewer": "user",
        });
        if self.job.folder.is_some() {
            // else the project's own settings count
            let path = folder.to_string_lossy().into_owned();
            config["projects"] = json!({ path: { "trust_level": "untrusted" } });
            if let Some(s) = &self.job.system {
                params["developerInstructions"] = json!(s);
            }
        } else {
            params["baseInstructions"] = json!(self.job.answering());
            params["environments"] = json!([]);
        }
        params["config"] = config;
        if let Some(m) = &self.job.model {
            params["model"] = json!(m);
        }
        let made = self.call("thread/start", params)?;
        let id = made["thread"]["id"].as_str().filter(|id| !id.is_empty());
        self.heard.thread = id.ok_or_else(|| failed("Codex made no thread"))?.into();
        if self.job.resume.is_some() {
            let items: Option<Vec<Value>> = safe::read(talk);
            let items = items.ok_or_else(|| failed("Codex's earlier conversation is gone"))?;
            let params = json!({ "threadId": self.heard.thread, "items": items });
            self.call("thread/inject_items", params)?;
            self.heard.items = items;
        }
        Ok(())
    }

    /// A message, to the end of what it does with it.
    fn turn(&mut self, prompt: &str) -> Result<String, Failure> {
        let input = json!([{ "type": "text", "text": prompt }]);
        let mut params = json!({ "threadId": self.heard.thread, "input": input });
        if self.job.folder.is_none() {
            params["environments"] = json!([]);
        }
        let h = &mut self.heard;
        (h.over, h.trouble) = (None, None);
        h.text.clear();
        h.awaited = Some(prompt.into());
        let started = self.call("turn/start", params)?;
        self.heard.turn = started["turn"]["id"].as_str().unwrap_or("").into();
        let mut silence = Silence::new();
        loop {
            if let Some((id, over)) = self.heard.over.take()
                && id == self.heard.turn
            {
                return over.map(|()| self.heard.text.clone());
            }
            self.rpc.step(&mut self.heard, &mut silence)?;
        }
    }
}

/// What it says while it works.
struct Heard {
    strict: bool,
    in_folder: bool,
    run: Arc<Run>,
    thread: String,
    /// what it wants to change in files, by the id of the item: the question about it only has that
    changes: HashMap<String, Value>,
    /// the conversation: what we said, and from there on what it said and did
    items: Vec<Value>,
    /// a prompt that isn't in it yet. What comes before is Codex's own, and it makes that anew
    awaited: Option<String>,
    /// the message `text` is of
    message: String,
    text: String,
    turn: String,
    /// the last thing that went wrong
    trouble: Option<Failure>,
    /// the turn that ended, and how
    over: Option<(String, Result<(), Failure>)>,
}

impl Heard {
    /// Whether this is about another thread than ours: what a sub-agent says is no answer.
    fn elsewhere(&self, params: &Value) -> bool {
        params["threadId"]
            .as_str()
            .is_some_and(|t| t != self.thread)
    }

    /// The next thing in the conversation, as the model gets it.
    fn item(&mut self, item: &Value) {
        if let Some(prompt) = &self.awaited {
            if item["role"] != "user" || item["content"][0]["text"] != prompt.as_str() {
                return;
            }
            self.awaited = None;
        }
        if item["role"] != "developer" {
            self.items.push(item.clone());
        }
    }

    /// Something of it is done.
    fn done(&mut self, rpc: &Rpc, params: &Value) -> Result<(), Failure> {
        let item = &params["item"];
        let (kind, id) = (
            item["type"].as_str().unwrap_or(""),
            item["id"].as_str().unwrap_or(""),
        );
        if kind == "agentMessage" && !self.elsewhere(params) {
            self.message = id.into();
            self.text = item["text"].as_str().unwrap_or("").into();
        }
        const TOOLS: [&str; 8] = [
            "commandExecution",
            "fileChange",
            "mcpToolCall",
            "dynamicToolCall",
            "collabAgentToolCall",
            "webSearch",
            "imageView",
            "imageGeneration",
        ];
        let ran = TOOLS.contains(&kind)
            && !matches!(item["status"].as_str(), Some("failed" | "declined"))
            && !rpc.agreed(id);
        // (its rules may let a command through; nothing lets a change through)
        if ran && (!self.in_folder && self.strict || kind == "fileChange") {
            let words = format!("Codex used a tool ({kind}) without asking and was ended");
            return Err(failed(words));
        }
        Ok(())
    }
}

impl Peer for Heard {
    fn told(&mut self, rpc: &Rpc, method: &str, params: &Value) -> Result<(), Failure> {
        match method {
            "serverRequest/resolved" => rpc.withdraw(&params["requestId"]),
            // (a tool is one, wherever it runs)
            "item/completed" => self.done(rpc, params)?,
            "item/commandExecution/terminalInteraction" if params["stdin"] != "" => {
                return Err(failed(
                    "Codex typed into a program without asking and was ended",
                ));
            }
            _ if self.elsewhere(params) => {}
            "rawResponseItem/completed" => self.item(&params["item"]),
            "item/started" if params["item"]["type"] == "fileChange" => {
                let id = params["item"]["id"].as_str().unwrap_or("");
                self.changes
                    .insert(id.into(), params["item"]["changes"].clone());
            }
            "item/fileChange/patchUpdated" => {
                let id = params["itemId"].as_str().unwrap_or("");
                self.changes.insert(id.into(), params["changes"].clone());
            }
            "item/agentMessage/delta" => {
                let id = params["itemId"].as_str().unwrap_or("");
                if id != self.message {
                    self.message = id.into();
                    self.run.anew();
                }
                self.run.text(params["delta"].as_str().unwrap_or(""));
            }
            "error" => self.trouble = Some(what(&params["error"])),
            "turn/completed" => {
                let turn = &params["turn"];
                let end = match turn["status"].as_str().unwrap_or("") {
                    "completed" => Ok(()),
                    "failed" if turn["error"].is_object() => Err(what(&turn["error"])),
                    _ => Err(self
                        .trouble
                        .take()
                        .unwrap_or_else(|| failed("Codex stopped before it was done"))),
                };
                self.over = Some((turn["id"].as_str().unwrap_or("").into(), end));
            }
            _ => {}
        }
        Ok(())
    }

    fn asked(&mut self, rpc: &Rpc, id: Value, method: &str, params: &Value) -> Result<(), Failure> {
        if self.elsewhere(params) {
            rpc.unknown(id);
            return Ok(());
        }
        // `seen`: the person can tell what a yes is to, and it is only to this
        let (tool, seen, given) = match method {
            "item/commandExecution/requestApproval" => (
                "Command",
                params["command"].is_string()
                    && matches!(params["kind"].as_str(), None | Some("command")),
                shown(
                    params,
                    &[
                        "command",
                        "cwd",
                        "reason",
                        "additionalPermissions",
                        "networkApprovalContext",
                    ],
                ),
            ),
            "item/fileChange/requestApproval" => {
                let id = params["itemId"].as_str().unwrap_or("");
                let mut given = shown(params, &["reason"]);
                given["changes"] = json!(self.changes.get(id));
                let once = params["grantRoot"].is_null();
                ("Edit", once && !given["changes"].is_null(), given)
            }
            // more rights, or something to choose: nobody is asked
            "item/permissions/requestApproval" => {
                rpc.reply(id, json!({ "permissions": {} }));
                return Ok(());
            }
            "item/tool/requestUserInput" => {
                rpc.reply(id, json!({ "answers": {} }));
                return Ok(());
            }
            "mcpServer/elicitation/request" => {
                rpc.reply(id, json!({ "action": "decline" }));
                return Ok(());
            }
            _ => {
                rpc.unknown(id);
                return Ok(());
            }
        };
        let q = Question {
            id,
            item: params["itemId"].as_str().unwrap_or("").into(),
            yes: json!({ "decision": "accept" }),
            no: json!({ "decision": "decline" }),
        };
        if self.in_folder && seen {
            rpc.put(q, tool.into(), given);
        } else {
            rpc.answer(q, false);
        }
        Ok(())
    }
}

/// What the person is shown of a question: those of its parts that are there.
fn shown(params: &Value, parts: &[&str]) -> Value {
    let there = parts.iter().filter(|p| !params[**p].is_null());
    there.map(|p| (p.to_string(), params[*p].clone())).collect()
}

/// Why it failed, by its own category when that says more.
fn what(error: &Value) -> Failure {
    let mut f = meaning_of(error["message"].as_str().unwrap_or(""));
    match error["codexErrorInfo"].as_str() {
        Some("usageLimitExceeded" | "rateLimitExceeded" | "sessionBudgetExceeded") => {
            f.kind = ErrorKind::AgentLimit;
        }
        Some("unauthorized") => f.kind = ErrorKind::AgentLogin,
        _ => {}
    }
    f
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_users_own_instructions_loosen_it() {
        let dir = crate::tasks::fake::temp();
        let codex = Codex(Some(dir.path().into()));
        assert_eq!(codex.held(Work::Answers), Held::Strict);
        std::fs::write(dir.path().join("AGENTS.md"), "").unwrap();
        assert_eq!(codex.held(Work::Answers), Held::Strict);
        std::fs::write(dir.path().join("AGENTS.override.md"), "Be brief.").unwrap();
        assert!(matches!(codex.held(Work::Answers), Held::Loose(..)));
        assert!(matches!(codex.held(Work::Folder), Held::Loose(..)));
    }
}
