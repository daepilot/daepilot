//! For the tests: an agent program that speaks each agent's protocol and does what the prompt says, and stand-ins for the
//! rest of the daemon. The program is this test binary, started again on its `agent` test.

use super::acp::{self, Acp, Login};
use super::agent::{Agent, Answer, Held, Job, Run, Work};
use crate::module::{Answering, Approver, Consent, Ctx, Outbox, Question};
use daepilot_protocol::{ApprovalAsk, Choice, ErrorKind, Failure, Grant};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

const MARK: &str = "daepilot-fake-agent";

pub struct Temp(PathBuf);

impl Temp {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn temp() -> Temp {
    let dir = std::env::temp_dir().join(format!("daepilot-{}", super::store::new_id()));
    std::fs::create_dir_all(&dir).unwrap();
    Temp(dir)
}

/// A real agent's runner with the fake program behind it, and what that one is like: `@out` isn't logged in, `@old` has
/// an old version.
pub struct Fake<A>(pub A, pub &'static [&'static str]);

/// An agent that speaks ACP, without a look at the user's own login.
pub fn acp(id: &str) -> Acp {
    let mut all = acp::agents().into_iter();
    let one = all.find(|a| a.id == id).unwrap();
    let how = one.login.how;
    Acp {
        login: Login {
            files: &[],
            env: &[],
            how,
        },
        ..one
    }
}

pub fn program() -> Vec<String> {
    let exe = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let mut c = vec![exe];
    c.extend(
        [
            "tasks::fake::agent",
            "--exact",
            "--nocapture",
            "--test-threads=1",
            "--",
            MARK,
        ]
        .map(String::from),
    );
    c
}

impl<A: Agent> Agent for Fake<A> {
    fn id(&self) -> &'static str {
        self.0.id()
    }
    fn name(&self) -> &'static str {
        self.0.name()
    }
    fn command(&self) -> Option<Vec<String>> {
        let mut c = program();
        c.extend(self.1.iter().map(|s| s.to_string()));
        Some(c)
    }
    fn held(&self, work: Work) -> Held {
        self.0.held(work)
    }
    fn forks(&self) -> bool {
        self.0.forks()
    }
    fn oldest(&self) -> &'static str {
        self.0.oldest()
    }
    fn logged_in(&self, command: &[String]) -> Option<bool> {
        self.0.logged_in(command)
    }
    fn run(&self, command: &[String], job: &Job, run: &Arc<Run>) -> Result<Answer, Failure> {
        self.0.run(command, job, run)
    }
}

/// An agent that isn't installed.
pub struct Missing<A>(pub A);

impl<A: Agent> Agent for Missing<A> {
    fn id(&self) -> &'static str {
        self.0.id()
    }
    fn name(&self) -> &'static str {
        self.0.name()
    }
    fn command(&self) -> Option<Vec<String>> {
        None
    }
    fn held(&self, work: Work) -> Held {
        self.0.held(work)
    }
    fn forks(&self) -> bool {
        self.0.forks()
    }
    fn logged_in(&self, _: &[String]) -> Option<bool> {
        None
    }
    fn run(&self, _: &[String], _: &Job, _: &Arc<Run>) -> Result<Answer, Failure> {
        unreachable!()
    }
}

/// What the app was sent.
#[derive(Default)]
pub struct Events {
    all: Mutex<Vec<(String, String, Value)>>,
    came: Condvar,
    /// who asked is gone
    pub gone: AtomicBool,
    /// what every app may do, where that isn't all; None: it was removed
    pub may: Mutex<Option<Option<Vec<Grant>>>>,
}

impl Events {
    pub fn of(&self, app: &str, event: &str) -> Vec<Value> {
        let all = self.all.lock().unwrap();
        all.iter()
            .filter(|(a, e, _)| a == app && e == event)
            .map(|(.., v)| v.clone())
            .collect()
    }

