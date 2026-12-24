//! The fake's tasks: the test's closure in place of an agent.

use super::super::script::{Script, Stage, Turn, fits};
use super::{Answer, Shared, no, now};
use daepilot_protocol::{
    AgentInfo, ApprovalAsk, Choice, ErrorKind, Failure, Grant, Hold, Task, TaskRun, TaskState, Way,
};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

/// All of it outlives the daemon, as the files of a real one do.
#[derive(Clone)]
pub struct Tasks(Arc<Held>);

struct Held {
    script: Script,
    agents: Mutex<Vec<AgentInfo>>,
    /// the oldest first
    all: Mutex<Vec<Job>>,
    changed: Condvar,
}

struct Job {
    app: String,
    task: Task,
    folder: Option<String>,
    read_only: bool,
    /// the whole conversation's, its own last
    prompts: Vec<String>,
    /// tools that got a yes for the whole conversation
    always: HashSet<String>,
}

impl Tasks {
    pub fn new(script: Script) -> Tasks {
        let strict = Way {
            hold: Hold::Strict,
            why: None,
        };
        let agent = AgentInfo {
            id: "claude".into(),
            name: "Scripted agent".into(),
            installed: true,
            version: Some("9.8.7".into()),
            logged_in: Some(true),
            answers: strict.clone(),
            folder: strict.clone(),
            read_only: strict,
            forks: true,
        };
        Tasks(Arc::new(Held {
            script,
            agents: Mutex::new(vec![agent]),
            all: Mutex::default(),
            changed: Condvar::new(),
        }))
    }

    pub fn agents(&self, all: Vec<AgentInfo>) {
        *self.0.agents.lock().unwrap() = all;
    }

    /// The daemon ends: what ran is told as `interrupted` by the next one.
    pub fn interrupt(&self) {
        for job in &mut *self.0.all.lock().unwrap() {
            if !job.task.state.ended() {
                job.end(Err(Failure::new(
                    ErrorKind::Interrupted,
                    "the daemon stopped while it ran",
                )));
            }
        }
        self.0.changed.notify_all();
    }

    fn pick(&self, ask: &TaskRun) -> Result<(String, Way), Failure> {
        let agents = self.0.agents.lock().unwrap();
        let way = |a: &AgentInfo| match ask.folder {
            Some(_) if ask.read_only => a.read_only.clone(),
            Some(_) => a.folder.clone(),
            None => a.answers.clone(),
        };
        let missing = || Failure::new(ErrorKind::AgentMissing, "no such agent is installed");
        let Some(id) = &ask.agent else {
            let does = |a: &&AgentInfo| a.installed && way(a).hold == Hold::Strict;
            let first = agents.iter().find(does).ok_or_else(missing)?;
            return Ok((first.id.clone(), way(first)));
        };
        let unknown = || Failure::invalid(format!("agent: unknown: {id}"));
        let agent = agents.iter().find(|a| a.id == *id).ok_or_else(unknown)?;
        let way = way(agent);
        if way.hold == Hold::No || way.hold == Hold::Loose && !ask.loose {
            let why = way.why.unwrap_or_default();
            return Err(Failure::new(ErrorKind::Unsupported, why));
        }
        if !agent.installed {
            return Err(missing());
        }
        Ok((id.clone(), way))
    }
}

impl Job {
    fn end(&mut self, how: Result<(String, Option<Value>), Failure>) {
        self.task.ended_at = Some(now());
        self.task.state = TaskState::Failed;
        match how {
            Ok((text, data)) => {
                self.task.state = TaskState::Done;
                (self.task.text, self.task.data) = (Some(text), data);
            }
            Err(why) => self.task.error = Some(why),
        }
    }
}

