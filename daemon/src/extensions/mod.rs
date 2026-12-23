//! Extensions: programs an app installs and the daemon keeps running, also while the app is closed.
//!
//! Protects against: a program the person at the computer didn't agree to (its command and grants are shown whole, and
//! what was agreed to is what runs, whatever its folder says later); an extension with more than its app may do, now or
//! when it was installed; another program saying `hello` for it (a new token at every start, good while it runs); an
//! app using or seeing another app's extensions; what it started staying behind when it is stopped.
//! Doesn't protect against: the extension itself. It is no sandbox: it runs as the user and may do all the user may,
//! its grants only limit what it asks of the daemon. Any program of this user can also change its files, or read its
//! token from its environment. Grants its app loses while it is connected are gone at its next `hello`.

mod folder;
mod tree;

use crate::module::*;
use crate::safe;
use daepilot_protocol::{ErrorKind, Failure, Grant};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const LIMIT: folder::Limit = folder::Limit {
    bytes: 256 * 1024 * 1024,
    files: 50_000,
};
const ANSWER: Duration = Duration::from_secs(60);
/// An extension that emits faster than its app reads is held up while this much is on its way to the app, but not for
/// longer than that: an app that doesn't read at all is dropped by the server.
const ON_ITS_WAY: usize = 4 * 1024 * 1024;
const HELD_UP: Duration = Duration::from_secs(10);
/// This many ends within `Times::window`: it is failed.
const ENDS: usize = 5;
/// What ran in a daemon that made room for a newer one: a list of names, in `extensions/` until that one starts.
const RAN: &str = ".ran.json";
/// The end of what it wrote to stderr, kept to say why it ended.
const TAIL: usize = 600;

/// How long things take: shorter in tests.
#[derive(Clone, Copy)]
struct Times {
    hello: Duration,
    /// the first pause before it is started again; doubled up to 60 of them
    pause: Duration,
    window: Duration,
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
    Stop,
}

struct Ext {
    record: Record,
    is: Is,
    error: Option<String>,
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
    fn new(record: Record) -> Ext {
        Ext {
            record,
            is: Is::Stopped,
            error: None,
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

    fn view(&self) -> Value {
        let Record {
            name,
            version,
            app,
            grants,
            ..
        } = &self.record;
        json!({ "name": name, "version": version, "app": app, "state": self.is, "error": self.error, "grants": grants })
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
    stopped: bool,
}

pub struct Extensions {
    ctx: Ctx,
    me: Weak<Extensions>,
    dir: PathBuf,
    times: Times,
    state: Mutex<State>,
    /// held by whoever starts, stops, puts in place or removes one: one at a time
    ops: Mutex<()>,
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
                pause: secs(1),
                window: secs(300),
            },
        )
    }

