//! `agent.list` and `task.*`: an app's tasks, given to the agent its user already has. See docs/protocol.md.

mod acp;
mod agent;
mod child;
mod claude;
mod codex;
#[cfg(test)]
mod fake;
mod find;
mod loose;
mod pi;
mod rpc;
mod schema;
#[cfg(test)]
mod scripted;
mod store;
#[cfg(test)]
mod tests;
mod usage;

use crate::module::{Answering, Approver, Caller, Ctx, Method, Module, Outbox};
use crate::safe::{self, now_ms as now};
pub use find::only_in;

use agent::{Agent, Answer, Held, Job, Run, Work};
use daepilot_protocol::{
    AgentInfo, ApprovalAsk, Choice, ErrorKind, Failure, Grant, Hold, Task, TaskRun, TaskState,
};
use loose::Loose;
use schema::Schema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread;
use std::time::{Duration, Instant};
use store::{Record, Store, Talk};
use usage::Usage;

/// Tasks that run at a time, over all apps.
const RUNNING_MAX: usize = 4;
/// How long what was found out about the agents counts.
const LOOKED: Duration = Duration::from_secs(20);
/// What one app may have that isn't done yet: tasks, and bytes asked.
const WAITING_MAX: usize = 200;
const WAITING_BYTES: usize = 32 * 1024 * 1024;
/// A system prompt stays with its task for as long as that is kept.
const SYSTEM_MAX: usize = 256 * 1024;
/// In characters: a mark, not a place to keep things.
const LABEL_MAX: usize = 200;
/// Ended tasks kept per app, and for how long.
const KEPT_MAX: usize = 200;
const KEPT_MS: u64 = 30 * 24 * 60 * 60 * 1000;
const WAIT_MAX_MS: u64 = 60_000;
/// Ended tasks in `task.all`.
const ALL_MAX: usize = 100;

const METHODS: &[Method] = &[
    ("agent.list", Some(Grant::Run)),
    ("task.run", Some(Grant::Run)),
    ("task.runReadOnly", Some(Grant::Run)),
    ("task.get", Some(Grant::Run)),
    ("task.list", Some(Grant::Run)),
    ("task.cancel", Some(Grant::Run)),
    // for the user, over all apps
    ("task.all", None),
    ("task.stop", None),
    ("task.usage", None),
];

pub struct Tasks {
    me: Weak<Tasks>,
    out: Arc<dyn Outbox>,
    approver: Arc<dyn Approver>,
    /// in the order in which one is picked when the app names none
    agents: Vec<Box<dyn Agent>>,
    /// what the last look at the agents found, when it began, and whether the environment was `settled`
    looked: Mutex<Option<(Instant, bool, Vec<AgentInfo>)>>,
    loose: Loose,
    store: Store,
    usage: Usage,
    state: Mutex<State>,
    /// a task ended, went away, or the daemon stops
    changed: Condvar,
}

#[derive(Default)]
struct State {
    entries: HashMap<String, Entry>,
    queue: VecDeque<String>,
    /// tasks whose runner is still at work, cancelled ones included, and their apps
    running: HashMap<String, String>,
    /// when each app last had its turn: the count of all turns
    turns: HashMap<String, u64>,
    turn: u64,
    /// the order they came in
    count: u64,
    stopping: bool,
}

struct Entry {
    record: Record,
    order: u64,
    /// what was asked, in bytes
    asked: usize,
    /// the task whose conversation it goes on with
    continues: Option<String>,
    /// it goes before its app's others
    first: bool,
    /// what its app needs for it
    needs: &'static [Grant],
    /// while it is queued
    job: Option<Box<Job>>,
    run: Arc<Run>,
}

/// Stands where the person does for a task that may only read.
struct Refuses;

impl Approver for Refuses {
    fn ask(&self, _app: &str, _task: &str, _ask: ApprovalAsk) -> Answering {
        Box::new(|_| Choice::Deny)
    }
    fn continues(&self, _app: &str, _task: &str, _before: &str) {}
}