impl Shared {
    pub(super) fn task_call(self: &Arc<Self>, app: &str, method: &str, p: &Value) -> Answer {
        let id = p["id"].as_str().unwrap_or("");
        let mine = |j: &&mut Job| j.app == app && j.task.id == id;
        let held = &self.tasks.0;
        match method {
            "agent.list" => Ok(json!({ "agents": *held.agents.lock().unwrap() })),
            "task.run" | "task.runReadOnly" => {
                let mut ask: TaskRun =
                    serde_json::from_value(p.clone()).map_err(Failure::invalid)?;
                if method == "task.runReadOnly" {
                    ask.read_only = true;
                } else if ask.read_only {
                    return Err(Failure::invalid("readOnly: only with task.runReadOnly"));
                }
                Ok(json!({ "task": self.run(app, ask)? }))
            }
            "task.list" => {
                let all = held.all.lock().unwrap();
                let mine = all.iter().rev().filter(|j| j.app == app);
                Ok(json!({ "tasks": mine.map(|j| &j.task).collect::<Vec<_>>() }))
            }
            "task.get" => {
                let max = Duration::from_millis(p["waitMs"].as_u64().unwrap_or(0).min(60_000));
                let runs = |all: &mut Vec<Job>| {
                    all.iter_mut()
                        .find(mine)
                        .is_some_and(|j| !j.task.state.ended())
                };
                let all = held.all.lock().unwrap();
                let (mut all, _) = held.changed.wait_timeout_while(all, max, runs).unwrap();
                let job = all.iter_mut().find(mine);
                let job = job.ok_or_else(|| no(ErrorKind::NotFound))?;
                Ok(json!({ "task": job.task }))
            }
            "task.cancel" => {
                let mut all = held.all.lock().unwrap();
                let job = all.iter_mut().find(mine);
                let job = job.ok_or_else(|| no(ErrorKind::NotFound))?;
                if !job.task.state.ended() {
                    job.task.state = TaskState::Cancelled;
                    job.task.ended_at = Some(now());
                    self.tell(job);
                }
                Ok(json!({ "task": job.task }))
            }
            _ => Err(no(ErrorKind::UnknownMethod)),
        }
    }

    fn tell(&self, job: &Job) {
        let params = json!({ "task": job.task });
        self.event_to_app(&job.app, Some(Grant::Run), "task.changed", &params);
        self.tasks.0.changed.notify_all();
    }

    fn run(self: &Arc<Self>, app: &str, ask: TaskRun) -> Result<Task, Failure> {
        if ask.prompt.trim().is_empty() {
            return Err(Failure::invalid("prompt: empty"));
        }
        if let Some(folder) = &ask.folder {
            if !self.grants(app).contains(&Grant::Folder) {
                let why = "a task with a folder needs the folder grant";
                return Err(Failure::new(ErrorKind::Forbidden, why));
            }
            let path = Path::new(folder);
            if !path.is_absolute() || !path.is_dir() {
                return Err(Failure::invalid(format!("folder: not one: {folder}")));
            }
        }
        if ask.read_only && ask.folder.is_none() {
            let why = "readOnly: a task without a folder reads nothing";
            return Err(Failure::invalid(why));
        }
        let held = &self.tasks.0;
        let (mut prompts, mut always) = (vec![], HashSet::new());
        if let Some(id) = &ask.continues {
            let all = held.all.lock().unwrap();
            let earlier = all.iter().find(|j| j.app == app && j.task.id == *id);
            let earlier = earlier.ok_or_else(|| no(ErrorKind::NotFound))?;
            if earlier.task.state != TaskState::Done {
                let why = "continue: only a task that is done can be continued";
                return Err(Failure::invalid(why));
            }
            if earlier.folder != ask.folder {
                return Err(Failure::invalid("folder: this conversation has another"));
            }
            (prompts, always) = (earlier.prompts.clone(), earlier.always.clone());
        }
        let (agent, way) = self.tasks.pick(&ask)?;
        if way.hold == Hold::Loose && !self.consent() {
            let why = "the user said no";
            return Err(Failure::new(ErrorKind::ConsentDenied, why));
        }
        let earlier = prompts.clone();
        prompts.push(ask.prompt.clone());
        let mut job = Job {
            app: app.into(),
            task: Task {
                id: format!("t{}", self.id()),
                label: ask.label.clone(),
                agent,
                state: TaskState::Queued,
                created_at: now(),
                ended_at: None,
                text: None,
                data: None,
                error: None,
            },
            folder: ask.folder.clone(),
            read_only: ask.read_only,
            prompts,
            always,
        };
        let mut all = held.all.lock().unwrap();
        self.tell(&job);
        job.task.state = TaskState::Running;
        self.tell(&job);
        let task = job.task.clone();
        all.push(job);
        drop(all);
        let (me, id) = (self.clone(), task.id.clone());
        thread::spawn(move || {
            let mut stage = Live {
                shared: me.clone(),
                id: id.clone(),
                said: String::new(),
            };
            let how = me.tasks.0.script.play(Turn {
                prompt: ask.prompt,
                earlier,
                schema: ask.schema.clone(),
                folder: ask.folder.map(Into::into),
                stage: &mut stage,
            });
            let how = how.map_err(known).and_then(|(text, data)| {
                if let (Some(schema), Some(data)) = (&ask.schema, &data) {
                    fits(schema, data).map_err(|e| Failure::new(ErrorKind::BadAnswer, e))?;
                }
                Ok((text, data))
            });
            me.with(&id, |job| {
                job.end(how);
                me.tell(job);
            });
        });
        Ok(task)
    }

