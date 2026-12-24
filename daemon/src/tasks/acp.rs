//! Every agent that speaks the Agent Client Protocol (JSON-RPC over stdio): one runner, and per agent how it is started
//! and how far that holds it.
//!
//! The daemon offers no file system and no terminal, answers every permission request itself or asks the person, and
//! only ever gives a yes for once. That holds an agent as far as it asks. What each does without asking was tried with a
//! scripted model:
//! - OpenCode 1.19.6: `permission` has a rule for every tool, and what is denied isn't even offered to the model. But a
//!   folder's `.opencode/plugin/*.js` runs, `--pure` or not, and reading in a subfolder brings its AGENTS.md
//! - Copilot 1.0.122: `--available-tools=none` leaves none. In a folder it reads AGENTS.md in spite of
//!   `--no-custom-instructions`, runs the commands in `.github/hooks`, and doesn't ask for `echo` or `Get-ChildItem`
//! - Antigravity 1.5.28 (with its real model): its `deny` settings don't hold, a hook of ours before every tool does
//!   (tried with names; that `.*` fits the ones it may get later is what its documentation says). But since 1.5.25 a
//!   hook that fails or takes too long lets the tool through, and what it did is known only afterwards: not strict
//!
//! For a task that may only read, these three are given only what reads, and whatever else they ask for is refused. If
//! they do it all the same, by what they say of it, the task ends. OpenCode and Copilot were tried with a scripted
//! model, Antigravity with a stand-in only.
//!
//! Droid 1.28.0 isn't logged in here and the others aren't installed. What they do is known only from their
//! documentation and from Maestro, which drives them, so nothing is promised for them.

use super::agent::{Agent, Answer, Held, Job, Run, Work, converse, failure};
use super::child::Child;
use super::rpc::{Peer, Question, Rpc, words};
use super::{claude, find, store};
use crate::safe;
use daepilot_protocol::{ErrorKind, Failure};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long it may take to start, and to make or load a conversation.
const SETUP: Duration = Duration::from_secs(120);
/// What some leave in the folder that is a task's own, and make again: megabytes each time.
const WASTE: [&str; 2] = ["tmp", "antigravity-cli/builtin"];
/// How long it may try again by itself after its provider said that the limit is reached.
const STUCK: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });
/// How often it is told to go on after it stopped at something that wasn't allowed.
const NUDGES: usize = 5;

pub struct Acp {
    pub id: &'static str,
    pub name: &'static str,
    pub bin: &'static str,
    pub dirs: &'static [&'static str],
    /// what is below was tried with this version, or is known to hold from it on
    pub oldest: &'static str,
    pub answers: Held,
    pub folder: Held,
    /// why it does no task that may only read; None: it is held to one as to any in a folder
    pub not_read_only: Option<&'static str>,
    /// a conversation can be gone on from twice: it is in a folder of the task's own, which is copied
    pub forks: bool,
    pub login: Login,
    pub set_up: fn(&Job) -> io::Result<Setup>,
    /// the modes in which it asks before it does something. Not empty: it must be in one
    pub modes: &'static [&'static str],
    /// what never happens in a folder without a yes, by kind of tool: if it does, the task ends
    pub asks: &'static [&'static str],
    /// what it says about a tool's paths can be relied on, so reading in the folder needs no question
    pub reads: bool,
    /// it sends notices as if they were the answer; those have no message id
    pub notices: bool,
}

/// How to tell that it is logged in: files under the user's home (only that they are there), or variables.
pub struct Login {
    pub files: &'static [&'static str],
    pub env: &'static [&'static str],
    pub how: &'static str,
}

/// What this one task is started with.
#[derive(Default)]
pub struct Setup {
    args: Vec<String>,
    env: Vec<(&'static str, String)>,
    /// `_meta` of a new session
    meta: Option<Value>,
    /// it has the system prompt. Else that goes before the first message
    told: bool,
    /// it was started with the model
    model: bool,
    /// it is started in an empty folder, and only told the one to work in
    apart: bool,
}

/// All kinds of tools that do something.
const ALL: &[&str] = &[
    "read", "search", "edit", "delete", "move", "execute", "fetch",
];
/// What it may do that may only read. (`think` does nothing at all.)
const READS: &[&str] = &["read", "search", "think"];

const UNKNOWN: Held = Held::Loose(
    "It keeps your own settings for it, with their instructions, hooks and MCP servers, and may read files anywhere and run commands without asking.",
    "내가 해 둔 설정(지침, 훅, MCP 서버)을 그대로 쓰고, 묻지 않고 컴퓨터 어디서든 파일을 읽거나 명령을 실행할 수 있어요.",
);

/// One that keeps the user's settings and is only known to ask in one of `modes`.
const fn unknown(
    names: [&'static str; 3],
    dirs: &'static [&'static str],
    oldest: &'static str,
    set_up: fn(&Job) -> io::Result<Setup>,
    modes: &'static [&'static str],
    login: Login,
) -> Acp {
    let [id, name, bin] = names;
    Acp {
        id,
        name,
        bin,
        dirs,
        oldest,
        answers: UNKNOWN,
        folder: UNKNOWN,
        not_read_only: Some("It may run commands without asking."),
        forks: false,
        login,
        set_up,
        modes,
        asks: &[],
        reads: true,
        notices: false,
    }
}