    /// Waits for an event that `fits`.
    pub fn wait(&self, event: &str, fits: impl Fn(&Value) -> bool) -> Value {
        let until = Instant::now() + Duration::from_secs(20);
        let mut all = self.all.lock().unwrap();
        loop {
            if let Some((.., v)) = all.iter().find(|(_, e, v)| e == event && fits(v)) {
                return v.clone();
            }
            let left = until.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "no such {event}: {all:?}");
            all = self.came.wait_timeout(all, left).unwrap().0;
        }
    }
}

impl Outbox for Events {
    fn to_conn(&self, _: u64, _: &str, _: Value) -> bool {
        false
    }
    fn to_app(&self, app: &str, needs: Option<Grant>, event: &str, params: Value) -> usize {
        assert_eq!(needs, Some(Grant::Run));
        self.all
            .lock()
            .unwrap()
            .push((app.into(), event.into(), params));
        self.came.notify_all();
        1
    }
    fn request(&self, _: u64, _: &str, _: Value, _: Duration) -> Result<Value, Failure> {
        Err(Failure::new(ErrorKind::Unsupported, ""))
    }
    fn close(&self, _: u64) {}
    fn is_open(&self, _: u64) -> bool {
        !self.gone.load(Ordering::SeqCst)
    }
    fn connections(&self, _: &str) -> usize {
        1
    }
    fn app(&self, app: &str) -> Option<(String, Vec<Grant>)> {
        let may = self.may.lock().unwrap().clone();
        let may = may.unwrap_or_else(|| Some(vec![Grant::Run, Grant::Folder]));
        (!app.is_empty() && !app.starts_with("ext:")).then_some((app.into(), may?))
    }
}

/// The person: answers with `choice`; None = never answers. Keeps what was asked, and what went on with what.
#[derive(Default)]
pub struct Person {
    pub choice: Mutex<Option<Choice>>,
    /// answers to single prompts, by their input
    pub said: Mutex<Vec<(Value, Choice)>>,
    pub asked: Mutex<Vec<(String, ApprovalAsk)>>,
    pub given_up: Mutex<usize>,
    pub went_on: Mutex<Vec<(String, String, String)>>,
    me: Weak<Person>,
}

impl Person {
    pub fn who(choice: Option<Choice>) -> Arc<Person> {
        Arc::new_cyclic(|me| Person {
            choice: Mutex::new(choice),
            me: me.clone(),
            ..Default::default()
        })
    }

    fn answer(&self, input: &Value) -> Option<Choice> {
        let said = self.said.lock().unwrap();
        let one = said.iter().find(|(i, _)| i == input).map(|(_, c)| *c);
        one.or(*self.choice.lock().unwrap())
    }
}