    /// `f` with a task that still runs.
    fn with<T>(&self, id: &str, f: impl FnOnce(&mut Job) -> T) -> Option<T> {
        let mut all = self.tasks.0.all.lock().unwrap();
        let job = all.iter_mut().find(|j| j.task.id == id)?;
        (!job.task.state.ended()).then(|| f(job))
    }
}

/// What a real agent can fail with.
pub fn known(mut why: Failure) -> Failure {
    if !matches!(why.kind, ErrorKind::AgentLogin | ErrorKind::AgentLimit) {
        why.kind = ErrorKind::AgentFailed;
    }
    why
}

/// A turn of a task that runs now.
struct Live {
    shared: Arc<Shared>,
    id: String,
    said: String,
}

impl Stage for Live {
    fn say(&mut self, text: &str) {
        let at = self.said.encode_utf16().count();
        self.said.push_str(text);
        self.shared.with(&self.id, |job| {
            job.task.text = Some(self.said.clone());
            let params = json!({ "id": self.id, "at": at, "text": text });
            self.shared
                .event_to_app(&job.app, Some(Grant::Run), "task.text", &params);
        });
    }

    fn wants(&mut self, tool: &str, input: Value) -> bool {
        self.said.clear();
        let (shared, id) = (&self.shared, &self.id);
        let asked = shared.with(id, |job| {
            let may = match tool {
                _ if job.folder.is_none() => Some(false),
                "Read" | "Glob" | "Grep" => Some(true),
                _ if job.read_only => Some(false),
                _ => job.always.contains(tool).then_some(true),
            };
            (job.app.clone(), may)
        });
        let Some((app, may)) = asked else {
            return false;
        };
        if let Some(may) = may {
            return may;
        }
        if !shared.grants(&app).contains(&Grant::Process) {
            return shared.consent();
        }
        let ask = ApprovalAsk {
            tool: tool.into(),
            input,
            can_always: true,
            context: Value::Null,
        };
        let approval = shared.ask(&app, ask, Some(id.clone()));
        let choice = loop {
            if let Some(choice) = shared.answer_to(&approval.id, Duration::from_millis(50)) {
                break choice;
            }
            if shared.with(id, |_| ()).is_none() {
                let _ = shared.resolve(&app, &json!(approval.id), Choice::Withdrawn);
            }
        };
        if choice == Choice::Always {
            shared.with(id, |job| job.always.insert(tool.into()));
        }
        matches!(choice, Choice::Allow | Choice::Always)
    }

    fn said(&self) -> String {
        self.said.clone()
    }
}