pub fn agents() -> Vec<Acp> {
    vec![
        Acp {
            id: "opencode",
            name: "OpenCode",
            bin: "opencode",
            dirs: &[".opencode/bin"],
            oldest: "1.19.6",
            answers: Held::Strict,
            folder: Held::Loose(
                "It runs plugins that are in the folder or in the repository around it (.opencode), and follows AGENTS.md files there, without asking.",
                "폴더나 그 폴더가 든 저장소에 있는 플러그인(.opencode)을 묻지 않고 실행하고, 거기 있는 AGENTS.md 지침을 따라요.",
            ),
            not_read_only: None,
            forks: true,
            login: Login {
                files: &[".local/share/opencode/auth.json"],
                env: &[],
                how: "run `opencode auth login`",
            },
            set_up: opencode,
            modes: &[],
            asks: ALL,
            reads: true,
            notices: false,
        },
        Acp {
            id: "copilot",
            name: "GitHub Copilot",
            bin: "copilot",
            dirs: &["AppData/Local/Microsoft/WinGet/Links"],
            oldest: "1.0.122",
            answers: Held::Strict,
            folder: Held::Loose(
                "It runs the hooks that are set up in the folder (.github/hooks) and commands it takes for read-only, and follows instruction files there, without asking.",
                "폴더에 설정된 훅(.github/hooks)과 스스로 읽기 전용이라고 판단한 명령을 묻지 않고 실행하고, 거기 있는 지침 파일을 따라요.",
            ),
            not_read_only: None,
            forks: true,
            login: Login {
                files: &[
                    "AppData/Roaming/GitHub CLI/hosts.yml",
                    ".config/gh/hosts.yml",
                ],
                env: &["COPILOT_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"],
                // (its own settings folder, where `copilot login` may leave a login, isn't used)
                how: "log in with GitHub's command line, `gh auth login`",
            },
            set_up: copilot,
            modes: &[],
            asks: &["edit", "delete", "move"],
            // it calls writing outside the folder a `read` of it
            reads: false,
            notices: true,
        },
        Acp {
            id: "antigravity",
            name: "Antigravity",
            bin: "agy",
            dirs: &[
                "AppData/Local/agy/bin",
                "AppData/Local/Microsoft/WinGet/Links",
            ],
            oldest: "1.5.28",
            answers: Held::Loose(
                "It has all its tools, and only a hook keeps it from them. If that hook fails, it can read a file or run a command before it is ended.",
                "도구를 모두 가지고 있고 훅 하나로만 막아 둬요. 훅이 실패하면, 종료되기 전에 파일을 읽거나 명령을 실행할 수 있어요.",
            ),
            folder: Held::Loose(
                "It follows the instructions, hooks and plugins that are in the folder (AGENTS.md, GEMINI.md, .agents) without asking. Only a hook makes it ask: if that fails, it can read a file or run a command before it is ended.",
                "폴더에 있는 지침, 훅, 플러그인(AGENTS.md, GEMINI.md, .agents)을 묻지 않고 따르고 실행해요. 묻게 하는 것도 훅 하나라서, 훅이 실패하면 종료되기 전에 파일을 읽거나 명령을 실행할 수 있어요.",
            ),
            not_read_only: None,
            forks: true,
            login: Login {
                files: &[],
                env: &[],
                how: "start `agy` once and sign in",
            },
            set_up: antigravity,
            modes: &["default"],
            asks: ALL,
            reads: true,
            notices: false,
        },
        unknown(
            ["grok", "Grok Build", "grok"],
            &[".grok/bin"],
            "1.0.100",
            |_| Ok(plain("agent stdio")),
            &["default"],
            Login {
                files: &[".grok/auth.json"],
                env: &["XAI_API_KEY"],
                how: "run `grok login`",
            },
        ),
        unknown(
            ["kimi", "Kimi Code", "kimi"],
            &[".kimi-code/bin"],
            "0.29.0",
            |_| Ok(plain("acp")),
            &["default"],
            Login {
                files: &[".kimi-code/credentials"],
                env: &[],
                how: "run `kimi login`",
            },
        ),
        unknown(
            ["mistral-vibe", "Mistral Vibe", "vibe-acp"],
            &[],
            "3.1.4",
            |_| Ok(plain("")),
            &["ask"],
            Login {
                files: &[".vibe/.env", ".vibe/oidc_tokens.json"],
                env: &["MISTRAL_API_KEY"],
                how: "run `vibe-acp --setup`",
            },
        ),
        Acp {
            // (which tools it has can be said, but not in which mode it starts)
            answers: Held::Loose(
                "It keeps your own settings for it, with their instructions and hooks, and one of its tools, which runs scripts.",
                "내가 해 둔 설정(지침, 훅)을 그대로 쓰고, 스크립트를 실행하는 도구 하나가 남아 있어요.",
            ),
            folder: Held::Loose(
                "It keeps your own settings for it, with their instructions and hooks, and may change files and run commands without asking, in the folder and elsewhere.",
                "내가 해 둔 설정(지침, 훅)을 그대로 쓰고, 폴더 안팎에서 묻지 않고 파일을 바꾸거나 명령을 실행할 수 있어요.",
            ),
            not_read_only: Some("It may change files and run commands without asking."),
            ..unknown(
                ["droid", "Factory Droid", "droid"],
                &["bin"],
                // before, sessions leaked into each other
                "1.12.1",
                droid,
                &[],
                Login {
                    files: &[
                        ".factory/auth.v2.keyring",
                        ".factory/auth.v2.file",
                        ".factory/auth.json",
                    ],
                    env: &["FACTORY_API_KEY"],
                    how: "start `droid` once and log in",
                },
            )
        },
        unknown(
            ["hermes", "Hermes Agent", "hermes"],
            &["AppData/Local/hermes/bin"],
            "0.20.0",
            |_| Ok(plain("acp")),
            &["default"],
            Login {
                files: &[
                    "AppData/Local/hermes/auth.json",
                    "AppData/Local/hermes/.env",
                    ".hermes/auth.json",
                    ".hermes/.env",
                ],
                env: &[],
                how: "run `hermes setup`",
            },
        ),
    ]
}

