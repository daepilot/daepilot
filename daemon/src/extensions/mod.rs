//! Extensions: programs an app installs and the daemon keeps running, also while the app is closed.
//!
//! Protects against: a program the person at the computer didn't agree to (its command and grants are shown whole, and
//! what was agreed to is what runs, whatever its folder says later), or a start at login they weren't told of; an
//! extension with more than its app may do, now or when it was installed; another program saying `hello` for it (a new
//! token at every start, good while it runs); an app using or seeing another app's extensions; what it started staying
//! behind when it is stopped.
//! Doesn't protect against: the extension itself. It is no sandbox: it runs as the user and may do all the user may,
//! its grants only limit what it asks of the daemon. Any program of this user can also change its files, or read its
//! token from its environment.

mod folder;
mod install;
pub mod log;
mod run;
mod tree;

use crate::autostart::{Part, System};
use crate::consent::Noes;
use crate::module::*;
use crate::safe;
use crate::server::{files, lock};
use daepilot_protocol::{ErrorKind, Failure, Grant};
use install::{before, finish, put_back, rename};
use log::Log;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const ANSWER: Duration = Duration::from_secs(60);
/// An extension that emits faster than its app reads is held up while this much is on its way to the app, but not for
/// longer than that: an app that doesn't read at all is dropped by the server.
const ON_ITS_WAY: usize = 4 * 1024 * 1024;
const HELD_UP: Duration = Duration::from_secs(10);
/// How old may be what is said about the start at login.
const GLANCE: Duration = Duration::from_secs(10);
/// Lines of a log, unless its app asks for more or less, and at most.
const LINES: usize = 200;
const LINES_MAX: usize = 10_000;
/// What ran in a daemon that made room for a newer one: a list of names, in `extensions/` until that one starts.
const RAN: &str = ".ran.json";

/// How long things take: shorter in tests.
#[derive(Clone, Copy)]
struct Times {
    hello: Duration,
    /// between two looks at whether it still answers
    look: Duration,
    /// a new version that has run this long is there to stay
    settle: Duration,
    /// the first pause before it is started again; doubled up to 60 of them
    pause: Duration,
    window: Duration,
    /// what one that is about to be ended has to finish
    finish: Duration,
}

/// An installed extension, as the person agreed to it: `extensions/<name>.json`, next to its folder.
#[derive(Clone, Serialize, Deserialize)]
struct Record {
    name: String,
    version: String,
    /// who installed it; empty: the command line
    app: String,
    command: Vec<String>,
    autostart: bool,
    grants: Vec<Grant>,
    /// it said hello once
    #[serde(default = "yes")]
    works: bool,
    /// of its folder
    #[serde(default)]
    hash: String,
    /// the hash of a newer version that failed, so that this one is back
    #[serde(default)]
    refused: String,
    /// it starts when the user logs in, and the daemon with it: the person agreed to that too
    #[serde(default)]
    login: bool,
    /// was stopped by its app or the user, until one of them starts it
    #[serde(default)]
    off: bool,
}

/// Those from before this was kept.
fn yes() -> bool {
    true
}

#[derive(Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Is {
    Stopped,
    Starting,
    Running,
    Failed,
}

enum Msg {
    /// a connection came or went
    Conns,
    Ended(String),
    Stop(Stop),
}

#[derive(Clone, Copy, PartialEq)]
enum Stop {
    /// it is told, and has a moment to finish
    Warned,
    AtOnce,
}

/// Why it ended last, or didn't start. Kept while it runs again.
#[derive(Clone, Serialize)]
struct Trouble {
    at: u64,
    message: String,
}

impl Trouble {
    fn now(message: String) -> Trouble {
        let at = safe::now_ms();
        Trouble { at, message }
    }
}