impl State {
    /// Puts a task behind all others, or, when it is a `first` one, before those of its app that aren't. For the other
    /// apps it makes no difference.
    fn wait(&mut self, id: &str) {
        let me = &self.entries[id];
        let after = |q: &String| {
            let e = self.entries.get(q);
            e.is_some_and(|e| me.first && !e.first && e.record.app == me.record.app)
        };
        let at = self.queue.iter().position(after);
        self.queue.insert(at.unwrap_or(self.queue.len()), id.into());
    }

    /// The task whose turn it is: of the app that has the fewest at work, and among those of the one that waited longest
    /// since its last turn. An extension is an app of its own here.
    fn next(&mut self) -> Option<String> {
        let mut first: HashMap<&str, (usize, &String)> = HashMap::new();
        for (i, id) in self.queue.iter().enumerate() {
            if let Some(e) = self.entries.get(id) {
                first.entry(&e.record.app).or_insert((i, id));
            }
        }
        let at_work = |app: &str| self.running.values().filter(|a| *a == app).count();
        let turn = |app: &str| self.turns.get(app).copied().unwrap_or(0);
        let next = first
            .into_iter()
            .min_by_key(|(app, (i, _))| (at_work(app), turn(app), *i));
        let id = next.map(|(_, (_, id))| id.clone())?;
        self.queue.retain(|q| *q != id);
        Some(id)
    }
}

impl Entry {
    fn ended(&self) -> bool {
        self.record.task.state.ended()
    }

    /// The task as an app sees it: a running one has the text that is written so far.
    fn task(&self) -> Task {
        let mut t = self.record.task.clone();
        if t.state == TaskState::Running {
            t.text = self.run.written();
        }
        t
    }
}

fn not_found() -> Failure {
    Failure::new(ErrorKind::NotFound, "no such task")
}