fn plain(args: &str) -> Setup {
    Setup {
        args: args.split_whitespace().map(String::from).collect(),
        ..Setup::default()
    }
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn opencode(job: &Job) -> io::Result<Setup> {
    let own = job.own()?;
    let (config, system) = (own.join("config"), own.join("system.md"));
    safe::create_dir(&config)?;
    let mut rules = json!({ "*": "deny" });
    // a title costs a request of its own; formatters and language servers are programs of the project
    let mut settings = json!({
        "autoupdate": false, "share": "disabled", "snapshot": false, "formatter": false, "lsp": false,
        "agent": { "title": { "disable": true } },
    });
    if job.folder.is_some() {
        let reads = ["read", "glob", "grep", "list"];
        let more: &[&str] = match job.read_only {
            true => &[],
            false => &["edit", "bash", "external_directory"],
        };
        for tool in reads.iter().chain(more) {
            rules[*tool] = json!("ask");
        }
    } else {
        settings["agent"]["build"] = json!({ "prompt": "Follow the instructions below." });
    }
    if let Some(s) = job.instructions() {
        // (a file: a variable holds only so much)
        safe::write_bytes(&system, s.as_bytes())?;
        settings["instructions"] = json!([system]);
    }
    settings["permission"] = rules;
    let on = || "1".to_string();
    Ok(Setup {
        env: vec![
            ("OPENCODE_CONFIG_CONTENT", settings.to_string()),
            ("OPENCODE_CONFIG_DIR", text(&config)),
            ("XDG_CONFIG_HOME", text(&config)),
            ("OPENCODE_CONFIG", String::new()),
            ("OPENCODE_PERMISSION", String::new()),
            // its `~`: the user's `~/.opencode` would bring MCP servers. The login is somewhere else
            ("OPENCODE_TEST_HOME", text(&own)),
            ("OPENCODE_DB", text(&own.join("opencode.db"))),
            ("OPENCODE_DISABLE_PROJECT_CONFIG", on()),
            ("OPENCODE_DISABLE_CLAUDE_CODE", on()),
            ("OPENCODE_DISABLE_EXTERNAL_SKILLS", on()),
            ("OPENCODE_DISABLE_AUTOUPDATE", on()),
        ],
        told: true,
        // (it starts `rg`, and Windows looks for that where the process is, before it looks anywhere else)
        apart: true,
        ..plain("acp --pure --print-logs --log-level ERROR")
    })
}

fn copilot(job: &Job) -> io::Result<Setup> {
    let own = job.own()?;
    let mut s = plain(
        "--acp --stdio --no-custom-instructions --disable-builtin-mcps --no-auto-update --disallow-temp-dir --no-color",
    );
    let shell = if cfg!(windows) { "powershell" } else { "bash" };
    let tools: &[&str] = match job.work() {
        Work::Answers => &["none"],
        Work::ReadOnly => &["view", "grep", "glob"],
        Work::Folder => &["view", "grep", "glob", "create", "edit", shell],
    };
    let tools = tools.iter().map(|t| format!("--available-tools={t}"));
    s.args.extend(tools);
    if let Some(m) = &job.model {
        s.args.push(format!("--model={m}"));
    }
    if let Some(system) = job.instructions() {
        safe::write_bytes(&own.join("copilot-instructions.md"), system.as_bytes())?;
    }
    // it reads in the temporary folder without asking
    let temp = own.join("tmp");
    safe::create_dir(&temp)?;
    s.env = vec![
        ("COPILOT_HOME", text(&own)),
        ("COPILOT_AUTO_UPDATE", "false".into()),
        ("COPILOT_PLUGIN_DIR_ONLY", "true".into()),
        ("COPILOT_ALLOW_ALL", "false".into()),
        ("COPILOT_CUSTOM_INSTRUCTIONS_DIRS", String::new()),
        ("TEMP", text(&temp)),
        ("TMP", text(&temp)),
        ("TMPDIR", text(&temp)),
    ];
    (s.told, s.model) = (true, true);
    Ok(s)
}

fn antigravity(job: &Job) -> io::Result<Setup> {
    let own = job.own()?;
    // a hook decides before each tool
    let hook = |tools: &str, decision: &str| {
        let said = json!({ "decision": decision, "reason": "not available here" }).to_string();
        // `cmd` hands the quotes on, a shell wouldn't
        let command = if cfg!(windows) {
            format!("echo {said}")
        } else {
            format!("echo '{said}'")
        };
        json!({ "matcher": tools, "hooks": [{ "type": "command", "command": command }] })
    };
    let reads = "read_file";
    let more = "run_command|write_file|edit_file|search_web|manage_task";
    let never = "send_message|schedule|invoke_subagent|define_subagent|manage_subagents|run_workflow|swarm|ask_question";
    let hooks = match job.work() {
        // (`*` is said to fit every tool, but it also has an error for it; one that is wrong would let all through)
        Work::Answers => json!([hook(&format!("{reads}|{more}|{never}|.*"), "deny")]),
        Work::ReadOnly => json!([
            hook(reads, "force_ask"),
            hook(&format!("{more}|{never}"), "deny")
        ]),
        Work::Folder => json!([
            hook(&format!("{reads}|{more}"), "force_ask"),
            hook(never, "deny")
        ]),
    };
    let config = own.join("config");
    safe::create_dir(&config)?;
    let hooks = json!({ "daepilot": { "PreToolUse": hooks } });
    safe::write_bytes(&config.join("hooks.json"), hooks.to_string().as_bytes())?;
    let mut s = plain(
        "acp --include-default-customizations=false --sandbox --disable-telemetry --gemini-dir",
    );
    s.args.push(text(&own));
    let meta = |t| json!({ "antigravity": { "systemPrompt": { "append": t } } });
    (s.meta, s.told) = (job.instructions().map(meta), true);
    Ok(s)
}

fn droid(job: &Job) -> io::Result<Setup> {
    let mut s = plain("exec --output-format acp --only-tools");
    s.args.push(match job.folder {
        Some(_) => "Read,Glob,Grep,LS,Edit,Create,Execute".into(),
        // (it wants one at least; this is a list it keeps for itself)
        None => "TodoWrite".into(),
    });
    if let Some(m) = &job.model {
        s.args.extend(["-m".into(), m.clone()]);
    }
    s.model = true;
    Ok(s)
}

impl Agent for Acp {
    fn id(&self) -> &'static str {
        self.id
    }

    fn name(&self) -> &'static str {
        self.name
    }

    fn command(&self) -> Option<Vec<String>> {
        find::command(self.bin, self.dirs)
    }

    fn held(&self, work: Work) -> Held {
        match (work, self.not_read_only) {
            (Work::Answers, _) => self.answers,
            (Work::ReadOnly, Some(why)) => Held::No(why),
            _ => self.folder,
        }
    }

    fn forks(&self) -> bool {
        self.forks
    }

    fn oldest(&self) -> &'static str {
        self.oldest
    }

    /// Only a yes: there may be a login where nobody looks.
    fn logged_in(&self, _command: &[String]) -> Option<bool> {
        let home = find::home()?;
        let set = |n: &&str| crate::env::var(n).is_some();
        // (what a logout leaves is empty, or `{}`)
        let there =
            |f: &&str| std::fs::metadata(home.join(f)).is_ok_and(|m| m.is_dir() || m.len() > 4);
        (self.login.env.iter().any(set) || self.login.files.iter().any(there)).then_some(true)
    }

    fn run(&self, command: &[String], job: &Job, run: &Arc<Run>) -> Result<Answer, Failure> {
        let failed = |e: io::Error| {
            let words = format!("{} didn't start: {e}", self.name);
            Failure::new(ErrorKind::AgentFailed, words)
        };
        let setup = (self.set_up)(job).map_err(failed)?;
        let env: Vec<_> = setup.env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let folder = job.folder.as_ref().unwrap_or(&job.empty);
        let start = if setup.apart { &job.empty } else { folder };
        let child = Child::start(command, &setup.args, start, &env).map_err(failed)?;
        run.holds(&child.tree);
        let mut talk = Talk {
            agent: self,
            job,
            rpc: Rpc::new(child, run),
            heard: Heard {
                agent: self,
                job,
                run: run.clone(),
                live: false,
                session: String::new(),
                tools: HashMap::new(),
                ended: HashSet::new(),
                text: String::new(),
                message: Value::Null,
                anew: true,
                stuck: None,
                refusal: String::new(),
                noes: 0,
                trouble: None,
            },
        };
        talk.open(folder, &setup, || self.version(command))?;
        let mut first = job.prompt.clone();
        if let Some(system) = job
            .instructions()
            .filter(|_| !setup.told && job.resume.is_none())
        {
            first = format!("{system}\n\n{first}");
        }
        if let Some(s) = &job.schema {
            first = format!("{first}\n\n{}", s.instruction());
        }
        let (text, data) = converse(job, &first, run, |p| talk.turn(p).map(|t| (t, None)))?;
        // it may save the conversation on its way out
        talk.rpc.child.leave(Duration::from_secs(5));
        for waste in WASTE {
            let _ = std::fs::remove_dir_all(job.file(store::OWN).join(waste));
        }
        Ok(Answer {
            text,
            data,
            session: talk.heard.session,
        })
    }
}