struct Ext {
    record: Record,
    is: Is,
    error: Option<String>,
    last_error: Option<Trouble>,
    log: Arc<Log>,
    data: PathBuf,
    /// the version before it is still there, until this one has run for `Times::settle`
    trial: bool,
    /// hash of this run's token; None: nothing may say hello
    token: Option<String>,
    /// counts its runs; `greeted` is the one that last said hello
    run: u64,
    greeted: u64,
    /// its connections, the newest last
    conns: Vec<u64>,
    /// the thread that keeps it running
    keeper: Option<(Sender<Msg>, JoinHandle<()>)>,
}

impl Ext {
    fn new(record: Record, log: Arc<Log>, dir: &Path) -> Ext {
        Ext {
            data: data(dir, &record.name),
            trial: before(dir, &record.name).1.exists(),
            record,
            is: Is::Stopped,
            error: None,
            last_error: None,
            log,
            token: None,
            run: 0,
            greeted: 0,
            conns: vec![],
            keeper: None,
        }
    }

    fn tell(&self, msg: Msg) {
        if let Some((keeper, _)) = &self.keeper {
            let _ = keeper.send(msg);
        }
    }
}

#[derive(Default)]
struct State {
    url: String,
    all: BTreeMap<String, Ext>,
    /// apps with an install under way: one at a time, each is a copy on disk and a question to the person
    installing: HashSet<String>,
    /// what ran in the daemon this one took the place of: that goes on, whatever `autostart` says
    ran: Option<Vec<String>>,
    /// those that start by themselves were started
    begun: bool,
    /// is stopped only to start again, in another version or with other grants, and whether it ran
    again: Option<(String, bool)>,
    stopped: bool,
}

/// Where extension `name` keeps what it wants to find again. Its own folder is another one after an update.
fn data(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.data"))
}

/// Extension `name`, if `who` may see it.
fn find<'a>(st: &'a mut State, who: &Caller, name: &str) -> Result<&'a mut Ext, Failure> {
    let ext = st.all.get_mut(name);
    ext.filter(|e| who.kind == Kind::Cli || e.record.app == who.app)
        .ok_or_else(not_found)
}

pub struct Extensions {
    ctx: Ctx,
    me: Weak<Extensions>,
    dir: PathBuf,
    times: Times,
    state: Mutex<State>,
    login: Part,
    /// apps the person didn't let install
    noes: Noes,
    /// the daemon starts when the user logs in: as it was when somebody last looked, which may take a while
    at_login: AtomicBool,
    looked: Mutex<Instant>,
    /// held by whoever starts, stops, puts in place or removes one: one at a time
    ops: Turns,
    /// by app, taken before `ops`: one whose extensions take long to stop holds up mostly itself
    queues: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

/// A lock that is had in the order it was asked for, so nobody who asks again and again keeps others from it.
#[derive(Default)]
struct Turns {
    /// whose turn it is, and the next one's number
    now: Mutex<(u64, u64)>,
    over: Condvar,
}

struct Turn<'a>(&'a Turns);

impl Turns {
    fn take(&self) -> Turn<'_> {
        let mut now = lock(&self.now);
        let mine = now.1;
        now.1 += 1;
        drop(self.over.wait_while(now, |now| now.0 != mine));
        Turn(self)
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        lock(&self.0.now).0 += 1;
        self.0.over.notify_all();
    }
}

fn not_found() -> Failure {
    Failure::new(ErrorKind::NotFound, "no such extension")
}

impl Extensions {
    pub fn new(ctx: Ctx) -> Arc<Extensions> {
        let secs = Duration::from_secs;
        Extensions::with(
            ctx,
            Times {
                hello: secs(30),
                look: secs(5),
                settle: secs(60),
                pause: secs(1),
                window: secs(300),
                finish: secs(3),
            },
            Part::system(),
        )
    }