fn interrupted() -> Failure {
    Failure::new(
        ErrorKind::Interrupted,
        "the daemon stopped before this task was done",
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Get {
    id: String,
    wait_ms: Option<u64>,
}

/// In the order in which one is picked when the app names none.
fn agents() -> Vec<Box<dyn Agent>> {
    let mut all: Vec<Box<dyn Agent>> = vec![
        Box::new(claude::Claude),
        Box::new(codex::Codex::new()),
        Box::new(pi::Pi),
    ];
    for a in acp::agents() {
        all.push(Box::new(a));
    }
    all
}

impl Tasks {
    pub fn new(ctx: Ctx, approver: Arc<dyn Approver>) -> Arc<Tasks> {
        Tasks::with(ctx, approver, agents())
    }

    fn with(ctx: Ctx, approver: Arc<dyn Approver>, agents: Vec<Box<dyn Agent>>) -> Arc<Tasks> {
        let store = Store::new(&ctx.home);
        let usage = Usage::new(&ctx.home);
        let mut state = State::default();
        let mut apps = HashSet::new();
        for mut record in store.load() {
            if !record.task.state.ended() {
                record.task.state = TaskState::Failed;
                record.task.ended_at = Some(now());
                record.task.error = Some(interrupted());
                store.save(&record);
            }
            apps.insert(record.app.clone());
            let run = Run::new(
                &record.app,
                &record.task.id,
                ctx.out.clone(),
                approver.clone(),
            );
            state.count += 1;
            let entry = Entry {
                record,
                order: state.count,
                asked: 0,
                continues: None,
                first: false,
                needs: &[],
                job: None,
                run,
            };
            state.entries.insert(entry.record.task.id.clone(), entry);
        }
        let tasks = Arc::new_cyclic(|me| Tasks {
            me: me.clone(),
            out: ctx.out.clone(),
            approver,
            agents,
            looked: Mutex::default(),
            loose: Loose::new(ctx),
            store,
            usage,
            state: Mutex::new(state),
            changed: Condvar::new(),
        });
        let mut st = tasks.lock();
        apps.iter().for_each(|a| tasks.prune(&mut st, a));
        drop(st);
        tasks
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// All agents, the ones that aren't installed too. Each look starts programs: what it found counts for a while, and
    /// calls that come during one share it.
    fn agents(&self) -> Vec<AgentInfo> {
        let mut looked = self.looked.lock().unwrap_or_else(|e| e.into_inner());
        let settled = crate::env::settled();
        let holds = |(at, then, _): &&(Instant, bool, _)| *then == settled && at.elapsed() < LOOKED;
        if let Some((_, _, found)) = looked.as_ref().filter(holds) {
            return found.clone();
        }
        let before = looked.take().map(|(_, _, found)| found);
        let found = self.look(&before.unwrap_or_default());
        *looked = Some((Instant::now(), settled, found.clone()));
        found
    }

    /// One that is too slow to say its version now (pi takes 4 s when nothing else runs) has the one it had `before`.
    fn look(&self, before: &[AgentInfo]) -> Vec<AgentInfo> {
        let look = |a: &dyn Agent| {
            let command = a.command();
            // (both have their own time: together they take no longer than one)
            let (version, logged_in) = thread::scope(|s| {
                let version = s.spawn(|| a.version(command.as_ref()?));
                let logged_in = command.as_ref().and_then(|c| a.logged_in(c));
                (version.join().ok().flatten(), logged_in)
            });
            let known = || before.iter().find(|b| b.id == a.id())?.version.clone();
            let version = version.or_else(|| command.as_ref().and_then(|_| known()));
            let old = version.as_ref().is_some_and(|v| find::older(v, a.oldest()));
            let way = |work| {
                let mut way = a.held(work).way();
                if old && way.hold != Hold::No {
                    way.hold = Hold::No;
                    way.why = Some(format!("It is older than {}.", a.oldest()));
                }
                way
            };
            AgentInfo {
                id: a.id().into(),
                name: a.name().into(),
                installed: command.is_some(),
                version,
                logged_in,
                answers: way(Work::Answers),
                folder: way(Work::Folder),
                read_only: way(Work::ReadOnly),
                forks: a.forks(),
            }
        };
        thread::scope(|s| {
            let all: Vec<_> = self
                .agents
                .iter()
                .map(|a| s.spawn(move || look(a.as_ref())))
                .collect();
            all.into_iter().filter_map(|j| j.join().ok()).collect()
        })
    }

    /// The agent for a task: the one that is named, else the first installed one that does it strictly.
    fn pick(&self, named: Option<&str>, work: Work) -> Result<&dyn Agent, Failure> {
        let missing = |words: String| Failure::new(ErrorKind::AgentMissing, words);
        if let Some(id) = named {
            let agent = self.agents.iter().find(|a| a.id() == id);
            let agent = agent.ok_or_else(|| Failure::invalid(format!("agent: unknown: {id}")))?;
            if let Held::No(why) = agent.held(work) {
                let words = format!("{} can't do this: {why}", agent.name());
                return Err(Failure::new(ErrorKind::Unsupported, words));
            }
            return match agent.command() {
                Some(_) => Ok(agent.as_ref()),
                None => Err(missing(format!("{} isn't installed", agent.name()))),
            };
        }
        let able: Vec<&dyn Agent> = self
            .agents
            .iter()
            .map(|a| a.as_ref())
            .filter(|a| a.held(work) == Held::Strict)
            .collect();
        able.iter()
            .find(|a| a.command().is_some())
            .copied()
            .ok_or_else(|| {
                let names: Vec<_> = able.iter().map(|a| a.name()).collect();
                missing(format!(
                    "no agent is installed that can be held to this ({}); one that can't be must be named",
                    names.join(", ")
                ))
            })
    }

    /// Whether this app may give this agent a task: one that isn't held to all of it needs the app's `loose`.
    /// True: and the user must have agreed.
    fn needs_yes(agent: &dyn Agent, work: Work, loose: bool) -> Result<bool, Failure> {
        match agent.held(work) {
            Held::Strict => Ok(false),
            Held::Loose(..) if loose => Ok(true),
            Held::Loose(why, _) | Held::No(why) => Err(Failure::new(
                ErrorKind::Unsupported,
                format!(
                    "{} can't be held to this task: {why} With `loose: true` it runs anyway, once the user has agreed to that",
                    agent.name()
                ),
            )),
        }
    }

    fn start(&self, who: &Caller, ask: TaskRun) -> Result<Task, Failure> {
        if ask.prompt.trim().is_empty() {
            return Err(Failure::invalid("prompt: empty"));
        }
        let system = ask.system.as_ref().map_or(0, String::len);
        if system > SYSTEM_MAX {
            return Err(Failure::invalid("system: longer than 256 KB"));
        }
        if ask.label.iter().flat_map(|l| l.chars()).count() > LABEL_MAX {
            return Err(Failure::invalid("label: longer than 200 characters"));
        }
        let schema = ask.schema.as_ref().map_or(0, |s| s.to_string().len());
        let asked = ask.prompt.len() + system + schema;
        // before anything is made of it, and again once it is added
        room(&self.lock(), &who.app, asked)?;
        let folder = match &ask.folder {
            Some(_) if !who.can(Grant::Folder) => {
                return Err(Failure::new(
                    ErrorKind::Forbidden,
                    "a task with a folder needs the folder grant",
                ));
            }
            Some(f) => {
                let f = real_folder(f)?;
                // an agent reads there without asking: the daemon's token, other apps' tasks. (In one that this is in,
                // it is asked about)
                if self.store.holds(&f) {
                    return Err(Failure::invalid("folder: it is daepilot's own"));
                }
                Some(f)
            }
            None if ask.read_only => {
                return Err(Failure::invalid(
                    "readOnly: a task without a folder reads nothing",
                ));
            }
            None => None,
        };
        let work = Work::of(folder.is_some(), ask.read_only);
        if let Some(m) = &ask.model {
            check_model(m)?;
        }
        let schema = ask
            .schema
            .map(Schema::new)
            .transpose()
            .map_err(Failure::invalid)?;
        let earlier = match &ask.continues {
            Some(id) => Some(self.earlier(&who.app, id, folder.as_deref())?),
            None => None,
        };
        let mut named = ask.agent;
        if let Some((agent, _)) = &earlier
            && named.get_or_insert_with(|| agent.clone()) != agent
        {
            return Err(Failure::invalid(format!(
                "agent: this conversation is with {agent}"
            )));
        }
        let agent = self.pick(named.as_deref(), work)?;
        if Tasks::needs_yes(agent, work, ask.loose)? {
            self.loose.ask(&self.store, who, agent)?;
        }
        let agent = agent.id();
        let talk = earlier.map(|(_, t)| t);
        let id = store::new_id();

        let mut st = self.lock();
        self.out.still(who, Grant::Run)?;
        if folder.is_some() {
            self.out.still(who, Grant::Folder)?;
        }
        if st.stopping {
            return Err(Failure::new(ErrorKind::Draining, "the daemon is stopping"));
        }
        room(&st, &who.app, asked)?;
        // (it may have been tidied up while the user was asked)
        if let Some(before) = &ask.continues {
            own(&st, &who.app, before)?;
        }
        let before = ask.continues.as_ref();
        let before = before.map(|b| self.store.files(&who.app, b)).transpose();
        let needs: &[Grant] = match folder {
            Some(_) => &[Grant::Run, Grant::Folder],
            None => &[Grant::Run],
        };
        let job = Box::new(Job {
            prompt: ask.prompt,
            system: ask.system.or_else(|| talk.as_ref()?.system.clone()),
            model: ask.model.or_else(|| talk.as_ref()?.model.clone()),
            schema,
            folder,
            read_only: ask.read_only,
            home: claude::plain(&self.store.home().map_err(Failure::internal)?),
            empty: self.store.empty(&who.app).map_err(Failure::internal)?,
            files: self.store.files(&who.app, &id).map_err(Failure::internal)?,
            resume: talk.map(|t| t.session),
            before: before.map_err(Failure::internal)?,
            loose: ask.loose,
        });
        if let Some(before) = &ask.continues {
            self.approver.continues(&who.app, &id, before);
        }
        // whatever its agent asks for, nobody is asked
        let approver = match work {
            Work::ReadOnly => Arc::new(Refuses),
            _ => self.approver.clone(),
        };
        st.count += 1;
        let task = Task {
            id: id.clone(),
            label: ask.label,
            agent: agent.into(),
            state: TaskState::Queued,
            created_at: now(),
            ended_at: None,
            text: None,
            data: None,
            error: None,
        };
        let entry = Entry {
            record: Record {
                app: who.app.clone(),
                task,
                began: None,
                talk: None,
            },
            order: st.count,
            asked,
            continues: ask.continues,
            first: ask.first,
            needs,
            job: Some(job),
            run: Run::new(&who.app, &id, self.out.clone(), approver),
        };
        self.tell(&entry);
        st.entries.insert(id.clone(), entry);
        st.wait(&id);
        self.pump(&mut st);
        self.prune(&mut st, &who.app);
        Ok(st.entries[&id].task())
    }

    /// The task whose conversation goes on: its agent and what it needs.
    fn earlier(
        &self,
        app: &str,
        id: &str,
        folder: Option<&Path>,
    ) -> Result<(String, Talk), Failure> {
        let st = self.lock();
        let r = &own(&st, app, id)?.record;
        let Some(talk) = &r.talk else {
            return Err(Failure::invalid(
                "continue: only a task that is done can be continued",
            ));
        };
        if talk.folder.as_deref() != folder {
            return Err(Failure::invalid(match &talk.folder {
                Some(f) => format!("folder: this conversation is in {}", f.display()),
                None => "folder: this conversation has none".into(),
            }));
        }
        Ok((r.task.agent.clone(), talk.clone()))
    }

    /// Saves a task as it is now and tells its app. Once for each state it comes to.
    fn tell(&self, e: &Entry) {
        let (r, t) = (&e.record, &e.record.task);
        match (r.began, t.ended_at) {
            (Some(at), None) => self.usage.began(&r.app, &t.agent, at),
            (Some(at), Some(end)) => {
                self.usage.ran(&r.app, &t.agent, at, end.saturating_sub(at));
            }
            (None, _) => {}
        }
        self.store.save(&e.record);
        self.out.to_app(
            &e.record.app,
            Some(Grant::Run),
            "task.changed",
            json!({ "task": e.record.task }),
        );
    }

    /// Starts what is queued while there is room, for one app after the other.
    fn pump(&self, st: &mut State) {
        while st.running.len() < RUNNING_MAX && !st.stopping {
            let Some(id) = st.next() else { return };
            let Some(e) = st.entries.get_mut(&id) else {
                continue;
            };
            let Some(job) = e.job.take() else { continue };
            let app = e.record.app.clone();
            e.record.task.state = TaskState::Running;
            e.record.began = Some(now());
            self.tell(e);
            let (me, agent, run) = (self.me.clone(), e.record.task.agent.clone(), e.run.clone());
            st.turn += 1;
            st.turns.insert(app.clone(), st.turn);
            st.running.insert(id, app);
            thread::spawn(move || {
                let Some(me) = me.upgrade() else { return };
                let work = std::panic::AssertUnwindSafe(|| me.work(&agent, &job, &run));
                let out = std::panic::catch_unwind(work).unwrap_or_else(|_| {
                    Err(Failure::new(
                        ErrorKind::AgentFailed,
                        "the daemon failed at this task",
                    ))
                });
                me.ended(&run, &job, out);
            });
        }
    }

    fn work(&self, agent: &str, job: &Job, run: &Arc<Run>) -> Result<Answer, Failure> {
        let agent = self.pick(Some(agent), job.work())?;
        // (an agent may have become less strict while the task waited)
        if Tasks::needs_yes(agent, job.work(), job.loose)?
            && !self.loose.agreed(&self.store, &run.app, agent)
        {
            let words = "the user didn't agree to this agent";
            return Err(Failure::new(ErrorKind::ConsentDenied, words));
        }
        let gone = || {
            Failure::new(
                ErrorKind::AgentMissing,
                format!("{} isn't installed", agent.name()),
            )
        };
        agent.run(&agent.command().ok_or_else(gone)?, job, run)
    }

    fn ended(&self, run: &Run, job: &Job, out: Result<Answer, Failure>) {
        run.let_go();
        if out.is_err() || run.stopped() {
            self.store.drop_own(&run.app, &run.task);
        }
        let mut st = self.lock();
        st.running.remove(&run.task);
        // (cancelled meanwhile: it has its end; its app removed: it is gone)
        if let Some(e) = st.entries.get_mut(&run.task).filter(|e| !e.ended()) {
            let t = &mut e.record.task;
            t.ended_at = Some(now());
            match out {
                Ok(a) => {
                    t.state = TaskState::Done;
                    (t.text, t.data) = (Some(a.text), a.data);
                    let (folder, system, model) =
                        (job.folder.clone(), job.system.clone(), job.model.clone());
                    e.record.talk = Some(Talk {
                        session: a.session,
                        folder,
                        system,
                        model,
                    });
                }
                Err(f) => {
                    t.state = TaskState::Failed;
                    t.error = Some(f);
                }
            }
            self.tell(e);
        } else {
            // (it may have been cancelled just now, after the look above)
            self.store.drop_own(&run.app, &run.task);
        }
        self.prune(&mut st, &run.app);
        self.pump(&mut st);
        self.changed.notify_all();
    }

    /// Ends a task that hasn't ended, whatever its runner is doing.
    fn end(&self, e: &mut Entry, state: TaskState, error: Option<Failure>) {
        if e.ended() {
            return;
        }
        e.run.cancel();
        e.job = None;
        e.record.task.state = state;
        e.record.task.ended_at = Some(now());
        e.record.task.error = error;
        self.tell(e);
    }

    fn cancel(&self, app: &str, id: &str) -> Result<Task, Failure> {
        let mut st = self.lock();
        own(&st, app, id)?;
        st.queue.retain(|q| q != id);
        let e = st.entries.get_mut(id).ok_or_else(not_found)?;
        self.end(e, TaskState::Cancelled, None);
        let task = e.task();
        self.changed.notify_all();
        Ok(task)
    }

    fn get(&self, app: &str, id: &str, wait: Duration) -> Result<Task, Failure> {
        let until = Instant::now() + wait;
        let mut st = self.lock();
        loop {
            let e = own(&st, app, id)?;
            let left = until.saturating_duration_since(Instant::now());
            if e.ended() || left.is_zero() || st.stopping {
                return Ok(e.task());
            }
            st = self
                .changed
                .wait_timeout(st, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    fn list(&self, app: &str) -> Vec<Task> {
        let mut st = self.lock();
        self.prune(&mut st, app);
        let mut own: Vec<&Entry> = st
            .entries
            .values()
            .filter(|e| e.record.app == app)
            .collect();
        own.sort_by_key(|e| std::cmp::Reverse(e.order));
        own.into_iter().map(Entry::task).collect()
    }

    /// Every app's, newest first: all that haven't ended, and the last that have. Not what was asked or answered: any
    /// program of the user can be the command line.
    fn all(&self) -> Vec<Value> {
        let st = self.lock();
        let mut all: Vec<&Entry> = st.entries.values().collect();
        all.sort_by_key(|e| std::cmp::Reverse((e.record.task.created_at, e.order)));
        let mut ended = 0;
        all.retain(|e| {
            ended += usize::from(e.ended());
            !e.ended() || ended <= ALL_MAX
        });
        let view = |e: &Entry| {
            let (r, t) = (&e.record, &e.record.task);
            json!({
                "id": t.id, "app": r.app, "name": self.name(&r.app), "agent": self.agent_name(&t.agent),
                "state": t.state, "createdAt": t.created_at, "startedAt": r.began, "endedAt": t.ended_at,
                "error": t.error.as_ref().map(|e| e.kind),
            })
        };
        all.into_iter().map(view).collect()
    }

    fn stop_any(&self, id: &str) -> Result<Value, Failure> {
        let app = self.lock().entries.get(id).map(|e| e.record.app.clone());
        self.cancel(&app.ok_or_else(not_found)?, id)?;
        Ok(json!({}))
    }

    fn used(&self) -> Vec<Value> {
        let view = |r: usage::Row| {
            json!({
                "at": r.at, "app": r.app, "name": self.name(&r.app), "agent": self.agent_name(&r.agent),
                "tasks": r.tasks, "ms": r.ms,
            })
        };
        self.usage.list(now()).into_iter().map(view).collect()
    }

    /// An app as the user knows it.
    fn name(&self, app: &str) -> String {
        match self.out.app(app) {
            Some((name, _)) => name,
            None => app.strip_prefix("ext:").unwrap_or(app).into(),
        }
    }

    fn agent_name(&self, id: &str) -> String {
        let agent = self.agents.iter().find(|a| a.id() == id);
        agent.map_or(id, |a| a.name()).into()
    }

    /// Drops an app's ended tasks that are too many or too old, but none that one that hasn't ended goes on with.
    fn prune(&self, st: &mut State, app: &str) {
        let open = st.entries.values().filter(|e| !e.ended());
        let needed: HashSet<&String> = open.filter_map(|e| e.continues.as_ref()).collect();
        let mut ended: Vec<_> = st
            .entries
            .values()
            .filter(|e| e.record.app == app && e.ended())
            .collect();
        ended.sort_by_key(|e| std::cmp::Reverse(e.order));
        let old = now().saturating_sub(KEPT_MS);
        let gone = ended
            .iter()
            .enumerate()
            .filter(|(i, e)| *i >= KEPT_MAX || e.record.task.ended_at < Some(old))
            .filter(|(_, e)| !needed.contains(&e.record.task.id));
        let gone: Vec<String> = gone.map(|(_, e)| e.record.task.id.clone()).collect();
        for id in gone {
            st.entries.remove(&id);
            self.store.delete(app, &id);
        }
    }
}

/// Whether an app may add a task that asks this many bytes.
fn room(st: &State, app: &str, asked: usize) -> Result<(), Failure> {
    let open = st
        .entries
        .values()
        .filter(|e| e.record.app == app && !e.ended());
    let (n, all) = open.fold((0, asked), |(n, all), e| (n + 1, all + e.asked));
    if n >= WAITING_MAX || all > WAITING_BYTES {
        return Err(Failure::invalid("too many tasks aren't done yet"));
    }
    Ok(())
}

/// An app's own task. Another app's doesn't exist for it.
fn own<'a>(st: &'a State, app: &str, id: &str) -> Result<&'a Entry, Failure> {
    st.entries
        .get(id)
        .filter(|e| e.record.app == app)
        .ok_or_else(not_found)
}

/// A folder an app names: absolute, there, with its links followed.
fn real_folder(path: &str) -> Result<PathBuf, Failure> {
    let p = Path::new(path);
    if !p.is_absolute() {
        return Err(Failure::invalid("folder: not an absolute path"));
    }
    match p.canonicalize() {
        Ok(real) if real.is_dir() => Ok(claude::plain(&real)),
        _ => Err(Failure::invalid(format!(
            "folder: there is no folder {path}"
        ))),
    }
}

/// A model goes on a command line: nothing that could be an option.
fn check_model(m: &str) -> Result<(), Failure> {
    let ok = |c: char| c.is_ascii_alphanumeric() || "-._:/@[]".contains(c);
    if m.is_empty() || m.len() > 200 || m.starts_with('-') || !m.chars().all(ok) {
        return Err(Failure::invalid("model: not a model name"));
    }
    Ok(())
}

impl Module for Tasks {
    fn methods(&self) -> &'static [Method] {
        METHODS
    }

    fn slow(&self, method: &str) -> bool {
        matches!(
            method,
            "agent.list" | "task.run" | "task.runReadOnly" | "task.get"
        )
    }

    fn call(&self, who: &Caller, method: &str, params: Value) -> Result<Value, Failure> {
        let task = |t: Task| json!({ "task": t });
        if matches!(method, "task.all" | "task.stop" | "task.usage") {
            who.is_cli(method)?;
        }
        match method {
            "task.all" => Ok(json!({ "tasks": self.all() })),
            "task.stop" => self.stop_any(&safe::params::<Get>(params)?.id),
            "task.usage" => Ok(json!({ "usage": self.used() })),
            "agent.list" => Ok(json!({ "agents": self.agents() })),
            "task.run" => {
                let ask: TaskRun = safe::params(params)?;
                if ask.read_only {
                    return Err(Failure::invalid(
                        "readOnly: ask for it with task.runReadOnly, which an older daemon refuses",
                    ));
                }
                self.start(who, ask).map(task)
            }
            "task.runReadOnly" => {
                let mut ask: TaskRun = safe::params(params)?;
                ask.read_only = true;
                self.start(who, ask).map(task)
            }
            "task.get" => {
                let p: Get = safe::params(params)?;
                let wait = Duration::from_millis(p.wait_ms.unwrap_or(0).min(WAIT_MAX_MS));
                self.get(&who.app, &p.id, wait).map(task)
            }
            "task.list" => Ok(json!({ "tasks": self.list(&who.app) })),
            "task.cancel" => self
                .cancel(&who.app, &safe::params::<Get>(params)?.id)
                .map(task),
            _ => Err(Failure::new(ErrorKind::UnknownMethod, method)),
        }
    }

    fn changed(&self, app: &str, now: &[Grant]) {
        let mut st = self.lock();
        for e in st.entries.values_mut() {
            if e.record.app == app && !e.needs.iter().all(|g| now.contains(g)) {
                let why = "its app may not do this any more";
                let why = Failure::new(ErrorKind::Forbidden, why);
                self.end(e, TaskState::Failed, Some(why));
            }
        }
        let st = &mut *st;
        let left = |id: &String| st.entries.get(id).is_some_and(|e| !e.ended());
        st.queue.retain(left);
        self.changed.notify_all();
    }

    fn removed(&self, app: &str) {
        self.loose.removed(app);
        let mut st = self.lock();
        self.usage.removed(app);
        st.turns.remove(app);
        let own = st.entries.iter().filter(|(_, e)| e.record.app == app);
        let ids: HashSet<String> = own.map(|(id, _)| id.clone()).collect();
        for e in ids.iter().filter_map(|id| st.entries.remove(id)) {
            e.run.cancel();
        }
        st.queue.retain(|q| !ids.contains(q));
        self.changed.notify_all();
        // an agent that is still there holds its folder
        let still = |st: &mut State| st.running.keys().any(|id| ids.contains(id));
        drop(
            self.changed
                .wait_timeout_while(st, Duration::from_secs(10), still),
        );
        if let Err(e) = self.store.delete_app(app) {
            self.store
                .log(&format!("the tasks of {app} can't be removed: {e}"));
        }
    }

    fn busy(&self) -> usize {
        self.lock().entries.values().filter(|e| !e.ended()).count()
    }

    fn stop(&self) {
        let mut st = self.lock();
        st.stopping = true;
        st.queue.clear();
        for e in st.entries.values_mut() {
            self.end(e, TaskState::Failed, Some(interrupted()));
        }
        self.changed.notify_all();
    }
}
