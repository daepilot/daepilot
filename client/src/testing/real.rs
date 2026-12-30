//! The real daemon for tests. Its one agent only passes on to here what it's told, and speaks as Claude Code does.

use super::apart::{Env, environment};
use super::fake::known;
use super::script::{Script, Stage, Turn};
use daepilot_protocol::ErrorKind;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Error, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

/// Puts the agent into `home` and says what the daemon's environment is.
pub fn prepare(bin: &Path, home: &Path, script: Script) -> Env {
    let agents = home.join("test-agents");
    std::fs::create_dir_all(&agents).unwrap();
    let agent = ["daemon", "agent", &listen(script).to_string()].map(String::from);
    let (program, start) = (bin.display(), agent.join(" "));
    #[cfg(windows)]
    std::fs::write(
        agents.join("claude.cmd"),
        format!("@\"{program}\" {start} %*\r\n"),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = agents.join("claude");
        std::fs::write(
            &file,
            format!("#!/bin/sh\nexec '{program}' {start} \"$@\"\n"),
        )
        .unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut env = environment(home);
    env.push(("DAEPILOT_HOME".into(), home.into()));
    env.push(("DAEPILOT_CONSENT".into(), home.join("consent").into()));
    env.push(("DAEPILOT_AGENTS".into(), agents.into()));
    // one from before there was a scripted agent would look for the user's
    let said = command(bin, &env).args(agent).arg("--version").output();
    let said = said.map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    assert!(
        said.as_ref().is_ok_and(|s| s.contains(VERSION)),
        "{program} is older than this client, so it can't be held to the scripted agent: {said:?}"
    );
    env
}

pub fn command(program: &Path, env: &Env) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null());
    cmd
}

const VERSION: &str = "9.8.7 (scripted)";

/// The other end of the agent's program, for as long as this process runs. Its port.
fn listen(script: Script) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let conversations = Conversations::default();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (script, conversations) = (script.clone(), conversations.clone());
            // it ends when the daemon ends its program
            thread::spawn(move || drop(play(stream, &script, &conversations)));
        }
    });
    port
}

/// The prompts of each, by session.
type Conversations = Arc<Mutex<HashMap<String, Vec<String>>>>;

/// One run of the program: a line of JSON for each message.
struct Program {
    from: BufReader<TcpStream>,
    to: TcpStream,
}

impl Program {
    fn take(&mut self) -> Result<Value, Error> {
        let mut line = String::new();
        if self.from.read_line(&mut line)? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        Ok(serde_json::from_str(&line)?)
    }

    fn put(&mut self, message: Value) {
        // when it has gone, `take` says so
        let _ = self.to.write_all(format!("{message}\n").as_bytes());
    }
}

fn play(stream: TcpStream, script: &Script, conversations: &Conversations) -> Result<(), Error> {
    let mut program = Program {
        from: BufReader::new(stream.try_clone()?),
        to: stream,
    };
    let started = program.take()?;
    let args: Vec<&str> = started["args"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    match args.first() {
        Some(&"--version") => return writeln!(program.to, "{VERSION}"),
        Some(&"auth") => return writeln!(program.to, r#"{{"loggedIn":true}}"#),
        _ => {}
    }
    let after = |name: &str| {
        let at = args.iter().position(|a| *a == name)?;
        args.get(at + 1).copied()
    };
    let mut tools: Vec<&str> = after("--tools").unwrap_or("").split(',').collect();
    tools.retain(|t| !t.is_empty());
    let folder = tools
        .contains(&"Read")
        .then(|| PathBuf::from(started["cwd"].as_str().unwrap_or("")));
    let before = after("--resume").and_then(|s| conversations.lock().unwrap().get(s).cloned());
    let mut earlier = before.unwrap_or_default();
    let schema = program.take()?["request"]["jsonSchema"].take();
    let schema = (!schema.is_null()).then_some(schema);
    if schema.is_some() {
        tools.push("StructuredOutput");
    }
    let mut uses = 0;
    loop {
        let message = program.take()?;
        let prompt = message["message"]["content"].as_str().unwrap_or("");
        program.put(json!({ "type": "system", "subtype": "init", "tools": tools, "mcp_servers": [], "permissionMode": "default" }));
        let mut stage = Played {
            program: &mut program,
            said: String::new(),
            uses: &mut uses,
        };
        let how = script.play(Turn {
            prompt: prompt.into(),
            earlier: earlier.clone(),
            schema: schema.clone(),
            folder: folder.clone(),
            stage: &mut stage,
        });
        earlier.push(prompt.into());
        if let Some(session) = after("--session-id") {
            let mut all = conversations.lock().unwrap();
            all.insert(session.into(), earlier.clone());
        }
        match how.map_err(known) {
            Ok((text, data)) => program.put(json!({ "type": "result", "subtype": "success", "is_error": false, "result": text, "structured_output": data })),
            Err(why) => {
                let kind = match why.kind {
                    ErrorKind::AgentLogin => "authentication_failed",
                    ErrorKind::AgentLimit => "rate_limit",
                    _ => "unknown",
                };
                program.put(json!({ "type": "assistant", "error": kind, "message": { "content": [] } }));
                program.put(json!({ "type": "result", "subtype": "success", "is_error": true, "result": why.message }));
            }
        }
    }
}

struct Played<'a> {
    program: &'a mut Program,
    said: String,
    uses: &'a mut u32,
}

impl Stage for Played<'_> {
    fn say(&mut self, text: &str) {
        let event = |event: Value| json!({ "type": "stream_event", "event": event });
        if self.said.is_empty() {
            self.program.put(event(json!({ "type": "message_start" })));
        }
        self.said.push_str(text);
        let delta = json!({ "type": "text_delta", "text": text });
        self.program.put(event(
            json!({ "type": "content_block_delta", "delta": delta }),
        ));
    }

    fn wants(&mut self, tool: &str, input: Value) -> bool {
        self.said.clear();
        *self.uses += 1;
        let id = format!("use-{}", self.uses);
        let content = |part: Value| json!({ "content": [part] });
        self.program.put(json!({ "type": "assistant",
            "message": content(json!({ "type": "tool_use", "id": id, "name": tool, "input": input })) }));
        self.program.put(json!({ "type": "control_request", "request_id": id,
            "request": { "subtype": "can_use_tool", "tool_name": tool, "input": input, "tool_use_id": id } }));
        let answer = self.program.take().unwrap_or_default();
        let may = answer["response"]["response"]["behavior"] == "allow";
        self.program.put(json!({ "type": "user",
            "message": content(json!({ "type": "tool_result", "tool_use_id": id, "is_error": !may })) }));
        may
    }

    fn said(&self) -> String {
        self.said.clone()
    }
}