    fn with(ctx: Ctx, times: Times) -> Arc<Extensions> {
        let dir = ctx.home.join("extensions");
        let mut state = State::default();
        put_back(&dir);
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
                state.all.insert(name.into(), Ext::new(r));
            }
        }
        Arc::new_cyclic(|me| Extensions {
            ctx,
            me: me.clone(),
            dir,
            times,
            state: Mutex::new(state),
            ops: Mutex::default(),
        })
    }

    /// The daemon answers on `url`: starts those that start by themselves, or after an update those that ran.
    pub fn started(&self, url: &str) {
        let names: Vec<(String, String)> = {
            let mut st = self.lock();
            st.url = url.into();
            let ran = st.ran.take();
            let goes = |r: &&Record| {
                ran.as_ref()
                    .map_or(r.autostart, |ran| ran.contains(&r.name))
            };
            let own = st.all.values().map(|e| &e.record).filter(goes);
            own.map(|r| (r.name.clone(), r.app.clone())).collect()
        };
        let _op = self.ops.lock().unwrap();
        for (name, app) in names {
            // the daemon may have ended while its app was being removed
            if self.most(&app).is_some() {
                self.start(&name);
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// What an extension of `app` may have at most, now. None: the app is gone.
    fn most(&self, app: &str) -> Option<Vec<Grant>> {
        match app {
            "" => Some(vec![Grant::Run, Grant::Folder, Grant::Process]),
            _ => self.ctx.out.app(app).map(|(_, grants)| grants),
        }
    }

    /// `f` on extension `name`, if `who` may see it.
    fn of<T>(&self, who: &Caller, name: &str, f: impl FnOnce(&mut Ext) -> T) -> Result<T, Failure> {
        let mut st = self.lock();
        let ext = st
            .all
            .get_mut(name)
            .filter(|e| who.kind == Kind::Cli || e.record.app == who.app);
        ext.map(f).ok_or_else(not_found)
    }

    fn install(&self, who: &Caller, path: &str) -> Result<Value, Failure> {
        let from = Path::new(path);
        if !from.is_absolute() {
            return Err(Failure::invalid("path is an absolute path"));
        }
        // before copying: whether it is an extension at all
        folder::manifest(from)?;
        if !self.lock().installing.insert(who.app.clone()) {
            let message = "another install of this app isn't done yet";
            return Err(Failure::new(ErrorKind::Exists, message));
        }
        let done = self.copied(who, from);
        self.lock().installing.remove(&who.app);
        done
    }

    /// Copies the folder, and goes on with the copy.
    fn copied(&self, who: &Caller, from: &Path) -> Result<Value, Failure> {
        std::fs::create_dir_all(&self.dir).map_err(Failure::internal)?;
        let new = self.dir.join(format!(".new-{}", safe::id()));
        let done = folder::copy(from, &new, LIMIT).and_then(|()| self.agreed(who, from, &new));
        let _ = std::fs::remove_dir_all(&new);
        done
    }

    /// Asks the person about the copy in `new`, and puts it in place.
    fn agreed(&self, who: &Caller, from: &Path, new: &Path) -> Result<Value, Failure> {
        let m = folder::manifest(new)?;
        let most = self.most(&who.app).unwrap_or_default();
        if let Some(g) = m.grants.iter().find(|g| !who.can(**g) || !most.contains(g)) {
            let message = format!(
                "the app itself doesn't have the grant {}",
                json!(g).as_str().unwrap_or("")
            );
            return Err(Failure::new(ErrorKind::Forbidden, message));
        }
        let taken = || match self.lock().all.get(&m.name) {
            Some(e) if e.record.app != who.app => Err(Failure::new(
                ErrorKind::Exists,
                "another app has an extension of this name",
            )),
            Some(e) => Ok(Some(e.record.version.clone())),
            None => Ok(None),
        };
        let old = taken()?;

        let app = self
            .ctx
            .out
            .app(&who.app)
            .map_or_else(|| "daepilot".into(), |(name, _)| name);
        let korean = self.ctx.consent.korean();
        let old = old.map(|v| safe::visible(&v));
        let text = if korean {
            let change = old
                .map(|v| format!(" (지금 있는 {v} 버전 대신)"))
                .unwrap_or_default();
            format!(
                "확장 {} {}{change} 설치를 허락할까요? 이 프로그램은 앱을 닫아도 뒤에서 돌고, 이 컴퓨터에서 내가 할 수 있는 일은 무엇이든 할 수 있어요.",
                m.name, m.version
            )
        } else {
            let change = old
                .map(|v| format!(" in place of version {v}"))
                .unwrap_or_default();
            format!(
                "It wants to install the extension {} {}{change}. This program runs in the background, also while the app is closed, and can do anything you can do on this computer.",
                m.name, m.version
            )
        };
        let grants: Vec<String> = m
            .grants
            .iter()
            .map(|g| json!(g).as_str().unwrap_or("").into())
            .collect();
        let [command, may, none, place] = if korean {
            ["명령", "권한", "없음", "위치"]
        } else {
            ["Command", "Grants", "none", "From"]
        };
        let detail = format!(
            "{command}: {}\n{may}: {}\n{place}: {}",
            folder::command_line(&m.command),
            if grants.is_empty() {
                none.into()
            } else {
                grants.join(", ")
            },
            safe::visible(&from.display().to_string())
        );
        let still = || !self.lock().stopped && self.ctx.out.is_open(who.conn);
        let yes = self
            .ctx
            .consent
            .ask(&Question { app, text, detail }, &still)
            && still();
        if !yes {
            return Err(self.ctx.consent.denied());
        }

        let _op = self.ops.lock().unwrap();
        // the person took a while: is all of it still so?
        taken()?;
        let most = self
            .most(&who.app)
            .ok_or_else(|| Failure::new(ErrorKind::Forbidden, "the app was removed"))?;
        if m.grants.iter().any(|g| !most.contains(g)) {
            return Err(Failure::new(ErrorKind::Forbidden, "the app lost a grant"));
        }
        let ran = self.halt(&m.name);
        let place = self.dir.join(&m.name);
        let old = aside(&self.dir, &m.name);
        let had = place.exists();
        if had && let Err(e) = rename(&place, &old) {
            if ran {
                self.start(&m.name);
            }
            return Err(e);
        }
        let record = Record {
            name: m.name.clone(),
            version: m.version,
            app: who.app.clone(),
            command: m.command,
            autostart: m.autostart,
            grants: m.grants,
        };
        if let Err(e) =
            rename(new, &place).and_then(|()| safe::write(&self.record(&m.name), &record))
        {
            // back to what was there
            let _ = std::fs::remove_dir_all(&place);
            if had && rename(&old, &place).is_ok() && ran {
                self.start(&m.name);
            }
            return Err(e);
        }
        let _ = std::fs::remove_dir_all(&old);
        let start = record.autostart || ran;
        self.lock().all.insert(m.name.clone(), Ext::new(record));
        if start {
            self.start(&m.name);
        }
        self.of(who, &m.name, |e| json!({ "extension": e.view() }))
    }

    fn record(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.json"))
    }

    /// Stops it and takes away what it had. With `ops` held.
    fn remove(&self, name: &str) -> Result<(), Failure> {
        self.halt(name);
        let place = self.dir.join(name);
        let old = self.dir.join(format!(".gone-{}", safe::id()));
        if place.exists() {
            rename(&place, &old)?;
        }
        let _ = std::fs::remove_file(self.record(name));
        // what can't be deleted now goes when the daemon starts next
        let _ = std::fs::remove_dir_all(&old);
        self.lock().all.remove(name);
        self.ctx.out.forget(&format!("ext:{name}"));
        Ok(())
    }

    /// Has it running, or about to. With `ops` held.
    fn start(&self, name: &str) {
        {
            let st = self.lock();
            match st.all.get(name) {
                Some(e) if !matches!(e.is, Is::Starting | Is::Running) => {}
                _ => return,
            }
        }
        // a keeper that gave up
        self.halt(name);
        let mut st = self.lock();
        let (Some(me), false) = (self.me.upgrade(), st.stopped) else {
            return;
        };
        let Some(ext) = st.all.get_mut(name) else {
            return;
        };
        let (tx, rx) = channel();
        let (own, to) = (name.to_string(), tx.clone());
        ext.is = Is::Starting;
        ext.keeper = Some((tx, std::thread::spawn(move || me.keep(&own, &to, &rx))));
    }

    /// Stops it, and returns once nothing it started is left. With `ops` held. Whether it was running.
    fn halt(&self, name: &str) -> bool {
        let keeper = {
            let mut st = self.lock();
            st.all.get_mut(name).and_then(|e| e.keeper.take())
        };
        if let Some((tx, thread)) = keeper {
            let _ = tx.send(Msg::Stop);
            let _ = thread.join();
        }
        let mut st = self.lock();
        let Some(ext) = st.all.get_mut(name) else {
            return false;
        };
        let ran = matches!(ext.is, Is::Starting | Is::Running);
        (ext.is, ext.error) = (Is::Stopped, None);
        ran
    }

    /// Runs it again and again, until it is stopped or ends too often.
    fn keep(&self, name: &str, to: &Sender<Msg>, rx: &Receiver<Msg>) {
        let mut ends = VecDeque::new();
        let mut pauses = 1;
        loop {
            let began = Instant::now();
            // None: stopped
            let Some(why) = self.once(name, to, rx) else {
                return;
            };
            ends.push_back(Instant::now());
            ends.retain(|at: &Instant| at.elapsed() < self.times.window);
            let failed = ends.len() >= ENDS;
            if let Some(ext) = self.lock().all.get_mut(name) {
                ext.is = if failed { Is::Failed } else { Is::Starting };
                ext.error = Some(why);
            }
            if failed {
                return;
            }
            if began.elapsed() >= self.times.window {
                pauses = 1;
            }
            let until = Instant::now() + self.times.pause * pauses;
            pauses = (pauses * 2).min(60);
            loop {
                match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                    Ok(Msg::Stop) => return,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        }
    }

    /// One run of it, from start to end. Why it ended; None: it was stopped.
    fn once(&self, name: &str, to: &Sender<Msg>, rx: &Receiver<Msg>) -> Option<String> {
        let token = safe::token();
        let (record, url) = {
            let mut st = self.lock();
            let url = st.url.clone();
            let ext = st.all.get_mut(name)?;
            ext.token = Some(safe::hash(&token));
            ext.run += 1;
            ext.is = Is::Starting;
            (ext.record.clone(), url)
        };
        let started = self.spawn(&record, &url, &token, to);
        let mut why = None;
        let mut stopped = false;
        match started {
            Err(e) => why = Some(format!("it can't be started: {e}")),
            Ok(tree) => {
                let mut until = Instant::now() + self.times.hello;
                let mut connected = false;
                loop {
                    // with a connection there's nothing to be late for
                    let msg = if connected {
                        rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
                    } else {
                        rx.recv_timeout(until.saturating_duration_since(Instant::now()))
                    };
                    match msg {
                        Ok(Msg::Conns) => {
                            let now = self
                                .lock()
                                .all
                                .get(name)
                                .is_some_and(|e| !e.conns.is_empty());
                            if connected && !now {
                                until = Instant::now() + self.times.hello;
                            }
                            connected = now;
                        }
                        Ok(Msg::Ended(how)) => {
                            why.get_or_insert(how);
                            break;
                        }
                        Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => {
                            stopped = true;
                            tree.kill();
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            why.get_or_insert("it didn't say hello in time".into());
                            tree.kill();
                            // `Ended` is next; if not, once more
                            until = Instant::now() + Duration::from_secs(1);
                        }
                    }
                }
                let gone = Instant::now() + Duration::from_secs(5);
                while !tree.empty() && Instant::now() < gone {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        let conns = {
            let mut st = self.lock();
            st.all.get_mut(name).map(|e| {
                e.token = None;
                std::mem::take(&mut e.conns)
            })
        };
        for conn in conns.into_iter().flatten() {
            self.ctx.out.close(conn);
        }
        if stopped { None } else { why }
    }

    /// Starts its program. `to` hears when it has ended.
    fn spawn(
        &self,
        r: &Record,
        url: &str,
        token: &str,
        to: &Sender<Msg>,
    ) -> std::io::Result<Arc<tree::Tree>> {
        let place = self.dir.join(&r.name);
        // "node" is looked for in PATH; "bin/tool" is in its folder
        let program = Path::new(&r.command[0]);
        let program = if program.components().count() > 1 {
            place.join(program)
        } else {
            program.into()
        };
        let mut cmd = Command::new(program);
        cmd.args(&r.command[1..])
            .current_dir(&place)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        cmd.env("DAEPILOT_URL", url)
            .env("DAEPILOT_EXTENSION", &r.name)
            .env("DAEPILOT_TOKEN", token);
        if cfg!(unix) {
            cmd.env("PATH", crate::path::path());
        }
        let (mut child, tree) = tree::spawn(&mut cmd)?;
        let tree = Arc::new(tree);
        let (read, done) = channel::<()>();
        let tail: Arc<Mutex<Vec<u8>>> = Arc::default();
        let (mut stderr, last) = (child.stderr.take(), tail.clone());
        std::thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Some(n) = stderr
                .as_mut()
                .and_then(|s| s.read(&mut buf).ok())
                .filter(|n| *n > 0)
            {
                let mut last = last.lock().unwrap();
                last.extend_from_slice(&buf[..n]);
                let over = last.len().saturating_sub(TAIL);
                last.drain(..over);
            }
            drop(read);
        });
        let (own, to) = (tree.clone(), to.clone());
        std::thread::spawn(move || {
            let how = own
                .wait(&mut child)
                .map_or_else(|e| e.to_string(), |s| s.to_string());
            // everything it wrote; not forever: something that got away may hold the pipe
            let _ = done.recv_timeout(Duration::from_secs(1));
            let said = String::from_utf8_lossy(&tail.lock().unwrap())
                .trim()
                .to_string();
            let colon = if said.is_empty() { "" } else { ": " };
            let _ = to.send(Msg::Ended(format!("it ended ({how}){colon}{said}")));
        });
        Ok(tree)
    }
}

/// Where the folder of extension `name` is while another takes its place.
fn aside(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!(".old-{name}.{}", safe::id()))
}

/// Puts back the folders whose replacement never came: the daemon ended in the middle.
fn put_back(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let file = entry.file_name().to_string_lossy().into_owned();
        if let Some((name, _)) = file.strip_prefix(".old-").and_then(|f| f.split_once('.'))
            && folder::name_ok(name)
            && !dir.join(name).exists()
        {
            let _ = std::fs::rename(entry.path(), dir.join(name));
        }
    }
}

/// Renames a folder. Windows refuses for a moment after a program in it has ended.
fn rename(from: &Path, to: &Path) -> Result<(), Failure> {
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if Instant::now() > until => {
                return Err(Failure::internal(format!(
                    "{} can't be moved: {e}",
                    from.display()
                )));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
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
        let most = self.most(&record.app)?;
        let grants = record
            .grants
            .into_iter()
            .filter(|g| most.contains(g))
            .collect();
        Some(Who {
            app: format!("ext:{name}"),
            kind: Kind::Extension(name.into()),
            grants,
        })
    }
}

#[derive(Deserialize)]
struct Name {
    name: String,
}

#[derive(Deserialize)]
struct Install {
    path: String,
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
            let p: Emit = serde_json::from_value(params).map_err(Failure::invalid)?;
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
        let name = |params| {
            serde_json::from_value(params)
                .map(|p: Name| p.name)
                .map_err(Failure::invalid)
        };
        let view = |name: &str| self.of(who, name, |e| json!({ "extension": e.view() }));
        match method {
            "extension.install" => {
                let p: Install = serde_json::from_value(params).map_err(Failure::invalid)?;
                self.install(who, &p.path)
            }
            "extension.list" => {
                let st = self.lock();
                let mine = st
                    .all
                    .values()
                    .filter(|e| who.kind == Kind::Cli || e.record.app == who.app);
                Ok(json!({ "extensions": mine.map(Ext::view).collect::<Vec<_>>() }))
            }
            "extension.remove" | "extension.start" | "extension.stop" => {
                let name = name(params)?;
                let _op = self.ops.lock().unwrap();
                view(&name)?;
                match method {
                    "extension.remove" => return self.remove(&name).map(|()| json!({})),
                    "extension.start" => self.start(&name),
                    _ => _ = self.halt(&name),
                }
                view(&name)
            }
            "extension.call" => {
                let p: Call = serde_json::from_value(params).map_err(Failure::invalid)?;
                let conn = self.of(who, &p.name, |e| e.conns.last().copied())?;
                let conn = conn.ok_or_else(|| {
                    Failure::new(ErrorKind::Unsupported, "the extension isn't running")
                })?;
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
        let ran = st.all.iter().filter(|(_, e)| e.is != Is::Stopped);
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
                (ext.is, ext.error) = (Is::Running, None);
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
                ext.is = Is::Starting;
            }
            ext.tell(Msg::Conns);
        }
    }

    fn changed(&self, app: &str) {
        let _op = self.ops.lock().unwrap();
        let names: Vec<String> = self
            .lock()
            .all
            .values()
            .filter(|e| e.record.app == app)
            .map(|e| e.record.name.clone())
            .collect();
        for name in names {
            // its connection still holds the old grants
            if self.halt(&name) {
                self.start(&name);
            }
        }
    }

    fn removed(&self, app: &str) {
        // an extension has none of its own; `Outbox::forget` may bring us here in the middle of `remove`
        if app.starts_with("ext:") {
            return;
        }
        let _op = self.ops.lock().unwrap();
        let names: Vec<String> = self
            .lock()
            .all
            .values()
            .filter(|e| e.record.app == app)
            .map(|e| e.record.name.clone())
            .collect();
        for name in names {
            let _ = self.remove(&name);
        }
    }

    fn stop(&self) {
        self.lock().stopped = true;
        let _op = self.ops.lock().unwrap();
        let names: Vec<String> = {
            let st = self.lock();
            // all at once, then each is waited for
            st.all.values().for_each(|e| e.tell(Msg::Stop));
            st.all.keys().cloned().collect()
        };
        for name in names {
            self.halt(&name);
        }
    }
}

#[cfg(test)]
mod tests;
