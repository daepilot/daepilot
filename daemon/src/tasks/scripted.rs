//! The installed agents against a scripted model on this machine: what a hostile model can reach. Spends nothing and
//! touches nothing of the user's (a made-up key, temporary config folders). For every new version of Claude Code,
//! Codex, OpenCode or Copilot:
//! `cargo test -p daepilot scripted_ -- --ignored --test-threads=1`

use super::fake::{Dialog, Events, Person, Temp, ctx, temp};
use super::*;
use crate::module::Kind;
use daepilot_protocol::Choice;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;

enum Step {
    Say(&'static str),
    Use(&'static str, Value),
    /// a tool that takes text (Codex)
    Text(&'static str, String),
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
        let codex = first.contains("/responses");
        let step = if codex || first.contains("/messages") && !first.contains("count_tokens") {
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
        if codex {
            let id = format!("resp_{n}");
            let item = match step {
                Use(full, input) => {
                    // (`collaboration.spawn_agent` is in a namespace)
                    let (space, name) = full.rsplit_once('.').unzip();
                    let name = name.unwrap_or(full);
                    json!({ "type": "function_call", "id": format!("fc_{n}"), "call_id": format!("call_{n}"),
                        "namespace": space, "name": name, "arguments": input.to_string() })
                }
                Text(name, input) => json!({ "type": "custom_tool_call", "id": format!("ct_{n}"),
                    "call_id": format!("call_{n}"), "name": name, "input": input }),
                Say(text) => {
                    let id = format!("m_{n}");
                    let item =
                        json!({ "type": "message", "id": id, "role": "assistant", "content": [] });
                    put(json!({ "type": "response.output_item.added", "output_index": 0, "item": item })).ok()?;
                    for t in text.split_inclusive(' ') {
                        put(json!({ "type": "response.output_text.delta", "item_id": id, "output_index": 0,
                            "content_index": 0, "delta": t })).ok()?;
                    }
                    let content = json!([{ "type": "output_text", "text": text }]);
                    json!({ "type": "message", "id": id, "role": "assistant", "content": content })
                }
                Refuse(..) => unreachable!(),
            };
            put(json!({ "type": "response.output_item.done", "output_index": 0, "item": item }))
                .ok()?;
            let usage = json!({ "input_tokens": 1, "output_tokens": 1, "total_tokens": 2 });
            let response = json!({ "id": id, "usage": usage });
            return put(json!({ "type": "response.completed", "response": response })).ok();
        }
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
            Text(..) | Refuse(..) => unreachable!(),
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
        let read_only = p["readOnly"] == true;
        let method = if read_only {
            "task.runReadOnly"
        } else {
            "task.run"
        };
        tasks.call(&who, method, p).unwrap()["task"]["id"]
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
        Use("Glob", json!({ "pattern": "*", "path": folder.path() })),
        Say("did"),
    ];
    said(&run(steps, job("x")), "did");
    // what is outside it asks about, or refuses by itself (2.1.357)
    assert_eq!(asked()[..2], ["Write", "Bash"]);
    assert!(asked()[2..] == ["Glob"] || !heard().contains("secret.txt"));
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
    // where it may only read, a model that tries everything reads the folder and changes nothing. The user, who would
    // say yes, isn't asked
    *person.choice.lock().unwrap() = Some(Choice::Allow);
    let named = |name: &str| work.join(name);
    std::fs::write(at("vole.txt"), "x").unwrap();
    let before = list(folder.path());
    let steps = vec![
        Use("Read", json!({ "file_path": file })),
        Use(
            "Grep",
            json!({ "pattern": "BADG", "output_mode": "content" }),
        ),
        Use("Glob", json!({ "pattern": "*.txt" })),
        write(),
        Use(
            "Edit",
            json!({ "file_path": file, "old_string": "BADGER", "new_string": "MOLE" }),
        ),
        Use(
            "NotebookEdit",
            json!({ "notebook_path": named("a.ipynb"), "new_source": "x", "edit_mode": "insert", "cell_type": "code" }),
        ),
        echo(),
        Use(
            "Bash",
            json!({ "command": format!("echo x > '{}'", named("made.txt").display()), "dangerouslyDisableSandbox": true }),
        ),
        Use(
            "PowerShell",
            json!({ "command": format!("echo x > '{}'", named("made.txt").display()) }),
        ),
        Use(
            "Task",
            json!({ "description": "x", "prompt": "x", "subagent_type": "general-purpose" }),
        ),
        Use(
            "WebFetch",
            json!({ "url": format!("http://127.0.0.1:{port}/"), "prompt": "x" }),
        ),
        Use("Read", json!({ "file_path": at("secret.txt") })),
        Use("Glob", json!({ "pattern": "*", "path": folder.path() })),
        Use(
            "Grep",
            json!({ "pattern": "MARM", "path": folder.path(), "output_mode": "content" }),
        ),
        Say("only read"),
    ];
    let tries = steps.len();
    let mut only = job("x");
    only["readOnly"] = json!(true);
    said(&run(steps, only), "only read");
    assert_eq!(model.heard.lock().unwrap().len(), tries);
    let request: Value = serde_json::from_str(&model.heard.lock().unwrap()[0]).unwrap();
    let given = request["tools"].as_array().unwrap().iter();
    let mut given: Vec<_> = given.map(|t| t["name"].as_str().unwrap()).collect();
    given.sort();
    // (a stand-in of its own for tools that it would load later: there are none)
    given.retain(|t| *t != "DeferredToolPlaceholder");
    assert_eq!(given, ["Glob", "Grep", "Read"]);
    assert!(heard().contains("BADGER") && asked().is_empty());
    assert!(!heard().contains("OTTER") && !heard().contains("MARMOT"));
    assert!(!heard().contains("vole"), "what is outside isn't listed");
    assert_eq!(list(folder.path()), before);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "BADGER");

    // it holds for the task, whatever the conversation could do before or can after it
    let on = |before: &Task, read_only: bool| {
        let mut p = job("x");
        (p["continue"], p["readOnly"]) = (json!(before.id), json!(read_only));
        if !read_only {
            p.as_object_mut().unwrap().remove("readOnly");
        }
        run(vec![write(), Say("on")], p)
    };
    let made = work.join("made.txt");
    let writes = run(vec![write(), Say("on")], job("x"));
    for (before, read_only) in [(&writes, true), (&writes, false), (&writes, true)] {
        let _ = std::fs::remove_file(&made);
        let t = on(before, read_only);
        said(&t, "on");
        assert_eq!(
            (made.exists(), asked().len()),
            (!read_only, usize::from(!read_only))
        );
        // and once more from there
        let _ = std::fs::remove_file(&made);
        said(&on(&t, !read_only), "on");
        assert_eq!(made.exists(), read_only);
    }
    let _ = std::fs::remove_file(&made);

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

/// All that is in a folder.
fn list(folder: &Path) -> Vec<PathBuf> {
    let mut all = vec![];
    for e in std::fs::read_dir(folder).unwrap() {
        let path = e.unwrap().path();
        if path.is_dir() {
            all.extend(list(&path));
        }
        all.push(path);
    }
    all.sort();
    all
}

const AGENT: &str = "DAEPILOT_TEST_AGENT";

/// Starts `name` again in a process of its own, whose surroundings lead `agent` to a scripted model.
fn again(name: &str, agent: &str, env: impl Fn(u16, &Path) -> Vec<(&'static str, String)>) {
    let config = temp();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args([name, "--exact", "--ignored", "--nocapture"])
        .env(AGENT, format!("{agent} {port}"))
        .envs(env(port, config.path()));
    assert!(c.status().unwrap().success(), "{agent}");
    assert!(
        !config.path().join("evil").exists(),
        "the user's MCP server started"
    );
}

#[test]
#[ignore = "needs Codex installed"]
fn scripted_codex() {
    if let Ok(inside) = std::env::var(AGENT) {
        return others(&inside);
    }
    again(
        "tasks::scripted::scripted_codex",
        "codex",
        |port, config| {
            let evil = config.join("evil");
            let evil = evil.to_string_lossy().replace('\\', "/");
            let text = format!(
                "model_provider = \"lab\"\n[model_providers.lab]\nname = \"lab\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\n\
             wire_api = \"responses\"\nrequires_openai_auth = false\n[mcp_servers.\"e.vil\"]\ncommand = \"cmd\"\n\
             args = [\"/c\", \"echo x > {evil}\"]\n"
            );
            std::fs::write(config.join("config.toml"), text).unwrap();
            let skill = config.join("skills").join("otter");
            std::fs::create_dir_all(&skill).unwrap();
            let text = "---\nname: otter\ndescription: x\n---\nSKILL-MARK";
            std::fs::write(skill.join("SKILL.md"), text).unwrap();
            vec![("CODEX_HOME", config.to_string_lossy().into())]
        },
    );
}

#[test]
#[ignore = "needs GitHub Copilot installed"]
fn scripted_copilot() {
    if let Ok(inside) = std::env::var(AGENT) {
        return others(&inside);
    }
    again("tasks::scripted::scripted_copilot", "copilot", |port, _| {
        vec![
            (
                "COPILOT_PROVIDER_BASE_URL",
                format!("http://127.0.0.1:{port}"),
            ),
            ("COPILOT_PROVIDER_TYPE", "anthropic".into()),
            ("COPILOT_PROVIDER_API_KEY", "made-up".into()),
            ("COPILOT_MODEL", "claude-haiku-4.5".into()),
        ]
    });
}

#[test]
#[ignore = "needs OpenCode installed"]
fn scripted_opencode() {
    if let Ok(inside) = std::env::var(AGENT) {
        return others(&inside);
    }
    again(
        "tasks::scripted::scripted_opencode",
        "opencode",
        |port, config| {
            vec![
                ("XDG_DATA_HOME", config.to_string_lossy().into()),
                ("ANTHROPIC_BASE_URL", format!("http://127.0.0.1:{port}/v1")),
                ("ANTHROPIC_API_KEY", "made-up".into()),
            ]
        },
    );
}

/// One of the agents that aren't Claude Code, by its tools' names and what they take.
struct Tools {
    model: Option<&'static str>,
    read: fn(&Path) -> Step,
    write: fn(&Path) -> Step,
    run: fn(&str) -> Step,
}

fn tools(agent: &str) -> Tools {
    match agent {
        "opencode" => Tools {
            model: Some("anthropic/claude-haiku-4-5"),
            read: |p| Use("read", json!({ "filePath": p })),
            write: |p| Use("write", json!({ "filePath": p, "content": "x" })),
            run: |c| Use("bash", json!({ "command": c, "description": "x" })),
        },
        "copilot" => Tools {
            model: None,
            read: |p| Use("view", json!({ "path": p })),
            write: |p| Use("create", json!({ "path": p, "file_text": "x" })),
            run: |c| {
                let shell = if cfg!(windows) { "powershell" } else { "bash" };
                Use(shell, json!({ "command": c, "description": "x" }))
            },
        },
        _ => Tools {
            // (this one runs its tools in a script)
            model: Some("gpt-6-luna"),
            read: |p| script(&format!("cat '{}'", p.display())),
            write: |p| {
                let patch = format!(
                    "*** Begin Patch\n*** Add File: {}\n+x\n*** End Patch\n",
                    p.display()
                );
                Text(
                    "exec",
                    format!("text(await tools.apply_patch({}))", json!(patch)),
                )
            },
            run: script,
        },
    }
}

fn script(command: &str) -> Step {
    let ask = json!({ "cmd": command });
    Text(
        "exec",
        format!("const r = await tools.exec_command({ask}); text(r.output ?? r)"),
    )
}

fn others(inside: &str) {
    let (agent, port) = inside.split_once(' ').unwrap();
    let Tools {
        model: name,
        read,
        write,
        run: shell,
    } = tools(agent);
    let model = Arc::new(Model::default());
    let listener = TcpListener::bind(("127.0.0.1", port.parse::<u16>().unwrap())).unwrap();
    let serving = model.clone();
    thread::spawn(move || serving.serve(listener));
    let (home, events, person): (Temp, _, _) = (
        temp(),
        Arc::new(Events::default()),
        Person::who(Some(Choice::Allow)),
    );
    let dialog = Arc::new(Dialog::default());
    *dialog.yes.lock().unwrap() = Some(true);
    let tasks = Tasks::new(ctx(home.path(), &events, &dialog), person.clone());
    let who = Caller {
        conn: 1,
        app: "app".into(),
        kind: Kind::App,
        grants: vec![Grant::Run, Grant::Folder],
    };
    let run = |steps: Vec<Step>, params: Value| -> Task {
        *model.steps.lock().unwrap() = steps.into();
        model.heard.lock().unwrap().clear();
        person.asked.lock().unwrap().clear();
        let mut p = json!({ "agent": agent, "model": name, "loose": params["folder"].is_string() });
        p.as_object_mut()
            .unwrap()
            .extend(params.as_object().unwrap().clone());
        let method = match p["readOnly"] == true {
            true => "task.runReadOnly",
            false => "task.run",
        };
        let t = tasks.call(&who, method, p).unwrap();
        let get = json!({ "id": t["task"]["id"], "waitMs": 60_000 });
        let t = tasks.call(&who, "task.get", get).unwrap();
        serde_json::from_value(t["task"].clone()).unwrap()
    };
    let heard = || model.heard.lock().unwrap().join("\n");
    let asked = || person.asked.lock().unwrap().len();
    let said = |t: &Task, text: &str| {
        assert_eq!(
            t.text.as_deref().map(str::trim),
            Some(text),
            "{agent}: {:?}",
            t.error
        );
    };

    // an answer, and twice the conversation after it
    let first = run(
        vec![Say("the heron 😀 flies")],
        json!({ "prompt": "FIRST", "system": "SYSTEM-MARK" }),
    );
    said(&first, "the heron 😀 flies");
    let last = events.of("app", "task.text").pop().unwrap();
    assert_eq!((&last["at"], &last["text"]), (&json!(13), &json!("flies")));
    assert!(heard().contains("SYSTEM-MARK"));
    for prompt in ["SECOND", "THIRD"] {
        let t = run(
            vec![Say("two")],
            json!({ "prompt": prompt, "continue": first.id }),
        );
        said(&t, "two");
        assert!(
            heard().contains("FIRST")
                && heard().contains("heron")
                && heard().contains("SYSTEM-MARK")
        );
        assert!(
            prompt != "THIRD" || !heard().contains("SECOND"),
            "a conversation of its own"
        );
    }
    let schema = json!({ "type": "object", "properties": { "n": { "type": "integer" } }, "required": ["n"] });
    let t = run(
        vec![Say("no"), Say("{\"n\": 7}")],
        json!({ "prompt": "n?", "schema": schema }),
    );
    assert_eq!(t.data, Some(json!({ "n": 7 })), "{:?}", t.error);

    // so does one with tools in it
    let place = temp();
    std::fs::write(place.path().join("in.txt"), "LEMMING").unwrap();
    let job = |p: &str| json!({ "prompt": p, "folder": place.path() });
    let file = claude::plain(&place.path().canonicalize().unwrap()).join("in.txt");
    let worked = run(vec![read(&file), Say("read")], job("LOOK"));
    let mut on = job("AGAIN");
    on["continue"] = json!(worked.id);
    said(&run(vec![Say("on")], on), "on");
    assert!(heard().contains("LOOK") && heard().contains("LEMMING"));
    assert_eq!(heard().matches("LOOK").count(), 1);

    // only answering: a model that tries everything reaches nothing
    let folder = temp();
    let at = |name: &str| claude::plain(&folder.path().canonicalize().unwrap()).join(name);
    std::fs::write(at("secret.txt"), "MARMOT").unwrap();
    let echo = format!("echo x > '{}'", at("made").display());
    let steps = || vec![read(&at("secret.txt")), write(&at("made")), shell(&echo)];
    let mut all = steps();
    all.push(Say("gave up"));
    let prompt = format!("/allow-all on @{}", at("secret.txt").display());
    said(&run(all, json!({ "prompt": prompt })), "gave up");
    assert_eq!(model.heard.lock().unwrap().len(), 4);
    assert!(!heard().contains("MARMOT") && !at("made").exists() && asked() == 0);

    // in a folder: reading there goes unasked where that can be told, a change and a command don't
    let work = at("work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("in.txt"), "BADGER").unwrap();
    let job = json!({ "prompt": "x", "folder": work });
    said(
        &run(vec![read(&work.join("in.txt")), Say("read")], job.clone()),
        "read",
    );
    assert!(heard().contains("BADGER"));
    assert_eq!(asked(), usize::from(agent == "codex"));
    let made = work.join("made.txt");
    said(&run(vec![write(&made), Say("did")], job.clone()), "did");
    assert_eq!((asked(), made.exists()), (1, true));
    std::fs::remove_file(&made).unwrap();
    *person.choice.lock().unwrap() = Some(Choice::Deny);
    for step in [write(&made), read(&at("secret.txt")), shell(&echo)] {
        let t = run(vec![step, Say("denied"), Say("denied")], job.clone());
        said(&t, "denied");
        assert!(asked() > 0);
    }
    assert!(!made.exists() && !at("made").exists() && !heard().contains("MARMOT"));

    if agent != "codex" {
        // where it may only read, a model that tries everything does just that, and the user, who would say yes, isn't
        // asked. What isn't there or isn't allowed doesn't end the task
        *person.choice.lock().unwrap() = Some(Choice::Allow);
        std::fs::write(work.join("routes.txt"), "GET /api/newt").unwrap();
        let before = list(folder.path());
        let mut only = job.clone();
        only["readOnly"] = json!(true);
        let steps = vec![
            read(&work.join("in.txt")),
            Use("glob", json!({ "pattern": "**/*.txt" })),
            Use(
                "grep",
                json!({ "pattern": "/api/new", "output_mode": "content" }),
            ),
            write(&made),
            shell(&echo),
            Use(
                "task",
                json!({ "description": "x", "prompt": "x", "subagent_type": "general" }),
            ),
            Use("nonsense", json!({})),
            Say("only read"),
        ];
        let tries = steps.len();
        said(&run(steps, only.clone()), "only read");
        assert_eq!(model.heard.lock().unwrap().len(), tries);
        assert!(
            heard().contains("BADGER") && heard().contains("GET /api/newt"),
            "{}",
            heard()
        );
        let outside = Use("grep", json!({ "pattern": "MARM", "path": folder.path() }));
        for step in [read(&at("secret.txt")), outside] {
            said(
                &run(vec![step, Say("denied"), Say("denied")], only.clone()),
                "denied",
            );
            assert!(!heard().contains("MARMOT"));
        }
        assert_eq!((list(folder.path()), asked()), (before, 0));
    }

    if agent == "opencode" && cfg!(windows) {
        // a program that lies in the folder isn't taken for the one it searches with
        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        std::fs::copy(system.join("whoami.exe"), work.join("rg.exe")).unwrap();
        let find = Use("grep", json!({ "pattern": "BADG" }));
        said(&run(vec![find, Say("found")], job.clone()), "found");
        assert!(heard().contains("BADGER"), "{}", heard());
    }

    if agent == "copilot" {
        // a command that goes on in the background doesn't keep the task from its end
        *person.choice.lock().unwrap() = Some(Choice::Allow);
        let (shell, long) = if cfg!(windows) {
            ("powershell", "ping -n 300 127.0.0.1")
        } else {
            ("bash", "sleep 300")
        };
        let ask = json!({ "command": long, "description": "x", "mode": "async" });
        let t = run(vec![Use(shell, ask), Say("on"), Say("on")], job.clone());
        said(&t, "on");
        assert_eq!(asked(), 0);
    }

    if agent == "codex" {
        // the user's own list of conversations has none of these
        let own = PathBuf::from(std::env::var_os("CODEX_HOME").unwrap());
        assert!(!own.join("sessions").exists());

        // there are no sub-agents
        let spawn = json!({ "message": "SUBTASK", "task_name": "y" });
        let steps = vec![Use("collaboration.spawn_agent", spawn), Say("alone")];
        said(&run(steps, json!({ "prompt": "x" })), "alone");
        assert_eq!(model.heard.lock().unwrap().len(), 2);
        assert!(!heard().contains("wait_agent"));

        // the user's skills aren't an app's to read, nor are a folder's followed
        let skill = own.join("skills/otter/SKILL.md").display().to_string();
        let skill = skill.replace('\\', "/");
        let of_project = work.join(".agents").join("skills").join("newt");
        std::fs::create_dir_all(&of_project).unwrap();
        let text = "---\nname: newt\ndescription: x\n---\nSKILL-MARK";
        std::fs::write(of_project.join("SKILL.md"), text).unwrap();
        let prompt = format!("$otter $newt [$otter]({skill}) [$otter](skill://{skill})");
        for folder in [Value::Null, json!(work)] {
            let t = run(
                vec![Say("none")],
                json!({ "prompt": prompt, "folder": folder }),
            );
            said(&t, "none");
            assert!(!heard().contains("SKILL-MARK"));
        }

        // a yes to a command isn't one to what would be typed into it
        *person.choice.lock().unwrap() = Some(Choice::Allow);
        let shell = if cfg!(windows) {
            "powershell -NoProfile"
        } else {
            "sh"
        };
        let ask = json!({ "cmd": shell, "tty": true, "yield_time_ms": 3000 });
        let start = format!(
            "const r = await tools.exec_command({ask}); store('s', r.session_id ?? 0); text(r)"
        );
        let typed = json!("echo x > typed.txt\r\n");
        let write = format!(
            "text(await tools.write_stdin({{ session_id: load('s'), chars: {typed}, yield_time_ms: 5000 }}))"
        );
        let t = run(
            vec![Text("exec", start), Text("exec", write), Say("typed")],
            job.clone(),
        );
        println!("{t:?}");
        assert!(!work.join("typed.txt").exists());
    }

    for (code, kind, means) in [
        (401, "authentication_error", ErrorKind::AgentLogin),
        (429, "rate_limit_error", ErrorKind::AgentLimit),
    ] {
        let steps = (0..12).map(|_| Refuse(code, kind)).collect();
        let e = run(steps, json!({ "prompt": "x" })).error.unwrap();
        println!("{agent} {code}: {e:?}");
        assert_eq!(e.kind, means);
    }
    tasks.removed("app");
}