struct Talk<'a> {
    agent: &'a Acp,
    job: &'a Job,
    rpc: Rpc,
    heard: Heard<'a>,
}

impl Talk<'_> {
    fn fail(&self, words: impl std::fmt::Display) -> Failure {
        let words = format!("{} {words}", self.agent.name);
        Failure::new(ErrorKind::AgentFailed, words)
    }

    /// Asks it something that has an answer soon.
    fn call(&mut self, method: &str, params: Value) -> Result<Value, Failure> {
        let answer = self
            .rpc
            .call(&mut self.heard, method, params, Some(SETUP))?;
        answer.map_err(|e| self.refused(&e))
    }

    fn refused(&self, e: &Value) -> Failure {
        // (its own words may hold a code to log in with)
        if e["code"] == -32000 {
            let (name, how) = (self.agent.name, self.agent.login.how);
            let words = format!("{name} isn't logged in: {how}");
            return Failure::new(ErrorKind::AgentLogin, words);
        }
        failure(&words(e))
    }

    /// To a conversation that is as it should be.
    fn open(
        &mut self,
        folder: &Path,
        setup: &Setup,
        version: impl Fn() -> Option<String>,
    ) -> Result<(), Failure> {
        let hello = self.call(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false },
                "clientInfo": { "name": "daepilot", "version": env!("CARGO_PKG_VERSION") },
            }),
        )?;
        let own = hello["agentInfo"]["version"].as_str();
        let oldest = self.agent.oldest;
        match own.and_then(find::version_in).or_else(version) {
            Some(v) if !find::older(&v, oldest) => {}
            Some(v) => {
                return Err(self.fail(format!("{v} is too old: update it to {oldest} or later")));
            }
            None => return Err(self.fail("doesn't say its version")),
        }

        let mut params = json!({ "cwd": folder, "mcpServers": [] });
        if let Some(meta) = &setup.meta {
            params["_meta"] = meta.clone();
        }
        let session = if let Some(earlier) = &self.job.resume {
            if hello["agentCapabilities"]["loadSession"] != true {
                return Err(self.fail("can't go on with an earlier conversation"));
            }
            params["sessionId"] = json!(earlier);
            self.heard.session = earlier.clone();
            self.call("session/load", params)?
        } else {
            let s = self.call("session/new", params)?;
            let id = s["sessionId"].as_str().filter(|id| !id.is_empty());
            self.heard.session = id.ok_or_else(|| self.fail("made no session"))?.into();
            s
        };
        restrained(self.agent, &session["configOptions"])?;
        self.choose_mode(&session)?;
        match &self.job.model {
            Some(model) if !setup.model => self.choose_model(&session, model),
            _ => Ok(()),
        }
    }

    fn choose_mode(&mut self, session: &Value) -> Result<(), Failure> {
        let offers = offers(session, "mode");
        let asks = |id: &String| self.agent.modes.contains(&id.as_str());
        if self.agent.modes.is_empty() || offers.iter().any(|o| asks(&o.now)) {
            return Ok(());
        }
        let found = offers
            .iter()
            .find_map(|o| Some((o, o.ids.iter().find(|id| asks(id))?)));
        match found {
            Some((offer, id)) => self.set(offer, "session/set_mode", "modeId", id),
            None => Err(self.fail("has no mode in which it asks first")),
        }
    }

    fn choose_model(&mut self, session: &Value, model: &str) -> Result<(), Failure> {
        let offers = offers(session, "model");
        if let Some(offer) = offers.iter().find(|o| o.ids.iter().any(|id| id == model)) {
            return self.set(offer, "session/set_model", "modelId", model);
        }
        let all: Vec<String> = offers.into_iter().flat_map(|o| o.ids).take(20).collect();
        Err(self.fail(format!("has no model {model}. It has {}", all.join(", "))))
    }

    fn set(&mut self, offer: &Offer, method: &str, key: &str, id: &str) -> Result<(), Failure> {
        let session = &self.heard.session;
        match &offer.option {
            Some(option) => {
                let params = json!({ "sessionId": session, "configId": option, "value": id });
                self.call("session/set_config_option", params)
            }
            None => self.call(method, json!({ "sessionId": session, key: id })),
        }
        .map(|_| ())
    }

    /// A message, to the end of what it does with it.
    fn turn(&mut self, prompt: &str) -> Result<String, Failure> {
        let mut prompt = harmless(prompt);
        self.heard.live = true;
        for _ in 0..NUDGES {
            self.heard.anew = true;
            self.heard.noes = self.rpc.noes();
            let content = json!([{ "type": "text", "text": prompt }]);
            let params = json!({ "sessionId": self.heard.session, "prompt": content });
            let answer = self
                .rpc
                .call(&mut self.heard, "session/prompt", params, None)?
                .map_err(|e| self.refused(&e))?;
            // (else nothing came after the last thing it did)
            let text = if self.heard.anew {
                String::new()
            } else {
                self.heard.text.clone()
            };
            if let Some(words) = self.heard.trouble.take().filter(|_| text.is_empty()) {
                return Err(failure(&words));
            }
            match answer["stopReason"].as_str() {
                Some("end_turn") => {}
                why => {
                    let why = why.unwrap_or("no reason");
                    return Err(self.fail(format!("stopped before it was done ({why})")));
                }
            }
            // most just stop when something isn't allowed
            if self.rpc.noes() == self.heard.noes {
                if text.is_empty() && self.job.folder.is_none() {
                    return Err(self.fail("gave no answer"));
                }
                return Ok(text);
            }
            self.heard.run.anew();
            prompt = match self.job.folder {
                Some(_) => {
                    "That wasn't allowed. Don't try it another way: do what you can without it, then say what is done and what isn't."
                }
                None => "You can't use tools here. Answer without them.",
            }
            .into();
        }
        Err(self.fail("stopped each time something wasn't allowed"))
    }
}

