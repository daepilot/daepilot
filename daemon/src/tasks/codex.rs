//! Codex, through `codex exec --json`.
//!
//! Not offered for any task (`cannot`): with every switch it has (0.167.0), the model still gets `apply_patch`,
//! `spawn_agent` and a script runner, and the user's own AGENTS.md and list of skills; in a folder it runs what it takes
//! for harmless, reading outside included, without asking. The runner is what is left when that is accepted: a read-only
//! sandbox, no shell, none of the user's settings, rules or MCP servers.

use super::agent::{Agent, Answer, Job, Run, Silence, TICK, converse, failure};
use super::child::{self, Child, Next};
use super::{find, store};
use daepilot_protocol::{ErrorKind, Failure};
use std::sync::Arc;
use std::time::Duration;

const OFF: [&str; 13] = [
    "shell_tool",
    "unified_exec",
    "apps",
    "plugins",
    "multi_agent",
    "image_generation",
    "view_image",
    "goals",
    "sleep_tool",
    "hooks",
    "tool_suggest",
    "skill_search",
    "memories",
];

pub struct Codex;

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

    fn cannot(&self, folder: bool) -> Option<&'static str> {
        Some(if folder {
            "Codex runs some commands without asking, so it can't work in a folder"
        } else {
            "Codex keeps some of its tools and the user's own instructions, so it can't be held to only answering"
        })
    }

    fn logged_in(&self, command: &[String]) -> Option<bool> {
        match child::ask(command, &["login", "status"], Duration::from_secs(10))?.0? {
            0 => Some(true),
            1 => Some(false),
            _ => None,
        }
    }

    fn run(&self, command: &[String], job: &Job, run: &Arc<Run>) -> Result<Answer, Failure> {
        let (system, schema) = (job.file(".system.txt"), job.file(".schema.json"));
        let failed = |e: std::io::Error| {
            Failure::new(ErrorKind::AgentFailed, format!("Codex didn't start: {e}"))
        };
        store::write(&system, job.answering().as_bytes()).map_err(failed)?;
        if let Some(s) = &job.schema {
            store::write(&schema, s.raw.to_string().as_bytes()).map_err(failed)?;
        }
        // each message is a run of its own; the second one goes on with the first one's conversation
        let mut session: Option<String> = None;
        let out = converse(job, &job.prompt, run, |prompt| {
            let mut args = vec!["exec".to_string()];
            match (&session, &job.resume) {
                (Some(own), _) => args.extend(["resume".into(), own.clone()]),
                (None, Some(earlier)) => args.extend(["fork".into(), earlier.clone()]),
                _ => {}
            }
            let fixed = "--json --skip-git-repo-check --ignore-user-config --ignore-rules";
            args.extend(fixed.split(' ').map(String::from));
            args.extend(
                OFF.iter()
                    .flat_map(|f| ["--disable".to_string(), f.to_string()]),
            );
            let instructions = format!(
                "model_instructions_file={}",
                serde_json::json!(system.to_string_lossy())
            );
            for c in [
                "sandbox_mode=\"read-only\"",
                "approval_policy=\"never\"",
                "web_search=\"disabled\"",
                &instructions,
            ] {
                args.extend(["-c".into(), c.into()]);
            }
            if job.schema.is_some() {
                args.extend([
                    "--output-schema".into(),
                    schema.to_string_lossy().into_owned(),
                ]);
            }
            if let Some(m) = &job.model {
                args.extend(["--model".into(), m.clone()]);
            }
            args.push("-".into());
            let mut child = Child::start(command, &args, &job.empty, &[]).map_err(failed)?;
            run.holds(&child.tree);
            child.input.write(prompt.as_bytes());
            child.input.close();
            let text = read(&mut child, &mut session)?;
            child.leave(Duration::from_secs(5));
            Ok((text, None))
        });
        let _ = (std::fs::remove_file(system), std::fs::remove_file(schema));
        let (text, data) = out?;
        Ok(Answer {
            text,
            data,
            session: session.unwrap_or_default(),
        })
    }
}

fn read(child: &mut Child, session: &mut Option<String>) -> Result<String, Failure> {
    let mut silence = Silence::new();
    let (mut text, mut trouble) = (String::new(), String::new());
    loop {
        let v = match child.next(TICK) {
            Next::Line(v) => v,
            Next::Quiet => {
                silence.check()?;
                continue;
            }
            Next::End if !trouble.is_empty() => return Err(failure(&trouble)),
            Next::End => return Err(failure(&child.complaint())),
        };
        silence.heard();
        match v["type"].as_str().unwrap_or("") {
            "thread.started" => *session = v["thread_id"].as_str().map(String::from),
            "item.completed" if v["item"]["type"] == "agent_message" => {
                text = v["item"]["text"].as_str().unwrap_or("").into();
            }
            "error" => trouble = v["message"].as_str().unwrap_or("").into(),
            "turn.failed" => {
                return Err(failure(v["error"]["message"].as_str().unwrap_or(&trouble)));
            }
            "turn.completed" => return Ok(text),
            _ => {}
        }
    }
}
