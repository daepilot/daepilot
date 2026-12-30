//! `process.*`: terminals and piped processes of the apps. See docs/protocol.md.

mod input;
mod proc;
mod spawn;
#[cfg(test)]
mod tests;
mod tree;

#[cfg(windows)]
pub use tree::interrupt;

use crate::module::{Caller, Ctx, Method, Module};
use crate::safe;
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use daepilot_protocol::{End, ErrorKind, Failure, Grant, Process, ProcessStart, Terminal};
use proc::{Proc, Times};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::Duration;

/// How long a process that is asked to end may take, unless the app says, and the most it may say.
const STOP_WAIT: u64 = 5_000;
const STOP_WAIT_MAX: u64 = 60_000;
/// How long a killed tree may take to be gone.
const KILL_MAX: Duration = Duration::from_secs(5);
/// How long the daemon waits, when it stops, for the apps to hear how their processes ended.
const TELL_MAX: Duration = Duration::from_secs(1);
/// What an app's ended processes may hold together: the oldest go first.
const ENDED_MAX: usize = 64 * 1024 * 1024;

type Key = (String, String);

#[derive(Default)]
struct Table {
    /// by app and name
    all: BTreeMap<Key, Arc<Proc>>,
    /// names whose process is being started
    starting: BTreeSet<Key>,
    stopping: bool,
}

pub struct Processes {
    me: Weak<Processes>,
    ctx: Ctx,
    times: Times,
    table: Mutex<Table>,
}

#[derive(Deserialize)]
struct Name {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stop {
    name: String,
    wait_ms: Option<u64>,
}

#[derive(Deserialize)]
struct Open {
    name: String,
    from: Option<Vec<u64>>,
}

#[derive(Deserialize)]
struct Write {
    name: String,
    b64: String,
}

#[derive(Deserialize)]
struct Resize {
    name: String,
    #[serde(flatten)]
    size: Terminal,
}

fn kill(proc: &Proc) -> Result<(), Failure> {
    if proc.kill(End::Killed, KILL_MAX) {
        return Ok(());
    }
    let name = &proc.name;
    Err(Failure::internal(format!(
        "{name} was killed but hasn't ended yet"
    )))
}

impl Processes {
    pub fn new(ctx: Ctx) -> Arc<Processes> {
        Processes::with(ctx, Times::default())
    }

    fn with(ctx: Ctx, times: Times) -> Arc<Processes> {
        Arc::new_cyclic(|me| Processes {
            me: me.clone(),
            ctx,
            times,
            table: Mutex::default(),
        })
    }

    /// An app only ever finds its own.
    fn find(&self, who: &Caller, name: &str) -> Result<Arc<Proc>, Failure> {
        let key = (who.app.clone(), name.to_string());
        let found = self.table.lock().unwrap().all.get(&key).cloned();
        found.ok_or_else(|| Failure::new(ErrorKind::NotFound, format!("no process called {name}")))
    }

    fn of(&self, app: &str) -> Vec<Arc<Proc>> {
        self.table
            .lock()
            .unwrap()
            .all
            .values()
            .filter(|p| p.app == app)
            .cloned()
            .collect()
    }

    fn start(&self, who: &Caller, req: ProcessStart) -> Result<Process, Failure> {
        if req.name.is_empty() {
            return Err(Failure::invalid("name is empty"));
        }
        let key = (who.app.clone(), req.name.clone());
        {
            let mut t = self.table.lock().unwrap();
            self.ctx.out.still(who, Grant::Process)?;
            if t.stopping {
                return Err(Failure::new(ErrorKind::Draining, "the daemon is stopping"));
            }
            if t.all.get(&key).is_some_and(|p| p.running()) || !t.starting.insert(key.clone()) {
                return Err(Failure::new(
                    ErrorKind::Exists,
                    format!("{} is already running", req.name),
                ));
            }
        }
        let started = Proc::start(&who.app, &req, who.conn);
        let mut t = self.table.lock().unwrap();
        // gone when the app was removed or the daemon began to stop meanwhile
        let wanted = t.starting.remove(&key);
        let proc = started?;
        if !wanted {
            proc.end_tree(End::Killed);
            return Err(Failure::new(
                ErrorKind::Draining,
                "the app or the daemon is stopping",
            ));
        }
        if let Some(before) = t.all.insert(key, proc.clone()) {
            before.forget();
        }
        drop(t);
        proc.changed(&*self.ctx.out);
        self.trim(&who.app);
        let (p, out, times, me) = (
            proc.clone(),
            self.ctx.out.clone(),
            self.times,
            self.me.clone(),
        );
        thread::spawn(move || {
            let ended = || {
                if let Some(all) = me.upgrade() {
                    all.trim(&p.app);
                }
            };
            if p.pump(&*out, times, ended)
                && let Some(all) = me.upgrade()
            {
                all.forget(&p);
            }
        });
        Ok(proc.info())
    }

    /// How many run, by app. Not their names: any program of the user can be the command line.
    fn count(&self) -> BTreeMap<String, usize> {
        let mut n = BTreeMap::new();
        for p in self.table.lock().unwrap().all.values() {
            if p.running() {
                *n.entry(p.app.clone()).or_default() += 1;
            }
        }
        n
    }