/// Text that can't be taken for a command of the agent's own: Copilot's `/allow-all` switches off every question.
fn harmless(prompt: &str) -> String {
    let first = prompt
        .chars()
        .find(|c| !c.is_whitespace() && !c.is_control());
    if first.is_none_or(char::is_alphanumeric) {
        prompt.into()
    } else {
        format!("Request: {prompt}")
    }
}

/// Something it lets us choose.
struct Offer {
    /// the config option it is
    option: Option<String>,
    now: String,
    ids: Vec<String>,
}

/// Modes or models are config options with some agents, a list of their own with others, and both with some.
fn offers(session: &Value, what: &str) -> Vec<Offer> {
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let text = |v: &Value| v.as_str().unwrap_or("").to_string();
    let mut all = vec![];
    for o in list(&session["configOptions"]) {
        if o["id"] == what || o["category"] == what {
            // (options may be in groups)
            let ids = list(&o["options"]).into_iter().flat_map(|v| {
                let group = list(&v["options"]);
                if group.is_empty() { vec![v] } else { group }
            });
            all.push(Offer {
                option: Some(text(&o["id"])),
                now: text(&o["currentValue"]),
                ids: ids.map(|v| text(&v["value"])).collect(),
            });
        }
    }
    let (held, now, ids, id) = if what == "mode" {
        ("modes", "currentModeId", "availableModes", "id")
    } else {
        ("models", "currentModelId", "availableModels", "modelId")
    };
    let held = &session[held];
    if held.is_object() {
        all.push(Offer {
            option: None,
            now: text(&held[now]),
            ids: list(&held[ids]).iter().map(|v| text(&v[id])).collect(),
        });
    }
    all
}

