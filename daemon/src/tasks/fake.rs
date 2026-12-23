//! For the tests: an agent program that speaks each agent's protocol and does what the prompt says, and stand-ins for the
//! rest of the daemon. The program is this test binary, started again on its `agent` test.

use super::agent::{Agent, Answer, Job, Run};
use crate::module::{Approver, Consent, Ctx, Outbox, Question};
use daepilot_protocol::{ApprovalAsk, Choice, ErrorKind, Failure, Grant};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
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

/// A real agent's runner with the fake program behind it.
pub struct Fake<A>(pub A);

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
        Some(program())
    }
    fn cannot(&self, folder: bool) -> Option<&'static str> {
        // (Codex's runner is tested, though it is offered for nothing)
        if self.id() == "codex" && !folder {
            None
        } else {
            self.0.cannot(folder)
        }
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
    fn cannot(&self, folder: bool) -> Option<&'static str> {
        self.0.cannot(folder)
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
    fn connections(&self, _: &str) -> usize {
        1
    }
    fn app(&self, _: &str) -> Option<(String, Vec<Grant>)> {
        None
    }
}

/// The person: answers with `choice`; None = never answers. Keeps what was asked, and what went on with what.
#[derive(Default)]
pub struct Person {
    pub choice: Mutex<Option<Choice>>,
    pub asked: Mutex<Vec<(String, ApprovalAsk)>>,
    pub given_up: Mutex<usize>,
    pub went_on: Mutex<Vec<(String, String, String)>>,
}

impl Person {
    pub fn who(choice: Option<Choice>) -> Arc<Person> {
        Arc::new(Person {
            choice: Mutex::new(choice),
            ..Default::default()
        })
    }
}

impl Approver for Person {
    fn ask(&self, _app: &str, task: &str, ask: ApprovalAsk, still: &dyn Fn() -> bool) -> Choice {
        self.asked.lock().unwrap().push((task.into(), ask));
        while still() {
            if let Some(c) = *self.choice.lock().unwrap() {
                return c;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        *self.given_up.lock().unwrap() += 1;
        Choice::Withdrawn
    }
    fn continues(&self, app: &str, task: &str, before: &str) {
        self.went_on
            .lock()
            .unwrap()
            .push((app.into(), task.into(), before.into()));
    }
}

struct Nobody;

impl Consent for Nobody {
    fn ask(&self, _: &Question, _: &dyn Fn() -> bool) -> bool {
        false
    }
}

pub fn ctx(home: &Path, out: &Arc<Events>) -> Ctx {
    Ctx {
        home: home.into(),
        out: out.clone(),
        consent: Arc::new(Nobody),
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
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["--version"] => print!("9.8.7 (Fake)"),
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
        ["exec", ..] => codex(&args),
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
        }
        turn += 1;
    }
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
        }
        turn += 1;
    }
}

fn codex(args: &[String]) {
    let mut prompt = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut prompt).unwrap();
    // a second message is a second process: the script is kept beside its other files
    let config = args
        .iter()
        .find(|a| a.starts_with("model_instructions_file="))
        .unwrap();
    let system: String = serde_json::from_str(config.split_once('=').unwrap().1).unwrap();
    let kept = system.replace(".system.txt", ".script");
    let turn = usize::from(args[1] == "resume");
    if turn == 0 {
        std::fs::write(&kept, prompt.lines().next().unwrap()).unwrap();
    }
    let script = std::fs::read_to_string(&kept).unwrap();
    put(json!({ "type": "thread.started", "thread_id": "th1" }));
    match act(&script, turn, args) {
        Act::Say(text) => {
            put(
                json!({ "type": "item.completed", "item": { "type": "agent_message", "text": text } }),
            );
            put(json!({ "type": "turn.completed" }));
        }
        Act::Fail(words) => put(json!({ "type": "turn.failed", "error": { "message": words } })),
        _ => sleep(),
    }
}