    /// Forgets an app's oldest ended processes while they hold too much.
    fn trim(&self, app: &str) {
        let all = self.of(app);
        let mut ended: Vec<_> = all.iter().filter_map(|p| Some((p.ended()?, p))).collect();
        ended.sort_by_key(|((at, _), _)| std::cmp::Reverse(*at));
        let mut held = 0;
        for ((_, holds), p) in ended {
            held += holds;
            if held > ENDED_MAX {
                self.forget(p);
            }
        }
    }

    /// Takes `proc` off the list, unless its name has another process by now.
    fn forget(&self, proc: &Arc<Proc>) {
        let key = (proc.app.clone(), proc.name.clone());
        let mut t = self.table.lock().unwrap();
        if t.all.get(&key).is_some_and(|p| Arc::ptr_eq(p, proc)) {
            t.all.remove(&key);
        }
        drop(t);
        proc.forget();
    }
}

const GRANT: Option<Grant> = Some(Grant::Process);

impl Module for Processes {
    fn methods(&self) -> &'static [Method] {
        &[
            ("process.start", GRANT),
            ("process.open", GRANT),
            ("process.detach", GRANT),
            ("process.get", GRANT),
            ("process.list", GRANT),
            ("process.write", GRANT),
            ("process.resize", GRANT),
            ("process.closeInput", GRANT),
            ("process.stop", GRANT),
            ("process.kill", GRANT),
            ("process.forget", GRANT),
            // for the user, over all apps
            ("process.count", None),
        ]
    }

    /// `start` isn't, so that a write sent right after it finds the process.
    fn slow(&self, method: &str) -> bool {
        matches!(method, "process.stop" | "process.kill")
    }

    fn call(&self, who: &Caller, method: &str, params: Value) -> Result<Value, Failure> {
        if method == "process.count" {
            who.is_cli(method)?;
            return Ok(json!({ "running": self.count() }));
        }
        // which run of that name is meant, if the app says
        let id = params["id"].as_str().map(String::from);
        let find = |name: &str| {
            let proc = self.find(who, name)?;
            match &id {
                Some(id) if *id != proc.id => Err(Failure::new(
                    ErrorKind::NotFound,
                    format!("{name} is another process by now"),
                )),
                _ => Ok(proc),
            }
        };
        let named = |params| safe::params::<Name>(params).and_then(|n| find(&n.name));
        match method {
            "process.start" => {
                return Ok(json!({ "process": self.start(who, safe::params(params)?)? }));
            }
            "process.open" => {
                let open: Open = safe::params(params)?;
                let proc = find(&open.name)?;
                proc.attach(who.conn, &open.from.unwrap_or_default())?;
                return Ok(json!({ "process": proc.info() }));
            }
            "process.get" => return Ok(json!({ "process": named(params)?.info() })),
            "process.list" => {
                let all: Vec<Process> = self.of(&who.app).iter().map(|p| p.info()).collect();
                return Ok(json!({ "processes": all }));
            }
            "process.detach" => named(params)?.detach(who.conn),
            "process.write" => {
                let write: Write = safe::params(params)?;
                let data = B64.decode(&write.b64).map_err(Failure::invalid)?;
                find(&write.name)?.write(data)?;
            }
            "process.resize" => {
                let resize: Resize = safe::params(params)?;
                let proc = find(&resize.name)?;
                if proc.resize(resize.size)? {
                    proc.changed(&*self.ctx.out);
                }
            }
            "process.closeInput" => named(params)?.close_input()?,
            "process.stop" => {
                let stop: Stop = safe::params(params)?;
                let wait = stop.wait_ms.unwrap_or(STOP_WAIT).min(STOP_WAIT_MAX);
                let proc = find(&stop.name)?;
                if !proc.stop(Duration::from_millis(wait)) {
                    kill(&proc)?;
                }
                return Ok(json!({ "process": proc.info() }));
            }
            "process.kill" => kill(&*named(params)?)?,
            "process.forget" => {
                let proc = named(params)?;
                if proc.running() {
                    return Err(Failure::invalid(format!("{} is still running", proc.name)));
                }
                self.forget(&proc);
            }
            _ => return Err(Failure::new(ErrorKind::UnknownMethod, method)),
        }
        Ok(json!({}))
    }

    fn answered(&self, who: &Caller, method: &str, result: &Value) {
        if !matches!(method, "process.start" | "process.open") {
            return;
        }
        let process = &result["process"];
        if let Ok(proc) = self.find(who, process["name"].as_str().unwrap_or_default())
            && process["id"] == *proc.id
        {
            proc.go_live(who.conn);
        }
    }

    fn gone(&self, who: &Caller) {
        for p in self.of(&who.app) {
            p.lost(who.conn);
        }
    }

    fn changed(&self, app: &str, now: &[Grant]) {
        if !now.contains(&Grant::Process) {
            self.removed(app);
        }
    }

    fn removed(&self, app: &str) {
        self.table
            .lock()
            .unwrap()
            .starting
            .retain(|(a, _)| a != app);
        for p in self.of(app) {
            p.end_tree(End::Killed);
            self.forget(&p);
        }
    }

    fn busy(&self) -> usize {
        let t = self.table.lock().unwrap();
        t.all.values().filter(|p| p.running()).count() + t.starting.len()
    }

    fn stop(&self) {
        let all = {
            let mut t = self.table.lock().unwrap();
            t.stopping = true;
            t.starting.clear();
            std::mem::take(&mut t.all)
        };
        thread::scope(|s| {
            for p in all.values() {
                s.spawn(|| {
                    p.kill(End::Daemon, KILL_MAX);
                    p.forget();
                    p.told(TELL_MAX);
                });
            }
        });
    }
}