    fn with(ctx: Ctx, times: Times, login: Option<System>) -> Arc<Extensions> {
        let dir = ctx.home.join("extensions");
        let mut state = State::default();
        put_back(&dir);
        finish(&dir);
        state.ran = safe::read(&dir.join(RAN));
        let _ = std::fs::remove_file(dir.join(RAN));
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let file = entry.file_name().to_string_lossy().into_owned();
            // left by a daemon that ended in the middle
            if file.starts_with('.') {
                let _ = std::fs::remove_dir_all(entry.path());
            } else if let Some(name) = file.strip_suffix(".json").filter(|n| folder::name_ok(n))
                && let Some(r) = safe::read::<Record>(&entry.path())
                    .filter(|r| r.name == name && !r.command.is_empty())
            {
                let log = Arc::new(Log::new(&dir, name));
                state.all.insert(name.into(), Ext::new(r, log, &dir));
            }
        }
        Arc::new_cyclic(|me| Extensions {
            me: me.clone(),
            noes: Noes::default(),
            login: Part::new("extensions", &ctx.home, login),
            at_login: AtomicBool::default(),
            looked: Mutex::new(Instant::now()),
            ctx,
            dir,
            times,
            state: Mutex::new(state),
            ops: Turns::default(),
            queues: Mutex::default(),
        })
    }

    /// The daemon answers on `url`: starts those that start by themselves, or after an update those that ran.
    pub fn started(&self, url: &str) {
        let names: Vec<String> = {
            let mut st = self.lock();
            st.url = url.into();
            let ran = st.ran.take();
            let goes = |r: &&Record| {
                ran.as_ref()
                    .map_or(r.autostart && !r.off, |ran| ran.contains(&r.name))
            };
            let own = st.all.values().map(|e| &e.record).filter(goes);
            own.map(|r| r.name.clone()).collect()
        };
        let _op = self.ops.take();
        // it may have ended before it came to this, or it didn't work then
        self.starts_at_login(None);
        for name in names {
            self.start(&name);
        }
        self.lock().begun = true;
    }

    fn queue(&self, who: &Caller) -> Arc<Mutex<()>> {
        let mut queues = self.queues.lock().unwrap();
        queues.entry(who.app.clone()).or_default().clone()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// What an extension of `app` may have at most, now. None: the app is gone, or may have no extensions any more.
    fn most(&self, app: &str) -> Option<Vec<Grant>> {
        match app {
            "" => Some(vec![Grant::Run, Grant::Folder, Grant::Process]),
            _ => {
                let (_, grants) = self.ctx.out.app(app)?;
                grants.contains(&Grant::Extension).then_some(grants)
            }
        }
    }

    /// What this extension may do now.
    fn may(&self, r: &Record) -> Vec<Grant> {
        let most = self.most(&r.app).unwrap_or_default();
        let both = r.grants.iter().filter(|g| most.contains(g));
        both.copied().collect()
    }

    /// Has the other parts end what extension `name` left running with a grant it has no more. While it is stopped,
    /// with `ops` held.
    fn cut(&self, name: &str) {
        let record = self.lock().all.get(name).map(|e| e.record.clone());
        if let Some(r) = record {
            self.ctx.out.changed(&format!("ext:{name}"), &self.may(&r));
        }
    }

    /// An extension as its app sees it.
    fn view(&self, e: &Ext) -> Value {
        let r = &e.record;
        json!({
            "name": r.name, "version": r.version, "app": r.app, "state": e.is, "error": e.error,
            "lastError": e.last_error, "grants": r.grants, "data": e.data,
            "startsAtLogin": r.login && self.at_login.load(Ordering::SeqCst),
        })
    }

    /// `f` on extension `name`, if `who` may see it.
    fn of<T>(&self, who: &Caller, name: &str, f: impl FnOnce(&mut Ext) -> T) -> Result<T, Failure> {
        find(&mut self.lock(), who, name).map(f)
    }

    /// What it is from now on. Its app hears of a change, in the order they come.
    fn turn(&self, ext: &mut Ext, is: Is, error: Option<String>) {
        if ext.is == is && ext.error == error {
            return;
        }
        (ext.is, ext.error) = (is, error);
        self.tell(ext);
    }

    fn tell(&self, ext: &Ext) {
        self.ctx.out.to_app(
            &ext.record.app,
            Some(Grant::Extension),
            "extension.changed",
            json!({ "extension": self.view(ext) }),
        );
    }

    /// `f` stops extension `name` and starts it again: a call waits for that.
    fn again<T>(&self, name: &str, f: impl FnOnce() -> T) -> T {
        {
            let mut st = self.lock();
            let ran = st.all.get(name).is_some_and(|e| e.is != Is::Stopped);
            st.again = Some((name.into(), ran));
        }
        let done = f();
        self.lock().again = None;
        done
    }

    /// The connection of extension `name`. One that is about to run is waited for.
    fn reach(&self, who: &Caller, name: &str) -> Result<u64, Failure> {
        let until = Instant::now() + ANSWER;
        loop {
            {
                let mut st = self.lock();
                let soon = !st.begun || st.again.as_ref().is_some_and(|(n, _)| n == name);
                let ext = find(&mut st, who, name)?;
                // one may be over without this part knowing yet
                let open = |conn: &&u64| self.ctx.out.is_open(**conn);
                if ext.keeper.is_some()
                    && let Some(conn) = ext.conns.iter().rev().find(open)
                {
                    return Ok(*conn);
                }
                let why = ext
                    .error
                    .as_ref()
                    .map_or(String::new(), |e| format!(": {e}"));
                if !soon && !matches!(ext.is, Is::Starting | Is::Running) {
                    let message = format!("the extension isn't running{why}");
                    return Err(Failure::new(ErrorKind::Unsupported, message));
                }
                if Instant::now() > until {
                    let message = format!("the extension hasn't started yet{why}");
                    return Err(Failure::new(ErrorKind::Timeout, message));
                }
            }
            if !self.ctx.out.is_open(who.conn) {
                return Err(Failure::new(ErrorKind::Interrupted, "nobody waits"));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn record(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.json"))
    }

    /// Keeps whether it is to stay stopped, also after the daemon or the extension is another one.
    fn switch(&self, name: &str, off: bool) -> Result<(), Failure> {
        let mut st = self.lock();
        match st.all.get_mut(name) {
            Some(e) if e.record.off != off => {
                e.record.off = off;
                safe::write(&self.record(name), &e.record)
            }
            _ => Ok(()),
        }
    }

    /// Takes away what extension `name` kept.
    fn clear(&self, name: &str) -> Result<(), Failure> {
        let (data, gone) = (
            data(&self.dir, name),
            self.dir.join(format!(".gone-{}", safe::id())),
        );
        // a link that leads nowhere too
        if data.symlink_metadata().is_ok() {
            rename(&data, &gone)?;
            let _ = std::fs::remove_dir_all(&gone);
        }
        Ok(())
    }

    /// Takes away one that is stopped, with what it had. With `ops` held.
    fn remove(&self, name: &str) -> Result<(), Failure> {
        let place = self.dir.join(name);
        let old = self.dir.join(format!(".gone-{}", safe::id()));
        if place.exists() {
            rename(&place, &old)?;
        }
        if let Err(e) = self.clear(name) {
            let _ = rename(&old, &place);
            return Err(e);
        }
        let _ = std::fs::remove_file(self.record(name));
        self.settle(name);
        if let Some(ext) = self.lock().all.get(name) {
            ext.log.remove();
        }
        // what can't be deleted now goes when the daemon starts next
        let _ = std::fs::remove_dir_all(&old);
        self.lock().all.remove(name);
        self.starts_at_login(None);
        self.ctx.out.forget(&format!("ext:{name}"));
        Ok(())
    }

    fn look_at_login(&self) {
        *self.looked.lock().unwrap() = Instant::now();
        self.at_login.store(self.login.is_on(), Ordering::SeqCst);
    }

    /// The daemon starts when the user logs in as long as there is an extension the person agreed to that for.
    /// `agreed`: just now, for this one. With `ops` held.
    fn starts_at_login(&self, agreed: Option<&str>) {
        let (one, any) = {
            let st = self.lock();
            let one = agreed.and_then(|name| st.all.get(name));
            let one = one.filter(|e| e.record.login);
            // the version before may come back, and the person agreed to it for that one
            let back = |e: &Ext| {
                let last = safe::read::<Record>(&before(&self.dir, &e.record.name).1);
                e.trial && last.is_some_and(|r| r.login)
            };
            let needs = |e: &Ext| (e.record.login || back(e)) && self.most(&e.record.app).is_some();
            (one.map(|e| e.log.clone()), st.all.values().any(needs))
        };
        if let Some(log) = one {
            if let Err(e) = self.login.wants() {
                log.say(&format!("it won't start when the user logs in: {e}"));
            }
        } else if !any && let Err(e) = self.login.leaves() {
            let why = format!("it still starts with the computer: {e}");
            files::log(&self.ctx.home, &why);
        }
        self.look_at_login();
    }

    /// Has it running, or about to, unless its app may have none. With `ops` held.
    fn start(&self, name: &str) {
        let app = {
            let st = self.lock();
            match st.all.get(name) {
                Some(e) if !matches!(e.is, Is::Starting | Is::Running) => e.record.app.clone(),
                _ => return,
            }
        };
        if self.most(&app).is_none() {
            return;
        }
        // a keeper that gave up
        self.halt(name, "", Stop::AtOnce);
        let mut st = self.lock();
        let (Some(me), false) = (self.me.upgrade(), st.stopped) else {
            return;
        };
        let Some(ext) = st.all.get_mut(name) else {
            return;
        };
        let (tx, rx) = channel();
        let (own, to) = (name.to_string(), tx.clone());
        self.turn(ext, Is::Starting, None);
        ext.keeper = Some((tx, std::thread::spawn(move || me.keep(&own, &to, &rx))));
    }

    /// Stops it, and returns once nothing it started is left. With `ops` held. `why` is for its log. Whether it was
    /// running.
    fn halt(&self, name: &str, why: &str, how: Stop) -> bool {
        let keeper = {
            let mut st = self.lock();
            st.all.get_mut(name).and_then(|e| {
                if matches!(e.is, Is::Starting | Is::Running) {
                    e.log.say(why);
                }
                e.keeper.take()
            })
        };
        if let Some((tx, thread)) = keeper {
            let _ = tx.send(Msg::Stop(how));
            let _ = thread.join();
        }
        let mut st = self.lock();
        let Some(ext) = st.all.get_mut(name) else {
            return false;
        };
        let ran = matches!(ext.is, Is::Starting | Is::Running);
        self.turn(ext, Is::Stopped, None);
        ran
    }
}

impl ExtensionGate for Extensions {
    fn hello(&self, name: &str, token: &str) -> Option<Who> {
        let hash = safe::hash(token);
        let record = {
            let mut st = self.lock();
            let ext = st.all.get_mut(name)?;
            if !ext.token.as_ref().is_some_and(|t| safe::same(t, &hash)) {
                return None;
            }
            ext.greeted = ext.run;
            ext.record.clone()
        };
        self.most(&record.app)?;
        Some(Who {
            app: format!("ext:{name}"),
            kind: Kind::Extension(name.into()),
            grants: self.may(&record),
        })
    }
}

#[derive(Deserialize)]
struct Name {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Install {
    path: String,
    #[serde(default)]
    if_changed: bool,
}

#[derive(Deserialize)]
struct Logged {
    name: String,
    lines: Option<usize>,
}

#[derive(Deserialize)]
struct Call {
    name: String,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize)]
struct Emit {
    event: String,
    #[serde(default)]
    params: Value,
}

impl Module for Extensions {
    fn methods(&self) -> &'static [Method] {
        const E: Option<Grant> = Some(Grant::Extension);
        &[
            ("extension.install", E),
            ("extension.remove", E),
            ("extension.list", E),
            ("extension.log", E),
            ("extension.start", E),
            ("extension.stop", E),
            ("extension.call", E),
            ("extension.emit", None),
        ]
    }

    fn slow(&self, method: &str) -> bool {
        !matches!(method, "extension.list" | "extension.emit")
    }

    fn call(&self, who: &Caller, method: &str, params: Value) -> Result<Value, Failure> {
        if method == "extension.emit" {
            let Kind::Extension(name) = &who.kind else {
                return Err(Failure::new(
                    ErrorKind::Forbidden,
                    "only an extension emits",
                ));
            };
            let p: Emit = safe::params(params)?;
            let out = &self.ctx.out;
            let needs = Some(Grant::Extension);
            let until = Instant::now() + HELD_UP;
            let owner = loop {
                let owner = {
                    let st = self.lock();
                    let ext = st.all.get(name).filter(|e| e.conns.contains(&who.conn));
                    ext.map(|e| e.record.app.clone()).ok_or_else(not_found)?
                };
                if out.waiting_app(&owner, needs) < ON_ITS_WAY || Instant::now() > until {
                    break owner;
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            // not to the app's devices: they never hold `extension`
            let event = json!({ "name": name, "event": p.event, "params": p.params });
            out.to_app(&owner, needs, "extension.event", event);
            return Ok(json!({}));
        }
        if !matches!(who.kind, Kind::App | Kind::Cli) {
            return Err(Failure::new(
                ErrorKind::Forbidden,
                "only an app uses extensions",
            ));
        }
        let name = |params| safe::params(params).map(|p: Name| p.name);
        let view = |name: &str| self.of(who, name, |e| json!({ "extension": self.view(e) }));
        match method {
            "extension.install" => {
                let p: Install = safe::params(params)?;
                self.install(who, &p.path, p.if_changed)
            }
            "extension.list" => {
                if self.looked.lock().unwrap().elapsed() > GLANCE {
                    self.look_at_login();
                }
                let st = self.lock();
                let mine = st
                    .all
                    .values()
                    .filter(|e| who.kind == Kind::Cli || e.record.app == who.app);
                Ok(json!({ "extensions": mine.map(|e| self.view(e)).collect::<Vec<_>>() }))
            }
            "extension.log" => {
                let p: Logged = safe::params(params)?;
                view(&p.name)?;
                let max = p.lines.unwrap_or(LINES).min(LINES_MAX);
                Ok(json!({ "lines": log::last(&self.dir, &p.name, max) }))
            }
            "extension.remove" | "extension.start" | "extension.stop" => {
                let name = name(params)?;
                let queue = self.queue(who);
                let _next = queue.lock().unwrap();
                let _op = self.ops.take();
                view(&name)?;
                let by = match who.kind {
                    Kind::Cli => "stopped by the user",
                    _ => "stopped by the app",
                };
                match method {
                    "extension.remove" => {
                        self.halt(&name, "removed", Stop::Warned);
                        return self.remove(&name).map(|()| json!({}));
                    }
                    "extension.start" => {
                        self.switch(&name, false)?;
                        self.start(&name);
                    }
                    _ => {
                        self.switch(&name, true)?;
                        self.halt(&name, by, Stop::Warned);
                    }
                }
                view(&name)
            }
            "extension.call" => {
                let p: Call = safe::params(params)?;
                let conn = self.reach(who, &p.name)?;
                self.ctx.out.request(
                    conn,
                    "extension.invoke",
                    json!({ "app": who.app, "method": p.method, "params": p.params }),
                    ANSWER,
                )
            }
            _ => Err(Failure::new(ErrorKind::UnknownMethod, method)),
        }
    }

    fn makes_room(&self) {
        let st = self.lock();
        // one may be on its way: to its end, or only to another version
        let runs = |name: &str, e: &Ext| match &st.again {
            Some((again, ran)) if again == name => *ran,
            _ => e.is != Is::Stopped && !e.record.off,
        };
        let ran = st.all.iter().filter(|(name, e)| runs(name, e));
        let ran: Vec<&String> = ran.map(|(name, _)| name).collect();
        if !st.all.is_empty() {
            let _ = safe::write(&self.dir.join(RAN), &ran);
        }
    }

    fn came(&self, who: &Caller) {
        let Kind::Extension(name) = &who.kind else {
            return;
        };
        {
            let mut st = self.lock();
            if let Some(ext) = st.all.get_mut(name)
                && ext.token.is_some()
                && ext.greeted == ext.run
            {
                ext.conns.push(who.conn);
                if !ext.record.works {
                    ext.record.works = true;
                    let _ = safe::write(&self.record(name), &ext.record);
                }
                self.turn(ext, Is::Running, None);
                ext.tell(Msg::Conns);
                return;
            }
        }
        // it said hello as its run ended
        self.ctx.out.close(who.conn);
    }

    fn gone(&self, who: &Caller) {
        let mut st = self.lock();
        if let Kind::Extension(name) = &who.kind
            && let Some(ext) = st.all.get_mut(name)
            && ext.conns.contains(&who.conn)
        {
            ext.conns.retain(|c| *c != who.conn);
            if ext.conns.is_empty() {
                self.turn(ext, Is::Starting, None);
            }
            ext.tell(Msg::Conns);
        }
    }

    fn changed(&self, app: &str, _: &[Grant]) {
        // an extension has none of its own; `cut` brings us here with `ops` held
        if app.starts_with("ext:") {
            return;
        }
        let _op = self.ops.take();
        let mine: Vec<(Record, Is)> = {
            let st = self.lock();
            let mine = st.all.values().filter(|e| e.record.app == app);
            mine.map(|e| (e.record.clone(), e.is)).collect()
        };
        let most = self.most(app);
        for (r, is) in mine {
            // its connection still holds the old grants: not a moment longer when one of them is lost
            let how = match most.is_none() || self.may(&r).len() < r.grants.len() {
                true => Stop::AtOnce,
                false => Stop::Warned,
            };
            let why = match most {
                Some(_) => "starts again: what its app may do has changed",
                None => "stopped: its app may have no extensions any more",
            };
            self.again(&r.name, || {
                let ran = self.halt(&r.name, why, how);
                self.cut(&r.name);
                // one that starts by itself didn't while its app might have none
                if ran || is == Is::Stopped && r.autostart && !r.off {
                    self.start(&r.name);
                }
            });
        }
        self.starts_at_login(None);
    }

    fn removed(&self, app: &str) {
        // an extension has none of its own; `Outbox::forget` may bring us here in the middle of `remove`
        if app.starts_with("ext:") {
            return;
        }
        let _op = self.ops.take();
        let names: Vec<String> = self
            .lock()
            .all
            .values()
            .filter(|e| e.record.app == app)
            .map(|e| e.record.name.clone())
            .collect();
        for name in names {
            self.halt(&name, "removed with its app", Stop::AtOnce);
            let _ = self.remove(&name);
        }
    }

    fn stop(&self) {
        {
            let mut st = self.lock();
            // from here on none is started
            st.stopped = true;
            // all at once, also those that others are about to stop; then each is waited for
            st.all
                .values()
                .for_each(|e| e.tell(Msg::Stop(Stop::Warned)));
        }
        let _op = self.ops.take();
        let names: Vec<String> = self.lock().all.keys().cloned().collect();
        for name in names {
            self.halt(&name, "the daemon stops", Stop::Warned);
        }
    }
}

#[cfg(test)]
mod tests;
