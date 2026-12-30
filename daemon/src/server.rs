//! The running daemon: its life from `serve` to the end. `server/rpc.rs` speaks with the connections, `server/hub.rs`
//! sends to them.
//!
//! No lock is held while something is sent, asked of the user or handed to a module.

pub mod apps;
mod dashboard;
pub mod files;
pub mod hub;
pub mod line;
mod questions;
mod rpc;
pub mod ws;

use crate::consent::Noes;
use crate::module::{Accept, Consent, Ctx, DeviceGate, ExtensionGate, Kind, Module, Opens, Way};
use crate::safe;
use daepilot_protocol::{ErrorKind, Failure, Grant, PROTOCOL};
use files::Info;
use hub::Hub;
use line::Line;
use std::collections::HashMap;
use std::fs::File;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use ws::Serves;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// A panic elsewhere doesn't take the daemon's own state with it.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// for the handshake, and one write to a connection
    pub write: Duration,
    /// a connection says `hello` within this
    pub hello: Duration,
    pub ping: Duration,
    /// a connection from the network is heard within this
    pub silent: Duration,
    /// bytes that may wait for one connection
    pub queue: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            write: Duration::from_secs(10),
            hello: Duration::from_secs(30),
            ping: Duration::from_secs(30),
            silent: Duration::from_secs(90),
            queue: 64 * 1024 * 1024,
        }
    }
}

/// Called with the daemon's address once it listens.
pub type Started = Box<dyn FnOnce(&str) + Send>;

/// The parts of the daemon behind the server.
#[derive(Default)]
pub struct Modules {
    /// in the order they were made; they stop in reverse
    pub all: Vec<Arc<dyn Module>>,
    pub extensions: Option<Arc<dyn ExtensionGate>>,
    pub devices: Option<Arc<dyn DeviceGate>>,
    pub started: Vec<Started>,
}

pub type Build = Box<dyn FnOnce(Ctx, Accept) -> Modules>;

pub struct Options {
    pub consent: Arc<dyn Consent>,
    pub modules: Build,
    pub limits: Limits,
}

#[derive(Debug)]
pub enum Refused {
    /// another daemon serves this home
    Running,
    Failed(String),
}

impl From<std::io::Error> for Refused {
    fn from(e: std::io::Error) -> Refused {
        Refused::Failed(e.to_string())
    }
}

/// What a method needs, and which module has it. None: the server itself.
type Route = (Option<Grant>, Option<usize>);

pub(crate) struct Server {
    home: PathBuf,
    info: Info,
    token: String,
    hub: Arc<Hub>,
    consent: Arc<dyn Consent>,
    modules: Vec<Arc<dyn Module>>,
    routes: HashMap<&'static str, Route>,
    extensions: Option<Arc<dyn ExtensionGate>>,
    devices: Option<Arc<dyn DeviceGate>>,
    limits: Limits,
    dashboard: dashboard::Dashboard,
    /// no new work
    draining: AtomicBool,
    /// new work being handed over right now
    starting: AtomicUsize,
    /// calls of `rpc::NOT_TWICE` at work
    once: AtomicUsize,
    /// about apps
    questions: questions::Questions,
    /// connections that haven't said `hello`, by `Way`
    strangers: [AtomicUsize; 4],
    /// programs the user didn't let register
    noes: Noes,
    /// refusals of strangers from the network that were logged, and since when
    refusals: Mutex<(Instant, usize)>,
    /// `daemon.stop` was called: stops once it's answered
    stop_asked: AtomicBool,
    /// the same with `whenIdle`: no new work from then on
    drain_asked: AtomicBool,
    /// the same with `restart`: a newer daemon is to take this one's place
    restart_asked: AtomicBool,
    /// a thread waits for the daemon to be idle
    watched: AtomicBool,
    stop: Mutex<bool>,
    stopped: Condvar,
}

/// A call on its way to a module: a daemon waiting to be idle sees it.
pub(crate) struct Counted<'a>(&'a AtomicUsize);