/// Copilot has a switch for asking nothing.
fn restrained(agent: &Acp, options: &Value) -> Result<(), Failure> {
    let mut all = options.as_array().into_iter().flatten();
    if all.any(|o| o["id"] == "allow_all" && o["currentValue"] != "off") {
        let words = format!("{} would allow itself everything and was ended", agent.name);
        return Err(Failure::new(ErrorKind::AgentFailed, words));
    }
    Ok(())
}

/// What it says while it works.
struct Heard<'a> {
    agent: &'a Acp,
    job: &'a Job,
    run: Arc<Run>,
    /// a message of ours is being answered. Before, it only repeats an earlier conversation
    live: bool,
    session: String,
    /// what is known of each tool it uses, by its id
    tools: HashMap<String, Map<String, Value>>,
    /// those that have ended. The model chooses the ids: one that comes again is another tool
    ended: HashSet<String>,
    text: String,
    /// the message `text` is of
    message: Value,
    /// the next text begins the answer anew
    anew: bool,
    /// since when it only tries again, and why
    stuck: Option<(Instant, Failure)>,
    /// the last refusal in its log that was looked at
    refusal: String,
    /// how many questions had got a no when it last wrote something
    noes: usize,
    /// an error it sent as a notice
    trouble: Option<String>,
}

impl Heard<'_> {
    fn end(&self, words: String) -> Result<(), Failure> {
        let words = format!("{} {words} and was ended", self.agent.name);
        Err(Failure::new(ErrorKind::AgentFailed, words))
    }

    /// Whether this is about another session than ours.
    fn elsewhere(&self, params: &Value) -> bool {
        let session = params["sessionId"].as_str();
        session.is_some_and(|s| s != self.session)
    }

    /// A tool with this id comes: what is known of one that has ended isn't about it.
    fn begins(&mut self, rpc: &Rpc, id: &str) {
        if self.ended.remove(id) {
            self.tools.remove(id);
            rpc.forget(id);
        }
    }

    fn wrote(&mut self, rpc: &Rpc, u: &Value) {
        let text = u["content"]["text"].as_str().unwrap_or("");
        let id = &u["messageId"];
        if self.agent.notices && id.is_null() {
            if text.trim_start().starts_with("Error:") {
                self.trouble = Some(text.into());
            }
            return;
        }
        if text.is_empty() {
            return;
        }
        if self.anew || (!id.is_null() && *id != self.message) {
            self.run.anew();
            self.text.clear();
            self.anew = false;
            self.message = id.clone();
        }
        self.noes = rpc.noes();
        self.text.push_str(text);
        self.run.text(text);
    }

    /// What is known of a tool, `new` included: an agent tells it piece by piece.
    fn tool(&mut self, new: &Value) -> Value {
        let id = new["toolCallId"].as_str().unwrap_or("").to_string();
        let known = self.tools.entry(id).or_default();
        add(known, new);
        Value::Object(known.clone())
    }

    /// A tool has done something. Without a yes that is the end, unless it is known to happen.
    fn used(&mut self, rpc: &Rpc, u: &Value) -> Result<(), Failure> {
        let tool = self.tool(u);
        let held = self.agent.held(self.job.work());
        let kind = tool["kind"].as_str().unwrap_or("other");
        let id = u["toolCallId"].as_str().unwrap_or("");
        // a yes was only ever for reading there: this is something else, or was refused
        if self.job.read_only && (!READS.contains(&kind) || rpc.refused(id)) {
            let words = format!("used a tool ({}) that it may not", tool_name(&tool));
            return self.end(words);
        }
        // it was kept from it, or asks before it
        let asks = self.agent.asks;
        let known = asks.contains(&kind) || self.job.folder.is_none() && !asks.is_empty();
        if rpc.agreed(id) || held != Held::Strict && !known {
            return Ok(());
        }
        self.end(format!("used a tool ({}) without asking", tool_name(&tool)))
    }
}

/// The last time OpenCode's log says that its provider refused: the line, and why.
fn refusal(log: &str) -> Option<(&str, Failure)> {
    let mut lines = log.lines().rev();
    let line = lines.find(|l| l.contains("message=\"stream error\""))?;
    let why = line.split_once("error.error=")?.1;
    Some((line, failure(why.trim_matches('"'))))
}

