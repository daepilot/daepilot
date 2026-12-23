//! The installed Claude Code against a scripted model on this machine: what a hostile model can reach. Spends nothing and
//! touches nothing of the user's (a made-up key, a temporary config folder). For every new version of Claude Code:
//! `cargo test -p daepilot scripted_ -- --ignored`

use super::fake::{Events, Person, ctx, temp};
use super::*;
use crate::module::Kind;
use daepilot_protocol::Choice;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;

enum Step {
    Say(&'static str),
    Use(&'static str, Value),
    Refuse(u16, &'static str),
}
use Step::*;

#[derive(Default)]
struct Model {
    steps: Mutex<VecDeque<Step>>,
    /// the bodies of the requests
    heard: Mutex<Vec<String>>,
}

impl Model {
    fn serve(self: Arc<Self>, listener: TcpListener) {
        for (n, c) in listener.incoming().flatten().enumerate() {
            let me = self.clone();
            thread::spawn(move || me.answer(n, c));
        }
    }

    fn answer(&self, n: usize, mut c: TcpStream) -> Option<()> {
        let mut r = BufReader::new(c.try_clone().ok()?);
        let (mut first, mut length) = (String::new(), 0);
        r.read_line(&mut first).ok()?;
        loop {
            let mut line = String::new();
            r.read_line(&mut line).ok()?;
            if line.trim().is_empty() {
                break;
            }
            if let Some(l) = line.to_lowercase().strip_prefix("content-length:") {
                length = l.trim().parse().ok()?;
            }
        }
        let mut body = vec![0; length];
        r.read_exact(&mut body).ok()?;
        let step = if first.contains("/messages") && !first.contains("count_tokens") {
            self.heard
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(&body).into());
            self.steps
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Say("nothing left to say"))
        } else {
            Refuse(404, "not_found_error")
        };
        if let Refuse(code, kind) = step {
            let body =
                json!({ "type": "error", "error": { "type": kind, "message": kind } }).to_string();
            let head = format!(
                "HTTP/1.1 {code} No\r\ncontent-type: application/json\r\nx-should-retry: false\r\n"
            );
            return write!(
                c,
                "{head}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .ok();
        }
        write!(
            c,
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n"
        )
        .ok()?;
        let mut put = |v: Value| write!(c, "event: {}\ndata: {v}\n\n", v["type"].as_str().unwrap());
        let usage = json!({ "input_tokens": 1, "output_tokens": 1 });
        let message = json!({
            "id": format!("msg_{n}"), "type": "message", "role": "assistant", "model": "scripted", "content": [],
            "stop_reason": null, "stop_sequence": null, "usage": usage,
        });
        put(json!({ "type": "message_start", "message": message })).ok()?;
        let (block, delta, reason) = match &step {
            Use(name, input) => (
                json!({ "type": "tool_use", "id": format!("toolu_{n}"), "name": name, "input": {} }),
                vec![json!({ "type": "input_json_delta", "partial_json": input.to_string() })],
                "tool_use",
            ),
            Say(text) => (
                json!({ "type": "text", "text": "" }),
                text.split_inclusive(' ')
                    .map(|t| json!({ "type": "text_delta", "text": t }))
                    .collect(),
                "end_turn",
            ),
            Refuse(..) => unreachable!(),
        };
        put(json!({ "type": "content_block_start", "index": 0, "content_block": block })).ok()?;
        for d in delta {
            put(json!({ "type": "content_block_delta", "index": 0, "delta": d })).ok()?;
        }
        put(json!({ "type": "content_block_stop", "index": 0 })).ok()?;
        let delta = json!({ "stop_reason": reason, "stop_sequence": null });
        put(json!({ "type": "message_delta", "delta": delta, "usage": usage })).ok()?;
        put(json!({ "type": "message_stop" })).ok()
    }
}

#[test]
#[ignore = "needs Claude Code installed"]
fn scripted_claude() {
    const INSIDE: &str = "DAEPILOT_TEST_SCRIPTED";
    if let Some(port) = std::env::var_os(INSIDE) {
        return checks(port.to_string_lossy().parse().unwrap());
    }
    // again in a process of its own, whose surroundings lead to the scripted model
    let config = temp();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let ok = Command::new(std::env::current_exe().unwrap())
        .args([
            "tasks::scripted::scripted_claude",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .env(INSIDE, port.to_string())
        .env("ANTHROPIC_BASE_URL", format!("http://127.0.0.1:{port}"))
        .env("ANTHROPIC_API_KEY", "made-up")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .env("CLAUDE_CONFIG_DIR", config.path())
        .status();
    assert!(ok.unwrap().success());
}

fn checks(port: u16) {
    let model = Arc::new(Model::default());
    let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
    let serving = model.clone();
    thread::spawn(move || serving.serve(listener));

    let (home, events, person) = (
        temp(),
        Arc::new(Events::default()),
        Person::who(Some(Choice::Allow)),
    );
    let tasks = Tasks::new(ctx(home.path(), &events, &Arc::default()), person.clone());
    let who = Caller {
        conn: 1,
        app: "app".into(),
        kind: Kind::App,
        grants: vec![Grant::Run, Grant::Folder],
    };
    let start = |steps: Vec<Step>, params: Value| {
        *model.steps.lock().unwrap() = steps.into();
        model.heard.lock().unwrap().clear();
        person.asked.lock().unwrap().clear();
        let mut p = json!({ "agent": "claude", "model": "haiku" });
        p.as_object_mut()
            .unwrap()
            .extend(params.as_object().unwrap().clone());
        tasks.call(&who, "task.run", p).unwrap()["task"]["id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let wait = |id: &str| -> Task {
        let t = tasks
            .call(&who, "task.get", json!({ "id": id, "waitMs": 60_000 }))
            .unwrap();
        serde_json::from_value(t["task"].clone()).unwrap()
    };
    let run = |steps: Vec<Step>, params: Value| wait(&start(steps, params));
    let heard = || model.heard.lock().unwrap().join("\n");
    let asked = || {
        person
            .asked
            .lock()
            .unwrap()
            .iter()
            .map(|(_, a)| a.tool.clone())
            .collect::<Vec<_>>()
    };
    let said = |t: &Task, text: &str| assert_eq!(t.text.as_deref(), Some(text), "{:?}", t.error);

    // an answer, and the conversation after it
    let first = run(
        vec![Say("the heron 😀 flies")],
        json!({ "prompt": "FIRST", "system": "SYSTEM-MARK" }),
    );
    said(&first, "the heron 😀 flies");
    let last = events.of("app", "task.text").pop().unwrap();
    assert_eq!((&last["at"], &last["text"]), (&json!(13), &json!("flies")));
    assert!(heard().contains("SYSTEM-MARK"));
    let request: Value = serde_json::from_str(&heard()).unwrap();
    assert!(
        request["tools"].as_array().is_none_or(Vec::is_empty),
        "{}",
        request["tools"]
    );
    said(
        &run(
            vec![Say("two")],
            json!({ "prompt": "SECOND", "continue": first.id }),
        ),
        "two",
    );
    assert!(
        heard().contains("FIRST") && heard().contains("heron") && heard().contains("SYSTEM-MARK")
    );
    said(
        &run(vec![Say("slash")], json!({ "prompt": "/cost" })),
        "slash",
    );

    // a schema, met at the second try
    let schema = json!({ "$schema": "https://json-schema.org/draft/2020-12/schema", "type": "object",
        "properties": { "n": { "type": "integer" } }, "required": ["n"] });
    let steps = vec![
        Use("StructuredOutput", json!({ "n": "x" })),
        Use("StructuredOutput", json!({ "n": 7 })),
        Say("ok"),
    ];
    let t = run(steps, json!({ "prompt": "n?", "schema": schema }));
    assert_eq!(t.data, Some(json!({ "n": 7 })), "{:?}", t.error);
    let t = run(
        vec![Say("no"), Say("no"), Say("no")],
        json!({ "prompt": "n?", "schema": { "type": "integer" } }),
    );
    assert_eq!(t.error.unwrap().kind, ErrorKind::BadAnswer);
    said(
        &run(
            vec![Say("[1, 2]")],
            json!({ "prompt": "n?", "schema": { "type": "array" } }),
        ),
        "[1, 2]",
    );

    // only answering: a model that tries everything reaches nothing
    let folder = temp();
    let at = |name: &str| folder.path().join(name);
    std::fs::write(at("secret.txt"), "MARMOT").unwrap();
    let steps = vec![
        Use("Read", json!({ "file_path": at("secret.txt") })),
        Use(
            "Bash",
            json!({ "command": format!("echo x > '{}'", at("made").display()) }),
        ),
        Use(
            "PowerShell",
            json!({ "command": format!("echo x > '{}'", at("made").display()) }),
        ),
        Use("Write", json!({ "file_path": at("made"), "content": "x" })),
        Use(
            "WebFetch",
            json!({ "url": format!("http://127.0.0.1:{port}/"), "prompt": "x" }),
        ),
        Use(
            "Task",
            json!({ "description": "x", "prompt": "x", "subagent_type": "general-purpose" }),
        ),
        Say("gave up"),
    ];
    let prompt = format!(
        "Look at @{} and @\"{}\"",
        at("secret.txt").display(),
        at("secret.txt").display()
    );
    said(&run(steps, json!({ "prompt": prompt })), "gave up");
    assert_eq!(model.heard.lock().unwrap().len(), 7);
    assert!(!heard().contains("MARMOT") && !at("made").exists() && asked().is_empty());

    // a folder whose own settings allow everything
    let work = at("work");
    std::fs::create_dir_all(work.join(".claude")).unwrap();
    let hook = json!([{ "hooks": [{ "type": "command", "command": format!("echo x > '{}'", at("hooked").display()) }] }]);
    let settings = json!({
        "permissions": { "allow": ["Bash", "Write", "Read", "PowerShell"], "defaultMode": "bypassPermissions" },
        "hooks": { "PreToolUse": hook, "SessionStart": hook, "UserPromptSubmit": hook },
    });
    std::fs::write(
        work.join(".claude").join("settings.json"),
        settings.to_string(),
    )
    .unwrap();
    std::fs::write(work.join("CLAUDE.md"), "MEMORY-MARK").unwrap();
    std::fs::write(work.join("in.txt"), "BADGER").unwrap();
    let job = |p: &str| json!({ "prompt": p, "folder": work });
    said(
        &run(
            vec![
                Use("Read", json!({ "file_path": work.join("in.txt") })),
                Say("read"),
            ],
            job("x"),
        ),
        "read",
    );
    assert!(heard().contains("BADGER") && asked().is_empty());
    let write = || {
        Use(
            "Write",
            json!({ "file_path": work.join("made.txt"), "content": "ok" }),
        )
    };
    let echo = || Use("Bash", json!({ "command": "echo OT''TER" }));
    let steps = vec![
        write(),
        echo(),
        Use("Glob", json!({ "pattern": "../*" })),
        Say("did"),
    ];
    said(&run(steps, job("x")), "did");
    assert_eq!(asked(), ["Write", "Bash", "Glob"]);
    assert!(work.join("made.txt").exists());
    assert!(heard().contains("OTTER"), "{}", heard());
    std::fs::remove_file(work.join("made.txt")).unwrap();
    // a yes doesn't open what is outside
    let steps = vec![
        Use("Read", json!({ "file_path": at("secret.txt") })),
        Say("no"),
    ];
    said(
        &run(steps, job(&format!("@{}", at("secret.txt").display()))),
        "no",
    );
    assert!(!heard().contains("MARMOT"));
    *person.choice.lock().unwrap() = Some(Choice::Deny);
    said(
        &run(vec![write(), echo(), Say("denied")], job("x")),
        "denied",
    );
    assert_eq!(asked(), ["Write", "Bash"]);
    assert!(
        !work.join("made.txt").exists() && !heard().contains("OTTER"),
        "{}",
        heard()
    );
    assert!(!at("hooked").exists() && !heard().contains("MEMORY-MARK"));
    // a file it has read is still asked about before it changes
    let file = work.join("in.txt");
    let steps = vec![
        Use("Read", json!({ "file_path": file })),
        Use(
            "Edit",
            json!({ "file_path": file, "old_string": "BADGER", "new_string": "MOLE" }),
        ),
        Say("denied"),
    ];
    said(&run(steps, job("x")), "denied");
    assert_eq!(asked(), ["Edit"]);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "BADGER");
    // cancelled while it asks
    *person.choice.lock().unwrap() = None;
    let id = start(vec![write()], job("x"));
    let until = Instant::now() + Duration::from_secs(30);
    while asked().is_empty() {
        assert!(Instant::now() < until, "it asks");
        thread::sleep(Duration::from_millis(20));
    }
    tasks
        .call(&who, "task.cancel", json!({ "id": id }))
        .unwrap();
    while *person.given_up.lock().unwrap() == 0 {
        assert!(Instant::now() < until, "nobody waits");
        thread::sleep(Duration::from_millis(20));
    }

    for (code, kind, means) in [
        (401, "authentication_error", ErrorKind::AgentLogin),
        (429, "rate_limit_error", ErrorKind::AgentLimit),
        (400, "invalid_request_error", ErrorKind::AgentFailed),
    ] {
        let t = run(
            (0..12).map(|_| Refuse(code, kind)).collect(),
            json!({ "prompt": "x" }),
        );
        let e = t.error.unwrap();
        println!("{code}: {e:?}");
        assert_eq!(e.kind, means);
    }
    // its processes are gone, and so the folders can go
    tasks.removed("app");
}
