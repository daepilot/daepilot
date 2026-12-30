//! pi, through `pi --mode rpc`: JSON lines in and out. It can be started with no tools, extensions, skills or context
//! files at all (checked with 0.73.1 and a scripted model). It never asks before it uses a tool, so it gets no folder.

use super::agent::{Agent, Answer, Held, Job, Run, Silence, TICK, Work, converse, failure};
use super::child::{Child, Next};
use super::find;
use crate::safe;
use daepilot_protocol::{ErrorKind, Failure};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// How long after a failed answer it may still say that it tries again.
const AGAIN: Duration = Duration::from_millis(1500);
/// What a task's conversation is kept in, after the task's id.
pub const SESSION: &str = ".pi.jsonl";

pub struct Pi;

impl Agent for Pi {
    fn id(&self) -> &'static str {
        "pi"
    }

    fn name(&self) -> &'static str {
        "pi"
    }

    fn command(&self) -> Option<Vec<String>> {
        find::command("pi", &[])
    }

    fn held(&self, work: Work) -> Held {
        match work {
            Work::Answers => Held::Strict,
            Work::ReadOnly => {
                Held::No("It doesn't ask before it reads, so it could read anywhere.")
            }
            Work::Folder => Held::No("It doesn't ask before it changes a file or runs a command."),
        }
    }

    /// Its login file is there and isn't empty (`{}`). Without one it may still have a key it doesn't tell about.
    fn logged_in(&self, _command: &[String]) -> Option<bool> {
        let own = crate::env::var("PI_CODING_AGENT_DIR").map(PathBuf::from);
        let dir = own.or_else(|| Some(find::home()?.join(".pi").join("agent")))?;
        std::fs::metadata(dir.join("auth.json"))
            .is_ok_and(|m| m.len() > 2)
            .then_some(true)
    }

    fn run(&self, command: &[String], job: &Job, run: &Arc<Run>) -> Result<Answer, Failure> {
        let failed = |e: std::io::Error| {
            Failure::new(ErrorKind::AgentFailed, format!("pi didn't start: {e}"))
        };
        let (session, system) = (job.file(SESSION), job.file(".system.txt"));
        if let Some(earlier) = &job.resume {
            std::fs::copy(earlier, &session).map_err(failed)?;
        }
        // a file of our own: pi would take a system prompt that is a path for the file it names
        safe::write_bytes(&system, job.answering().as_bytes()).map_err(failed)?;
        let fixed = "--mode rpc --no-tools --no-extensions --no-skills --no-prompt-templates --no-context-files \
                     --no-themes --append-system-prompt";
        let mut args: Vec<String> = fixed.split_whitespace().map(String::from).collect();
        args.push(String::new());
        args.extend([
            "--system-prompt".into(),
            system.to_string_lossy().into_owned(),
        ]);
        args.extend(["--session".into(), session.to_string_lossy().into_owned()]);
        if let Some(m) = &job.model {
            args.extend(["--model".into(), m.clone()]);
        }
        let child = Child::start(command, &args, &job.empty, &[]);
        let out = child.map_err(failed).and_then(|child| {
            run.holds(&child.tree);
            let mut talk = Talk { child, run, n: 0 };
            let first = match &job.schema {
                Some(s) => format!("{}\n\n{}", job.prompt, s.instruction()),
                None => job.prompt.clone(),
            };
            let said = converse(job, &first, run, |p| talk.turn(p).map(|t| (t, None)))?;
            talk.child.leave(Duration::from_secs(3));
            Ok(said)
        });
        let _ = std::fs::remove_file(system);
        let (text, data) = out?;
        Ok(Answer {
            text,
            data,
            session: session.to_string_lossy().into_owned(),
        })
    }
}

struct Talk<'a> {
    child: Child,
    run: &'a Run,
    n: u64,
}

impl Talk<'_> {
    /// A message, to the end of what it does with it.
    fn turn(&mut self, prompt: &str) -> Result<String, Failure> {
        self.n += 1;
        self.child
            .input
            .line(&json!({ "id": self.n, "type": "prompt", "message": prompt }));
        let mut silence = Silence::new();
        // a failed answer: it may still try again
        let mut trouble: Option<Failure> = None;
        loop {
            let v = match self
                .child
                .next(if trouble.is_some() { AGAIN } else { TICK })
            {
                Next::Line(v) => v,
                Next::Quiet => match trouble.take() {
                    Some(f) => return Err(f),
                    None => {
                        silence.check()?;
                        continue;
                    }
                },
                Next::End => {
                    return Err(trouble.unwrap_or_else(|| failure(&self.child.complaint())));
                }
            };
            silence.heard();
            match v["type"].as_str().unwrap_or("") {
                "response" if v["id"] == self.n && v["success"] != true => {
                    return Err(failure(v["error"].as_str().unwrap_or("")));
                }
                "message_start" if v["message"]["role"] == "assistant" => self.run.anew(),
                "message_update" if v["assistantMessageEvent"]["type"] == "text_delta" => {
                    self.run
                        .text(v["assistantMessageEvent"]["delta"].as_str().unwrap_or(""));
                }
                "tool_execution_end" if v["isError"] != true => {
                    let words = format!("pi used a tool ({}) and was ended", v["toolName"]);
                    return Err(Failure::new(ErrorKind::AgentFailed, words));
                }
                "auto_retry_start" => trouble = None,
                "auto_retry_end" if v["success"] == false => {
                    return Err(failure(v["finalError"].as_str().unwrap_or("")));
                }
                "agent_end" => match last_answer(&v["messages"]) {
                    Ok(text) => return Ok(text),
                    Err(f) => trouble = Some(f),
                },
                _ => {}
            }
        }
    }
}

/// The text of the last assistant message, or why there is none.
fn last_answer(messages: &Value) -> Result<String, Failure> {
    let mut all = messages.as_array().into_iter().flatten();
    let Some(m) = all.rfind(|m| m["role"] == "assistant") else {
        return Err(failure("pi gave no answer"));
    };
    if m["stopReason"] == "error" || m["stopReason"] == "aborted" {
        return Err(failure(m["errorMessage"].as_str().unwrap_or("")));
    }
    Ok(m["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["text"].as_str())
        .collect())
}