impl Counted<'_> {
    fn new(n: &AtomicUsize) -> Counted<'_> {
        n.fetch_add(1, Ordering::SeqCst);
        Counted(n)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Server {
    fn busy(&self) -> usize {
        self.modules.iter().map(|m| m.busy()).sum()
    }

    /// Counted before `draining` is looked at, so work is either refused or seen by `stop_when_idle`.
    fn start_work(&self) -> Result<Counted<'_>, Failure> {
        let s = Counted::new(&self.starting);
        if self.draining.load(Ordering::SeqCst) {
            return Err(Failure::new(
                ErrorKind::Draining,
                "the daemon is about to stop",
            ));
        }
        Ok(s)
    }

    fn stopping(&self) -> bool {
        *lock(&self.stop)
    }

    /// One may still be halfway in, from just before.
    fn closes_to_devices(&self) -> bool {
        self.stopping() || self.devices.as_ref().is_some_and(|g| g.off())
    }

    fn stop_now(&self) {
        // before anybody is turned away. Its answer is of no use: a full disk doesn't keep the daemon running
        if self.goodbye() == daepilot_protocol::CLOSE_STOPPED {
            let _ = safe::create(&files::stopped_file(&self.home));
        }
        self.draining.store(true, Ordering::SeqCst);
        *lock(&self.stop) = true;
        self.stopped.notify_all();
    }

    /// `restart`: until nothing runs the daemon goes on as before, new work included. That may take hours.
    fn stop_when_idle(&self, restart: bool) {
        if restart {
            self.restart_asked.store(true, Ordering::SeqCst);
        } else {
            self.drain_asked.store(true, Ordering::SeqCst);
            self.draining.store(true, Ordering::SeqCst);
        }
    }

    /// Does what `stop_when_idle` was told, once who asked has its answer: an idle daemon is gone at once.
    fn watch(self: &Arc<Self>) {
        if self.watched.swap(true, Ordering::SeqCst) {
            return;
        }
        files::log(&self.home, "stops when idle");
        let s = self.clone();
        spawn(move || {
            while !s.stopping() {
                if s.idle() {
                    // nothing new begins while it's looked at once more
                    s.draining.store(true, Ordering::SeqCst);
                    if s.idle() {
                        // at once: who asks for something while the parts stop is served by the next daemon
                        if s.makes_room() {
                            s.send_on();
                        }
                        return s.stop_now();
                    }
                }
                let drains = s.drain_asked.load(Ordering::SeqCst);
                s.draining.store(drains, Ordering::SeqCst);
                s.rest(Duration::from_millis(200));
            }
        });
    }

    /// Everybody to the next daemon. Extensions stay: they are told before their part ends them.
    fn send_on(&self) {
        let stays = |c: &Arc<hub::Conn>| {
            let who = c.caller();
            who.is_some_and(|w| matches!(w.kind, Kind::Extension(_)))
        };
        for c in self.hub.all().iter().filter(|c| !stays(c)) {
            c.close(self.goodbye());
        }
    }

    fn idle(&self) -> bool {
        let asking = || {
            let all = self.hub.all();
            self.once.load(Ordering::SeqCst) > 0
                || all.iter().any(|c| c.asking.load(Ordering::SeqCst))
        };
        self.starting.load(Ordering::SeqCst) == 0
            && self.busy() == 0
            // neither a question on the screen nor a call that can't be made again is cut off for an update
            && (self.drain_asked.load(Ordering::SeqCst) || !asking())
    }

    /// It stops only for a newer one: nobody asked for no daemon.
    fn makes_room(&self) -> bool {
        self.restart_asked.load(Ordering::SeqCst)
            && !self.stop_asked.load(Ordering::SeqCst)
            && !self.drain_asked.load(Ordering::SeqCst)
    }

    /// What connections are closed with when the daemon stops.
    fn goodbye(&self) -> u16 {
        if self.makes_room() {
            1012
        } else if self.stop_asked.load(Ordering::SeqCst) || self.drain_asked.load(Ordering::SeqCst)
        {
            daepilot_protocol::CLOSE_STOPPED
        } else {
            1001
        }
    }

    /// Sleeps, or less when the daemon stops.
    fn rest(&self, max: Duration) {
        let g = lock(&self.stop);
        drop(self.stopped.wait_timeout_while(g, max, |stop| !*stop));
    }

    /// Writes `daemon.json` and the token where they are missing or someone else's: without them nobody finds this
    /// daemon, and its lock keeps others out.
    fn keep_files(&self) -> std::io::Result<()> {
        if files::read_token(&self.home).as_deref() != Some(&self.token) {
            safe::write_bytes(&files::token_file(&self.home), self.token.as_bytes())?;
        }
        if files::read_info(&self.home).as_ref() != Some(&self.info) {
            let text = serde_json::to_vec_pretty(&self.info)?;
            safe::write_bytes(&files::info_file(&self.home), &text)?;
        }
        Ok(())
    }

    /// Until the daemon stops: pings, connections that say nothing, its files.
    fn tend(&self) {
        let (mut pinged, mut kept) = (Instant::now(), Instant::now());
        let tick = Duration::from_secs(1)
            .min(self.limits.hello / 4)
            .min(self.limits.ping / 4);
        while !self.stopping() {
            for c in self.hub.all() {
                let quiet = c.caller().is_none()
                    && !c.asking.load(Ordering::SeqCst)
                    && lock(&c.since).elapsed() > self.limits.hello;
                if quiet || (c.network && lock(&c.heard).elapsed() > self.limits.silent) {
                    c.close(1008);
                }
            }
            if pinged.elapsed() >= self.limits.ping {
                pinged = Instant::now();
                let ping = Arc::new(ws::ping());
                for c in self.hub.all() {
                    c.unanswered.fetch_add(1, Ordering::SeqCst);
                    c.push(ping.clone());
                }
            }
            if kept.elapsed() >= Duration::from_secs(2) {
                kept = Instant::now();
                if let Err(e) = self.keep_files() {
                    files::log(&self.home, &format!("daemon.json can't be written: {e}"));
                }
            }
            self.rest(tick);
        }
    }
}