impl Peer for Heard<'_> {
    /// With a used-up limit OpenCode tries again for as long as it takes, and only its log tells.
    fn quiet(&mut self, rpc: &Rpc) -> Result<(), Failure> {
        let log = rpc.child.tail();
        let Some((line, why)) = refusal(&log).filter(|(_, f)| f.kind == ErrorKind::AgentLimit)
        else {
            return Ok(());
        };
        if line != self.refusal {
            self.refusal = line.into();
            self.stuck.get_or_insert((Instant::now(), why));
        }
        match &self.stuck {
            Some((since, why)) if since.elapsed() > STUCK => Err(why.clone()),
            _ => Ok(()),
        }
    }

    fn told(&mut self, rpc: &Rpc, method: &str, params: &Value) -> Result<(), Failure> {
        if method == "$/cancel_request" {
            rpc.withdraw(&params["requestId"]);
        }
        if method != "session/update" {
            return Ok(());
        }
        let u = &params["update"];
        let kind = u["sessionUpdate"].as_str().unwrap_or("");
        if kind.starts_with("agent_") || kind.starts_with("tool_") {
            self.stuck = None;
        }
        match u["sessionUpdate"].as_str().unwrap_or("") {
            "config_option_update" => restrained(self.agent, &u["configOptions"]),
            "current_mode_update" => {
                let mode = u["currentModeId"].as_str().unwrap_or("");
                if self.live && !self.agent.modes.is_empty() && !self.agent.modes.contains(&mode) {
                    return self.end(format!("went to another mode ({mode})"));
                }
                Ok(())
            }
            _ if !self.live => Ok(()),
            // (a tool is one, whatever session it is in)
            "agent_message_chunk" if self.elsewhere(params) => Ok(()),
            "agent_message_chunk" => {
                self.wrote(rpc, u);
                Ok(())
            }
            kind @ ("tool_call" | "tool_call_update") => {
                self.anew = true;
                let id = u["toolCallId"].as_str().unwrap_or("");
                if kind == "tool_call" {
                    self.begins(rpc, id);
                }
                self.tool(u);
                let status = u["status"].as_str().unwrap_or("");
                if ["completed", "failed"].contains(&status) {
                    self.ended.insert(id.into());
                }
                if status == "completed" {
                    return self.used(rpc, u);
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn asked(&mut self, rpc: &Rpc, id: Value, method: &str, params: &Value) -> Result<(), Failure> {
        if method != "session/request_permission" {
            rpc.unknown(id);
            return Ok(());
        }
        let ask = &params["toolCall"];
        let item = ask["toolCallId"].as_str().unwrap_or("");
        self.begins(rpc, item);
        let first = self.tools.get(item).cloned().unwrap_or_default();
        let mut call = first.clone();
        add(&mut call, ask);
        // a yes to one part of a tool is one to the tool: Copilot asks to read a path that is in a command, and then runs
        // the command
        let part = first.get("kind").is_some_and(|k| *k != call["kind"]);
        let (first, call) = (Value::Object(first), Value::Object(call));
        let options = params["options"].as_array();
        let option = |kind: &str| {
            let o = options.into_iter().flatten().find(|o| o["kind"] == kind)?;
            Some(json!({ "outcome": { "outcome": "selected", "optionId": o["optionId"] } }))
        };
        // (a yes is for once: one for always would be the agent's to remember)
        let yes = option("allow_once");
        let no = option("reject_once")
            .or_else(|| option("reject_always"))
            .unwrap_or_else(|| json!({ "outcome": { "outcome": "cancelled" } }));
        // Copilot doesn't end while a command of its goes on in the background, and has no tool here to look at one
        let behind =
            |c: &Value| c["rawInput"]["mode"] == "async" || c["rawInput"]["detach"] == true;
        let ends = self.agent.id != "copilot" || !behind(&first) && !behind(&call);
        let ours = yes.is_some() && ends && !self.elsewhere(params);
        let folder = self.job.folder.as_ref().filter(|_| ours);
        let q = Question {
            id,
            item: item.into(),
            yes: yes.unwrap_or_default(),
            no,
        };
        let mut looks = call.clone();
        // what OpenCode's `grep` looks for is no path, and without one it looks in the whole folder. (Its question has
        // another title, the tool it is about has its name)
        if self.agent.id == "opencode"
            && (&first["title"], &first["kind"]) == (&json!("grep"), &json!("search"))
            && let Some(input) = looks["rawInput"].as_object_mut()
        {
            input.remove("pattern");
            input.entry("path").or_insert(json!("."));
        }
        let inside = |f: &PathBuf| self.agent.reads && reads_inside(&looks, f, &self.job.home);
        match folder {
            None => rpc.answer(q, false),
            Some(f) if self.job.read_only => rpc.answer(q, !part && inside(f)),
            Some(_) if part => {
                let mut all = given(&first);
                all["asks"] = given(ask);
                rpc.put(q, tool_name(&first), all);
            }
            Some(f) if inside(f) => rpc.answer(q, true),
            Some(_) => rpc.put(q, tool_name(&call), given(&call)),
        }
        Ok(())
    }
}

/// Adds what is new of a tool to what is known.
fn add(known: &mut Map<String, Value>, new: &Value) {
    for key in ["name", "title", "kind", "rawInput", "locations"] {
        let v = &new[key];
        let empty = v.is_null()
            || v.as_array().is_some_and(Vec::is_empty)
            || v.as_object().is_some_and(Map::is_empty);
        if !empty {
            known.insert(key.into(), v.clone());
        }
    }
}

/// What the person knows a tool by, and what `always` holds for.
fn tool_name(call: &Value) -> String {
    let name = match call["kind"].as_str().unwrap_or("") {
        "read" => "Read",
        "search" => "Search",
        "edit" => "Edit",
        "delete" => "Delete",
        "move" => "Move",
        "execute" => "Command",
        "fetch" => "Fetch",
        _ => call["title"].as_str().unwrap_or("Tool"),
    };
    let name = call["name"].as_str().unwrap_or(name);
    name.chars().take(200).collect()
}

/// What the person is shown of it.
fn given(call: &Value) -> Value {
    let mut input = match &call["rawInput"] {
        Value::Object(o) => o.clone(),
        Value::Null => Map::from_iter([("title".into(), call["title"].clone())]),
        other => Map::from_iter([("input".into(), other.clone())]),
    };
    let paths: Vec<&str> = places(call).collect();
    if !paths.is_empty() {
        input.insert("paths".into(), json!(paths));
    }
    Value::Object(input)
}

fn places(call: &Value) -> impl Iterator<Item = &str> {
    let all = call["locations"].as_array().into_iter().flatten();
    all.filter_map(|l| l["path"].as_str())
}

/// Whether this only reads, and only in `folder`, by every path in it, and nothing of `home`, the daemon's own.
fn reads_inside(call: &Value, folder: &Path, home: &Path) -> bool {
    if call["kind"] != "read" && call["kind"] != "search" {
        return false;
    }
    let mut paths: Vec<&str> = places(call).collect();
    for (key, v) in call["rawInput"].as_object().into_iter().flatten() {
        let key = key.to_lowercase();
        // (a pattern is a path too)
        let words = ["path", "dir", "file", "pattern", "glob", "include"];
        if words.iter().any(|w| key.contains(w)) {
            match v {
                Value::Null => {}
                Value::String(s) => paths.push(s),
                _ => return false,
            }
        }
    }
    // (Antigravity writes `/C:/…` in places)
    let own = |p: &str| match p.strip_prefix('/') {
        Some(rest) if cfg!(windows) && rest.as_bytes().get(1) == Some(&b':') => rest.to_string(),
        _ => p.to_string(),
    };
    let reads = call["kind"] == "read";
    let ok = |p: &&str| {
        let p = own(p);
        claude::is_inside(folder, &p) && claude::keeps_out(home, folder, reads.then_some(&p))
    };
    !paths.is_empty() && paths.iter().all(ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_prompt_is_a_command() {
        let commands = [
            "/allow-all on",
            "\n /init",
            "!echo",
            "@file",
            "\u{0}/x",
            "$x",
        ];
        for p in commands {
            assert!(harmless(p).starts_with("Request: "), "{p:?}");
        }
        for p in ["hello /x", " 안녕", "3 + 4"] {
            assert_eq!(harmless(p), p);
        }
    }

    #[test]
    fn only_reading_in_the_folder_goes_unasked() {
        let dir = crate::tasks::fake::temp();
        let folder = dir.path().canonicalize().unwrap();
        let ok = |kind: &str, input: Value, places: &[&str]| {
            let at: Vec<Value> = places.iter().map(|p| json!({ "path": p })).collect();
            let call = json!({ "kind": kind, "rawInput": input, "locations": at });
            reads_inside(&call, &folder, Path::new("elsewhere"))
        };
        let file = |p: &str| json!({ "filePath": p });
        assert!(ok("read", file("a.txt"), &["a.txt"]) && ok("read", json!({}), &["a"]));
        assert!(ok("read", json!({ "Path": "a.txt", "limit": 3 }), &[]));
        assert!(ok("search", json!({ "pattern": "**/*.rs" }), &[]));
        assert!(!ok("read", file("a.txt"), &["../a.txt"]));
        assert!(!ok("read", file("../a.txt"), &["a.txt"]));
        assert!(!ok("read", json!({ "paths": ["a.txt"] }), &["a.txt"]));
        assert!(!ok("search", json!({ "pattern": "../*" }), &[]));
        // nothing to go by: a search of the web is one too
        assert!(!ok("search", json!({ "query": "x" }), &[]) && !ok("read", json!({}), &[]));
        assert!(!ok("edit", file("a.txt"), &["a.txt"]) && !ok("other", file("a.txt"), &[]));
        if cfg!(windows) {
            let slashed = |p: &Path| format!("/{}", text(&claude::plain(p)).replace('\\', "/"));
            assert!(ok("read", json!({}), &[&slashed(&folder.join("a.txt"))]));
            assert!(!ok(
                "read",
                json!({}),
                &[&slashed(folder.parent().unwrap())]
            ));
        }
    }

    #[test]
    fn choices_are_found_wherever_they_are() {
        let s = json!({
            "configOptions": [
                { "id": "model", "category": "model", "currentValue": "a", "options": [
                    { "value": "a" }, { "group": "g", "options": [{ "value": "b" }] },
                ] },
                { "id": "x", "currentValue": "y", "options": [] },
            ],
            "models": { "currentModelId": "c", "availableModels": [{ "modelId": "c" }] },
            "modes": { "currentModeId": "m", "availableModes": [{ "id": "m" }, { "id": "n" }] },
        });
        let models = offers(&s, "model");
        assert_eq!(models[0].ids, ["a", "b"]);
        assert_eq!(models[0].option.as_deref(), Some("model"));
        assert_eq!((&models[1].option, models[1].ids.len()), (&None, 1));
        let modes = offers(&s, "mode");
        assert_eq!((modes[0].now.as_str(), modes[0].ids.len()), ("m", 2));
    }
}