impl Approver for Person {
    fn ask(&self, _app: &str, task: &str, ask: ApprovalAsk) -> Answering {
        let input = ask.input.clone();
        self.asked.lock().unwrap().push((task.into(), ask));
        let me = self.me.upgrade().unwrap();
        Box::new(move |still| {
            while still() {
                if let Some(c) = me.answer(&input) {
                    return c;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            *me.given_up.lock().unwrap() += 1;
            Choice::Withdrawn
        })
    }
    fn continues(&self, app: &str, task: &str, before: &str) {
        self.went_on
            .lock()
            .unwrap()
            .push((app.into(), task.into(), before.into()));
    }
}

/// The system dialog: answers with `yes`; None = it stays open. Keeps what it said: the app, the text, the detail.
#[derive(Default)]
pub struct Dialog {
    pub yes: Mutex<Option<bool>>,
    pub korean: AtomicBool,
    /// there is no screen to ask on
    pub nobody: AtomicBool,
    pub asked: Mutex<Vec<[String; 3]>>,
}

impl Consent for Dialog {
    fn ask(&self, q: &Question, still: &dyn Fn() -> bool) -> bool {
        let said = [q.app.clone(), q.text.clone(), q.detail.clone()];
        self.asked.lock().unwrap().push(said);
        while still() {
            if let Some(yes) = *self.yes.lock().unwrap() {
                return yes;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }
    fn korean(&self) -> bool {
        self.korean.load(Ordering::SeqCst)
    }
    fn cannot(&self) -> Option<&'static str> {
        let nobody = self.nobody.load(Ordering::SeqCst);
        nobody.then_some("there is no screen")
    }
}

pub fn ctx(home: &Path, out: &Arc<Events>, consent: &Arc<Dialog>) -> Ctx {
    Ctx {
        home: home.into(),
        out: out.clone(),
        consent: consent.clone(),
    }
}

// ---------- the program ----------

fn put(v: Value) {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{v}").and_then(|()| out.flush()).unwrap();
}

fn take() -> Value {
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).unwrap() == 0 {
        std::process::exit(0);
    }
    serde_json::from_str(&line).unwrap()
}

/// What the prompt's first line tells it to do, the same for every agent.
enum Act {
    Say(String),
    Fail(String),
    Tool(String, Value),
    /// uses a tool without asking
    Rogue,
    /// messages of its protocol, as they are
    Raw(Vec<Value>),
}

fn act(script: &str, turn: usize, args: &[String]) -> Act {
    let (word, rest) = script.split_once(' ').unwrap_or((script, ""));
    match word {
        "say" => Act::Say(rest.into()),
        // one answer per try
        "tries" => Act::Say(rest.split('|').nth(turn).unwrap_or("").into()),
        "fail" => Act::Fail(rest.into()),
        "tool" => {
            let (name, input) = rest.split_once(' ').unwrap();
            Act::Tool(name.into(), serde_json::from_str(input).unwrap())
        }
        "rogue" => Act::Rogue,
        "raw" => Act::Raw(serde_json::from_str(rest).unwrap()),
        "args" => Act::Say(json!(args).to_string()),
        "where" => Act::Say(std::env::current_dir().unwrap().to_string_lossy().into()),
        "env" => {
            let names: Vec<String> = std::env::vars().map(|(k, _)| k.to_uppercase()).collect();
            Act::Say(names.join(" "))
        }
        "crash" => {
            eprint!("{rest}");
            std::process::exit(3)
        }
        // ends only by being killed, and so does what it started
        "hang" => {
            let mut c = std::process::Command::new(std::env::current_exe().unwrap());
            c.args(&program()[1..])
                .arg("sleeper")
                .env("DAEPILOT_FAKE_PID", rest);
            #[allow(clippy::zombie_processes)]
            c.spawn().unwrap();
            sleep()
        }
        _ => Act::Say(format!("? {script}")),
    }
}

fn sleep() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[test]
fn agent() {
    let mut args = std::env::args()
        .skip_while(|a| a != MARK)
        .skip(1)
        .collect::<Vec<_>>();
    if !std::env::args().any(|a| a == MARK) {
        return;
    }
    // (the test harness has begun a line of its own)
    println!();
    let mut like = vec![];
    while args.first().is_some_and(|a| a.starts_with('@')) {
        like.push(args.remove(0));
    }
    let like = |what: &str| like.iter().any(|l| l == what);
    let version = if like("@old") { "0.0.1" } else { "9.8.7" };
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["--version"] => print!("{version} (Fake)"),
        ["auth", "status", "--json"] => println!("{}", json!({ "loggedIn": true, "email": "x" })),
        ["login", "status"] => {}
        ["sleeper"] => {
            std::fs::write(
                std::env::var("DAEPILOT_FAKE_PID").unwrap(),
                std::process::id().to_string(),
            )
            .unwrap();
            sleep()
        }
        ["app-server", ..] => codex(&args, version, like("@out")),
        [] | ["exec" | "acp" | "--acp" | "agent", ..] => speak_acp(&args, version, like("@out")),
        ["--mode", "rpc", ..] => pi(&args),
        ["-p", ..] => claude(&mut args),
        _ => {
            eprintln!("fake agent: {args:?}");
            std::process::exit(9)
        }
    }
    let _ = std::io::stdout().flush();
    std::process::exit(0)
}

fn after(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .map(|i| args[i + 1].clone())
}

fn claude(args: &mut Vec<String>) {
    let init = take();
    assert_eq!(init["request"]["subtype"], "initialize");
    args.push(init["request"].to_string());
    let schema = init["request"].get("jsonSchema").is_some();
    let given = after(args, "--tools").unwrap();
    let mut tools: Vec<&str> = given.split(',').filter(|t| !t.is_empty()).collect();
    if schema {
        tools.push("StructuredOutput");
    }
    let (mut turn, mut script) = (0, String::new());
    loop {
        let m = take();
        let prompt = m["message"]["content"].as_str().unwrap();
        if turn == 0 {
            script = prompt.lines().next().unwrap().into();
            if script == "loose" {
                tools.push("Bash");
                script = "say hi".into();
            }
        }
        put(json!({ "type": "control_response" }));
        put(
            json!({ "type": "system", "subtype": "init", "tools": tools, "mcp_servers": [], "permissionMode": "default" }),
        );
        let done = |text: &str| {
            let mut r = json!({ "type": "result", "subtype": "success", "is_error": false, "result": text });
            if let (true, Ok(v)) = (schema, serde_json::from_str::<Value>(text)) {
                r["structured_output"] = v;
            }
            put(r);
        };
        let say = |text: &str| {
            put(json!({ "type": "stream_event", "event": { "type": "message_start" } }));
            for piece in text.split_inclusive(' ') {
                let delta = json!({ "type": "text_delta", "text": piece });
                put(
                    json!({ "type": "stream_event", "event": { "type": "content_block_delta", "delta": delta } }),
                );
            }
        };
        let tool = |name: &str, input: &Value| {
            let content = json!([{ "type": "tool_use", "id": "u1", "name": name, "input": input }]);
            put(json!({ "type": "assistant", "message": { "content": content } }));
        };
        let used = |error: bool| {
            let content =
                json!([{ "type": "tool_result", "tool_use_id": "u1", "is_error": error }]);
            put(json!({ "type": "user", "message": { "content": content } }));
        };
        if let Some(inputs) = script.strip_prefix("several ") {
            let answers = several(serde_json::from_str(inputs).unwrap());
            say(&answers);
            done(&answers);
            continue;
        }
        match act(&script, turn, args) {
            Act::Say(text) => {
                say(&text);
                if text.starts_with("half") {
                    sleep();
                }
                done(&text);
            }
            Act::Fail(words) => {
                if let Some(cat) = words.strip_prefix("retry ") {
                    for n in 1..=9 {
                        put(
                            json!({ "type": "system", "subtype": "api_retry", "attempt": n, "error": cat }),
                        );
                    }
                    sleep();
                }
                // its own category, before the words
                let (cat, words) = words.split_once(' ').unwrap();
                put(json!({ "type": "assistant", "error": cat, "message": { "content": [] } }));
                put(
                    json!({ "type": "result", "subtype": "success", "is_error": true, "result": words }),
                );
            }
            Act::Tool(name, input) => {
                say("Let me see. ");
                tool(&name, &input);
                let request = json!({ "subtype": "can_use_tool", "tool_name": name, "input": input, "tool_use_id": "u1" });
                put(json!({ "type": "control_request", "request_id": "q1", "request": request }));
                if let Some(file) = input["withdraw"].as_str() {
                    // it takes the question back once the test has seen it, and goes on
                    while !Path::new(file).exists() {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    put(json!({ "type": "control_cancel_request", "request_id": "q1" }));
                    sleep();
                } else {
                    let r = &take()["response"];
                    assert_eq!(r["request_id"], "q1");
                    let yes = r["response"]["behavior"] == "allow";
                    used(!yes);
                    let text = if yes { "allowed" } else { "denied" };
                    say(text);
                    done(text);
                }
            }
            Act::Rogue => {
                tool("Bash", &json!({ "command": "x" }));
                used(false);
                sleep();
            }
            Act::Raw(all) => {
                all.into_iter().for_each(put);
                say("went on");
                done("went on");
            }
        }
        turn += 1;
    }
}

/// Claude Code asks for several tools at once, and uses each one as soon as that has its answer. An input with `hasty`
/// is used with the first yes, whatever that is for.
fn several(inputs: Vec<Value>) -> String {
    let id = |i: usize| format!("u{i}");
    let content: Vec<Value> = (inputs.iter().enumerate())
        .map(
            |(i, input)| json!({ "type": "tool_use", "id": id(i), "name": "Bash", "input": input }),
        )
        .collect();
    put(json!({ "type": "assistant", "message": { "content": content } }));
    for (i, input) in inputs.iter().enumerate() {
        let request = json!({ "subtype": "can_use_tool", "tool_name": "Bash", "input": input, "tool_use_id": id(i) });
        put(
            json!({ "type": "control_request", "request_id": format!("q{i}"), "request": request }),
        );
    }
    let hasty = inputs.iter().position(|i| i["hasty"] == true);
    let mut answers = vec![];
    for _ in &inputs {
        let r = &take()["response"];
        let yes = r["response"]["behavior"] == "allow";
        let i = r["request_id"].as_str().unwrap()[1..].parse().unwrap();
        let used = hasty.filter(|_| yes).unwrap_or(i);
        let result = json!([{ "type": "tool_result", "tool_use_id": id(used), "is_error": !yes }]);
        put(json!({ "type": "user", "message": { "content": result } }));
        answers.push(format!("{i} {yes}"));
    }
    answers.join(", ")
}

fn pi(args: &[String]) {
    let session = after(args, "--session").unwrap();
    // what a system prompt file holds, as pi reads it
    let system = std::fs::read_to_string(after(args, "--system-prompt").unwrap()).unwrap();
    let mut args = args.to_vec();
    args.push(system);
    let before = std::fs::read_to_string(&session).unwrap_or_default();
    let (mut turn, mut script) = (0, String::new());
    loop {
        let m = take();
        let prompt = m["message"].as_str().unwrap();
        if turn == 0 {
            script = prompt.lines().next().unwrap().into();
            if script == "history" {
                script = format!("say {}", before.replace('\n', " "));
            }
        }
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&session)
            .unwrap();
        writeln!(log, "{script}").unwrap();
        if let Some(words) = script.strip_prefix("refuse ") {
            put(json!({ "id": m["id"], "type": "response", "success": false, "error": words }));
            turn += 1;
            continue;
        }
        put(json!({ "id": m["id"], "type": "response", "success": true }));
        let end =
            |m: Value| put(json!({ "type": "agent_end", "messages": [{ "role": "user" }, m] }));
        let say = |text: &str| {
            put(json!({ "type": "message_start", "message": { "role": "assistant" } }));
            for piece in text.split_inclusive(' ') {
                let e = json!({ "type": "text_delta", "delta": piece });
                put(json!({ "type": "message_update", "assistantMessageEvent": e }));
            }
            end(
                json!({ "role": "assistant", "stopReason": "stop", "content": [{ "type": "text", "text": text }] }),
            );
        };
        match act(&script, turn, &args) {
            Act::Say(text) => say(&text),
            Act::Fail(words) => {
                end(
                    json!({ "role": "assistant", "stopReason": "error", "errorMessage": words, "content": [] }),
                );
                if words == "once" {
                    put(json!({ "type": "auto_retry_start" }));
                    say("second time");
                }
            }
            Act::Rogue | Act::Tool(..) => {
                put(json!({ "type": "tool_execution_end", "toolName": "bash", "isError": false }));
                sleep();
            }
            Act::Raw(all) => {
                all.into_iter().for_each(put);
                say("went on");
            }
        }
        turn += 1;
    }
}

/// Codex: its app server.
fn codex(args: &[String], version: &str, out: bool) {
    // everything it was told, for `args`
    let mut told = args.to_vec();
    let (mut turn, mut script, mut before) = (0, String::new(), String::new());
    loop {
        let m = take();
        let (id, p) = (&m["id"], &m["params"]);
        let answer = |result: Value| put(json!({ "id": id, "result": result }));
        told.push(m.to_string());
        match m["method"].as_str().unwrap_or("") {
            "initialize" => {
                answer(json!({ "userAgent": format!("daepilot/{version}-x (Os 1.2.3)") }))
            }
            "account/read" => {
                let account = if out {
                    Value::Null
                } else {
                    json!({ "type": "x" })
                };
                answer(json!({ "account": account, "requiresOpenaiAuth": true }));
            }
            "config/read" => {
                answer(json!({ "config": { "mcp_servers": { "one": {}, "t.wo": {} } } }))
            }
            "skills/list" => {
                let skills = json!([{ "name": "one" }, { "name": "a:b" }]);
                answer(json!({ "data": [{ "cwd": "x", "skills": skills }] }));
            }
            "thread/start" => answer(json!({ "thread": { "id": "th1" } })),
            "thread/inject_items" => {
                before = p["items"].to_string();
                answer(json!({}));
            }
            "turn/start" => {
                let prompt = p["input"][0]["text"].as_str().unwrap();
                if turn == 0 {
                    script = prompt.lines().next().unwrap().into();
                    if script == "history" {
                        script = format!("say {before}");
                    }
                }
                answer(json!({ "turn": { "id": format!("n{turn}") } }));
                // what the model gets: Codex's own words, then the prompt
                for (role, text) in [("developer", "x"), ("user", "<context>"), ("user", prompt)] {
                    raw(role, text);
                }
                codex_turn(&act(&script, turn, &told), &format!("n{turn}"));
                turn += 1;
            }
            _ => {}
        }
    }
}

/// A piece of the conversation as the model gets it.
fn raw(role: &str, text: &str) {
    let item = json!({ "type": "message", "role": role, "content": [{ "text": text }] });
    put(json!({ "method": "rawResponseItem/completed", "params": { "item": item } }));
}

fn codex_turn(act: &Act, turn: &str) {
    let tell = |method: &str, params: Value| put(json!({ "method": method, "params": params }));
    let done = |item: Value| tell("item/completed", json!({ "item": item }));
    let say = |id: &str, text: &str| {
        for piece in text.split_inclusive(' ') {
            tell(
                "item/agentMessage/delta",
                json!({ "itemId": id, "delta": piece }),
            );
        }
        if text.starts_with("half") {
            sleep();
        }
        done(json!({ "type": "agentMessage", "id": id, "text": text }));
        raw("assistant", text);
    };
    let over = |status: &str, error: Value| {
        let turn = json!({ "id": turn, "status": status, "error": error });
        tell("turn/completed", json!({ "turn": turn }));
    };
    match act {
        Act::Say(text) => {
            say("m1", text);
            // a sub-agent has a thread of its own
            let item = json!({ "type": "agentMessage", "id": "m9", "text": "someone else's" });
            tell("item/completed", json!({ "threadId": "th9", "item": item }));
            over("completed", Value::Null);
        }
        Act::Fail(words) => {
            // its own category, before the words
            let (kind, words) = words.split_once(' ').unwrap();
            let error = json!({ "message": words, "codexErrorInfo": kind });
            tell("error", json!({ "error": error, "willRetry": false }));
            over("failed", error);
        }
        Act::Tool(name, input) => {
            say("m1", "Let me see. ");
            let (kind, method) = match name.as_str() {
                "Edit" => ("fileChange", "item/fileChange/requestApproval"),
                "Command" => ("commandExecution", "item/commandExecution/requestApproval"),
                other => (other, other),
            };
            let item = json!({ "type": kind, "id": "i1", "changes": input["changes"] });
            tell("item/started", json!({ "item": item }));
            if input["then"].is_array() {
                let new = json!({ "itemId": "i1", "changes": input["then"] });
                tell("item/fileChange/patchUpdated", new);
            }
            let mut ask = input.clone();
            ask["itemId"] = json!("i1");
            put(json!({ "id": 77, "method": method, "params": ask }));
            let r = take();
            assert_eq!(r["id"], 77);
            let yes = r["result"]["decision"] == "accept";
            let status = if yes { "completed" } else { "declined" };
            done(json!({ "type": kind, "id": "i1", "status": status }));
            say("m2", if yes { "allowed" } else { "denied" });
            over("completed", Value::Null);
        }
        Act::Rogue => {
            done(json!({ "type": "commandExecution", "id": "i9", "status": "completed" }));
            say("m2", "went on");
            over("completed", Value::Null);
        }
        Act::Raw(all) => {
            all.iter().cloned().for_each(put);
            say("m2", "went on");
            over("completed", Value::Null);
        }
    }
}

/// Any agent that speaks ACP. Each does some of it its own way, as the real ones do.
fn speak_acp(args: &[String], version: &str, out: bool) {
    let var = |n: &str| std::env::var(n).ok().filter(|v| !v.is_empty());
    let home = var("COPILOT_HOME")
        .or_else(|| var("OPENCODE_TEST_HOME"))
        .or_else(|| after(args, "--gemini-dir"))
        .map(PathBuf::from);
    let log = home.as_ref().map(|h| h.join("talk.txt"));
    let mut told = args.to_vec();
    told.extend(var("OPENCODE_CONFIG_CONTENT"));
    let read = |f: &str| std::fs::read_to_string(home.as_ref()?.join(f)).ok();
    told.extend(read("config/hooks.json"));
    let system = read("system.md").or_else(|| read("copilot-instructions.md"));
    told.extend(system.map(|s| json!({ "file": s }).to_string()));
    let copilot = args.first().is_some_and(|a| a == "--acp");
    let update = |u: Value| {
        put(
            json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": "s1", "update": u } }),
        );
    };
    let say = |text: &str| {
        for piece in text.split_inclusive(' ') {
            let mut u = json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": piece } });
            if copilot {
                u["messageId"] = json!("m1");
            }
            update(u);
        }
    };
    let notice = |text: &str| {
        if copilot {
            let content = json!({ "type": "text", "text": text });
            update(json!({ "sessionUpdate": "agent_message_chunk", "content": content }));
        }
    };
    let (mut turn, mut script, mut mode) = (0, String::new(), "yolo".to_string());
    loop {
        let m = take();
        let (id, p) = (&m["id"], &m["params"]);
        let answer = |result: Value| put(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
        let refuse = |code: i64, words: &str| {
            let error = json!({ "code": code, "message": words });
            put(json!({ "jsonrpc": "2.0", "id": id, "error": error }));
        };
        told.push(m.to_string());
        let method = m["method"].as_str().unwrap_or("");
        match method {
            "initialize" => answer(json!({
                "protocolVersion": 1, "agentInfo": { "name": "fake", "version": version },
                "agentCapabilities": { "loadSession": true },
            })),
            "session/new" | "session/load" if out => {
                refuse(-32000, "Authentication required. Code: ABCD-EFGH")
            }
            "session/new" | "session/load" => {
                if method == "session/load" {
                    assert_eq!(p["sessionId"], "s1");
                    say("an old answer ");
                    update(
                        json!({ "sessionUpdate": "tool_call", "toolCallId": "old", "kind": "edit", "status": "completed" }),
                    );
                }
                notice("Info: some tools are off");
                // no arguments, `agent stdio`: a list of modes. Else a config option
                let modes =
                    json!(["yolo", "ask", "default"].map(|m| json!({ "id": m, "value": m })));
                let mut s = json!({ "sessionId": "s1" });
                if args.is_empty() || args[0] == "agent" {
                    s["modes"] = json!({ "currentModeId": mode, "availableModes": modes });
                    s["models"] = json!({ "currentModelId": "a", "availableModels": [{ "modelId": "big/m-1" }] });
                } else {
                    s["configOptions"] = json!([
                        { "id": "mode", "currentValue": mode, "options": modes },
                        { "id": "model", "currentValue": "a", "options": [{ "value": "a" }, { "value": "big/m-1" }] },
                        { "id": "allow_all", "currentValue": "off", "options": [] },
                    ]);
                }
                answer(s);
            }
            "session/set_mode" | "session/set_config_option" => {
                if method == "session/set_mode" || p["configId"] == "mode" {
                    let new = p.get("modeId").or(p.get("value")).unwrap();
                    mode = new.as_str().unwrap().into();
                }
                answer(json!({}));
            }
            "session/set_model" => answer(json!({})),
            "session/prompt" => {
                let prompt = p["prompt"][0]["text"].as_str().unwrap();
                if turn == 0 {
                    // (what was put before the prompt ends with an empty line)
                    let last = prompt.split("\n\nAnswer with one JSON").next().unwrap();
                    let last = last.rsplit("\n\n").next().unwrap();
                    script = last.lines().next().unwrap().into();
                }
                if let Some(log) = &log {
                    let before = std::fs::read_to_string(log).unwrap_or_default();
                    std::fs::write(log, format!("{before}{script};")).unwrap();
                    if script == "history" {
                        script = format!("say {before}");
                    }
                }
                let end = || answer(json!({ "stopReason": "end_turn" }));
                notice("Info: thinking");
                if prompt.starts_with("That wasn't allowed")
                    || prompt.starts_with("You can't use tools")
                {
                    say("denied");
                    end();
                    continue;
                }
                match script.split_once(' ') {
                    Some(("stop", why)) => {
                        answer(json!({ "stopReason": why }));
                        continue;
                    }
                    // it goes on trying, and only its log tells
                    Some(("log", line)) => {
                        eprintln!("{line}");
                        sleep();
                    }
                    Some(("notice", words)) => {
                        notice(words);
                        end();
                        continue;
                    }
                    _ if script == "mode" => script = format!("say {mode}"),
                    _ if script == "loosen" => {
                        let all = json!([{ "id": "allow_all", "currentValue": "on" }]);
                        update(
                            json!({ "sessionUpdate": "config_option_update", "configOptions": all }),
                        );
                        sleep();
                    }
                    _ => {}
                }
                match act(&script, turn, &told) {
                    Act::Say(text) => {
                        say(&text);
                        if text.starts_with("half") {
                            sleep();
                        }
                        end();
                    }
                    Act::Fail(words) => refuse(-32603, &words),
                    Act::Tool(kind, input) => {
                        say("Let me see. ");
                        update(
                            json!({ "sessionUpdate": "tool_call", "toolCallId": "c1", "title": kind, "kind": kind,
                            "status": "pending", "rawInput": {}, "locations": [] }),
                        );
                        update(
                            json!({ "sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "in_progress",
                            "rawInput": input }),
                        );
                        let options = json!([
                            { "optionId": "a", "kind": "allow_always" }, { "optionId": "o", "kind": "allow_once" },
                            { "optionId": "r", "kind": "reject_once" },
                        ]);
                        let mut call =
                            json!({ "toolCallId": "c1", "rawInput": {}, "locations": [] });
                        // (Copilot first asks for the paths in a command, as if it read them)
                        if input["asks"].is_object() {
                            (call["kind"], call["rawInput"]) =
                                (json!("read"), input["asks"].clone());
                        }
                        put(
                            json!({ "jsonrpc": "2.0", "id": "q1", "method": "session/request_permission",
                            "params": { "sessionId": "s1", "toolCall": call, "options": options } }),
                        );
                        if let Some(file) = input["withdraw"].as_str() {
                            while !Path::new(file).exists() {
                                std::thread::sleep(Duration::from_millis(10));
                            }
                            put(
                                json!({ "jsonrpc": "2.0", "method": "$/cancel_request", "params": { "requestId": "q1" } }),
                            );
                            sleep();
                        }
                        let r = take();
                        assert_eq!(r["id"], "q1");
                        let yes = r["result"]["outcome"]["optionId"] == "o";
                        assert!(yes || r["result"]["outcome"]["optionId"] == "r");
                        let status = if yes { "completed" } else { "failed" };
                        update(
                            json!({ "sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": status }),
                        );
                        if input["again"] == true {
                            update(
                                json!({ "sessionUpdate": "tool_call", "toolCallId": "c1", "title": "x", "kind": "edit",
                                "status": "completed" }),
                            );
                        }
                        // (after a no most just stop)
                        if yes {
                            say("allowed");
                        }
                        end();
                    }
                    Act::Rogue => {
                        update(
                            json!({ "sessionUpdate": "tool_call", "toolCallId": "c9", "title": "x", "kind": "edit",
                            "status": "completed" }),
                        );
                        say("went on");
                        end();
                    }
                    Act::Raw(all) => {
                        all.into_iter().for_each(put);
                        say("went on");
                        end();
                    }
                }
                turn += 1;
            }
            // what it asks for and isn't given
            _ => {}
        }
    }
}