/// `/v1` and nothing else, on a socket just accepted.
pub fn plain(socket: TcpStream) -> Opens {
    Box::new(move |max| {
        let line = Line::new(socket, max)?;
        let (_, rest) = ws::accept(&line, Serves::Plain)?;
        line.unread(rest);
        line.until(None);
        Ok(Box::new(line))
    })
}

/// A thread that isn't waited for. One that can't be started is lost, not the daemon.
fn spawn(f: impl FnOnce() + Send + 'static) -> bool {
    thread::Builder::new().spawn(f).is_ok()
}

/// A daemon serving in this process. Dropping it stops it.
pub struct Daemon {
    server: Arc<Server>,
    accept: Option<JoinHandle<()>>,
    tend: Option<JoinHandle<()>>,
    lock: Option<File>,
}

/// Starts serving `home`: `daemon.json` is there once this returns.
pub fn serve(home: &Path, options: Options) -> Result<Daemon, Refused> {
    safe::create_dir(home)?;
    let stopped = files::stopped_file(home);
    let when = || std::fs::metadata(&stopped).and_then(|m| m.modified()).ok();
    let before = when();
    let held = files::take_lock(home)?.ok_or(Refused::Running)?;
    // two were started, and this one waited while the other was stopped: that was meant for both
    if when().is_some_and(|now| Some(now) != before) {
        return Err(Refused::Failed("daepilot was just stopped".into()));
    }
    let _ = std::fs::remove_file(&stopped);
    #[cfg(unix)]
    if crate::unix::tidy(&files::lock_file(home)).unwrap_or(false) {
        files::log(
            home,
            "ended what the daemon before this one left when it crashed",
        );
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let info = Info {
        pid: std::process::id(),
        port: listener.local_addr()?.port(),
        version: VERSION.into(),
        protocol: PROTOCOL,
        started_at: safe::now_ms(),
    };
    let url = format!("ws://127.0.0.1:{}/v1", info.port);
    let hub = Arc::new(Hub::new(home.into(), options.limits));
    let mut started = vec![];
    let server = Arc::new_cyclic(|me: &Weak<Server>| {
        let me = me.clone();
        let accept: Accept = Arc::new(move |way, opens| {
            if let Some(server) = me.upgrade() {
                spawn(move || rpc::speak(&server, opens, way));
            }
        });
        let ctx = Ctx {
            home: home.into(),
            out: hub.clone(),
            consent: options.consent.clone(),
        };
        let modules = (options.modules)(ctx, accept);
        started = modules.started;
        let mut routes = HashMap::from(rpc::OWN.map(|m| (m, (None, None))));
        for (i, m) in modules.all.iter().enumerate() {
            for (method, needs) in m.methods() {
                let twice = routes.insert(method, (*needs, Some(i))).is_some();
                assert!(!twice, "two parts have the method {method}");
            }
        }
        Server {
            home: home.into(),
            info,
            token: safe::token(),
            hub: hub.clone(),
            consent: options.consent,
            modules: modules.all,
            routes,
            extensions: modules.extensions,
            devices: modules.devices,
            limits: options.limits,
            dashboard: Default::default(),
            draining: AtomicBool::new(false),
            starting: AtomicUsize::new(0),
            once: AtomicUsize::new(0),
            questions: Default::default(),
            strangers: Default::default(),
            noes: Noes::default(),
            refusals: Mutex::new((Instant::now(), 0)),
            stop_asked: AtomicBool::new(false),
            drain_asked: AtomicBool::new(false),
            restart_asked: AtomicBool::new(false),
            watched: AtomicBool::new(false),
            stop: Mutex::new(false),
            stopped: Condvar::new(),
        }
    });
    hub.serves(&server.modules);
    let s = server.clone();
    let accept = thread::Builder::new().spawn(move || {
        for conn in listener.incoming() {
            if s.stopping() {
                break;
            }
            match conn {
                Ok(c) => {
                    let s = s.clone();
                    spawn(move || rpc::speak(&s, plain(c), Way::Here));
                }
                // out of handles: they come back
                Err(_) => thread::sleep(Duration::from_millis(50)),
            }
        }
    })?;
    // from here on dropping `daemon` cleans up
    let mut daemon = Daemon {
        server: server.clone(),
        accept: Some(accept),
        tend: None,
        lock: Some(held),
    };
    server.keep_files()?;
    let s = server.clone();
    daemon.tend = Some(thread::Builder::new().spawn(move || s.tend())?);
    files::log(
        home,
        &format!(
            "started: pid {}, port {}, version {VERSION}",
            server.info.pid, server.info.port
        ),
    );
    for f in started {
        f(&url);
    }
    Ok(daemon)
}

impl Daemon {
    pub fn info(&self) -> &Info {
        &self.server.info
    }

    /// Makes `wait` return.
    pub fn stopper(&self) -> impl Fn() + Send + 'static {
        let s = self.server.clone();
        move || s.stop_now()
    }

    /// Serves until someone asks the daemon to stop. True: a newer one is to take its place.
    pub fn wait(self) -> bool {
        let s = &self.server;
        drop(s.stopped.wait_while(lock(&s.stop), |stop| !*stop));
        s.makes_room()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let s = &self.server;
        s.stop_now();
        // wakes the accept loop
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, s.info.port));
        for t in [self.accept.take(), self.tend.take()].into_iter().flatten() {
            let _ = t.join();
        }
        let until = Instant::now() + Duration::from_secs(2);
        while s.starting.load(Ordering::SeqCst) > 0 && Instant::now() < until {
            thread::sleep(Duration::from_millis(5));
        }
        // a part that hangs doesn't keep the daemon here
        let (modules, room) = (s.modules.clone(), s.makes_room());
        let (done, wait) = std::sync::mpsc::channel();
        spawn(move || {
            if room {
                modules.iter().for_each(|m| m.makes_room());
            }
            for m in modules.iter().rev() {
                m.stop();
            }
            let _ = done.send(());
        });
        if wait.recv_timeout(Duration::from_secs(10)).is_err() {
            files::log(&s.home, "a part of the daemon didn't stop in time");
        }
        s.hub.close_all(s.goodbye(), Duration::from_secs(1));
        if files::read_info(&s.home).as_ref() == Some(&s.info) {
            let _ = std::fs::remove_file(files::info_file(&s.home));
        }
        files::log(&s.home, "stopped");
        if let Some(l) = self.lock.take() {
            // on unix a process forked this very moment has a copy that would keep it locked
            let _ = l.unlock();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A temporary home, removed at the end.
    pub(crate) struct Home(pub PathBuf);

    impl Home {
        pub(crate) fn new() -> Home {
            let dir = std::env::temp_dir().join(format!("daepilot-unit-{}", safe::id()));
            safe::create_dir(&dir).unwrap();
            Home(dir)
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
