//! The connection: made, kept, made again, and what goes over it.

use crate::approvals::Prompts;
use crate::home::{self, DaemonInfo};
use crate::task::Tasks;
use crate::{Error, Exit, Link, OnExit, OnOutput, Options, Output, STOPPED, ws};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD},
};
use daepilot_protocol::{CLOSE_STOPPED, ErrorKind, Failure, Grant, PROTOCOL, Process, proof, same};
use semver::Version;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::HashMap;
use std::io::{BufReader, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, mpsc};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

/// The daemon pings every 30 s: this long without a word and the connection is dead.
const SILENCE: Duration = Duration::from_secs(90);
const HELLO_MAX: Duration = Duration::from_secs(10);
/// How long the daemon may take to show that it is the daemon.
const PROOF_MAX: Duration = Duration::from_secs(5);
const WRITE_MAX: Duration = Duration::from_secs(10);
const START_WAIT: Duration = Duration::from_secs(60);
/// Registering closes the connections of the app's other copies a moment before the new token is written.
const TOKEN_CHANGES: Duration = Duration::from_secs(1);
const RETRY_FIRST: Duration = Duration::from_millis(200);
const RETRY_LAST: Duration = Duration::from_secs(60);
/// How often a client looks whether a daemon the user stopped runs again, or another copy of a removed app was let in.
const LOOK: Duration = Duration::from_secs(2);
/// How often a client tries at once when it comes upon a daemon that makes room for a newer one.
const ROOM_TRIES: u32 = 5;
/// How long a request that may wait does so for a connection, and for a daemon that isn't there.
const PATIENCE: Duration = Duration::from_secs(60);
const PATIENCE_NONE: Duration = Duration::from_secs(2);
/// The first wait before asking a daemon again that makes room, doubled each time.
const ROOM_WAIT: Duration = Duration::from_millis(50);
/// What starts a daemon that the user stopped, and asks the user again who removed the app.
const NEW: [&str; 10] = [
    "task.run",
    "task.runReadOnly",
    "process.start",
    "approval.ask",
    "extension.install",
    "extension.start",
    "extension.call",
    "remote.enable",
    "remote.invite",
    "dashboard.open",
];

/// A callback that panicked must not take the connection with it.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The moment `max` from now, for `Duration::MAX` too.
pub fn until(max: Duration) -> Instant {
    const YEARS: Duration = Duration::from_secs(30 * 365 * 24 * 3600);
    Instant::now() + max.min(YEARS)
}

thread_local! {
    /// this thread reads a connection, and is in a callback when it comes by here
    static READS: Cell<bool> = const { Cell::new(false) };
}

/// A callback can't wait for the daemon: it holds up what it would wait for. Nor when that connection has ended: the
/// next one waits for what the callback holds.
pub fn may_wait(what: &str) -> Result<(), Error> {
    if !READS.get() {
        return Ok(());
    }
    Err(Error::Offline(format!(
        "{what} asked for in a callback, where its answer can't be read"
    )))
}

type Answer = Result<Value, Failure>;
/// Runs on the reading thread, before anything that came after the answer is looked at.
type Take = Box<dyn FnOnce(Answer) + Send>;

/// An open connection that said hello.
pub struct Conn {
    stream: Mutex<TcpStream>,
    /// who takes the answers that are still to come; None once the connection has ended
    waiting: Mutex<Option<HashMap<u64, Take>>>,
    next: AtomicU64,
    /// the daemon ended it to make room for a newer one: new things it hadn't answered weren't done
    room: AtomicBool,
    /// told once it has ended
    over: mpsc::Sender<()>,
}

impl Conn {
    fn send(&self, opcode: u8, payload: &[u8]) -> Result<(), Error> {
        if payload.len() > ws::FRAME_MAX {
            return Err(Error::Refused(Failure::invalid(
                "more than 16 MB in one message",
            )));
        }
        let frame = ws::frame(opcode, payload, Some((ws::random() as u32).to_le_bytes()));
        let mut stream = lock(&self.stream);
        stream.write_all(&frame).map_err(|e| {
            // half a frame may be out: nothing after it would be understood
            let _ = stream.shutdown(Shutdown::Both);
            Error::Offline(e.to_string())
        })
    }

    pub fn notify(&self, method: &str, params: Value) -> Result<(), Error> {
        self.send(
            ws::TEXT,
            json!({ "jsonrpc": "2.0", "method": method, "params": params })
                .to_string()
                .as_bytes(),
        )
    }

    /// Asks without waiting: `take` gets the answer, or is dropped when there will be none.
    pub fn ask(
        &self,
        method: &str,
        params: Value,
        take: impl FnOnce(Answer) + Send + 'static,
    ) -> Result<u64, Error> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        match lock(&self.waiting).as_mut() {
            Some(w) => w.insert(id, Box::new(take)),
            None => return Err(Error::Offline("not connected to daepilot".into())),
        };
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.send(ws::TEXT, message.to_string().as_bytes())
            .inspect_err(|_| self.forget(id))?;
        Ok(id)
    }

    fn forget(&self, id: u64) {
        if let Some(w) = lock(&self.waiting).as_mut() {
            w.remove(&id);
        }
    }

    pub fn call(&self, method: &str, params: Value, max: Duration) -> Result<Value, Error> {
        self.call_with(method, params, max, |v| v)
    }

    /// `take` gets the answer before anything that came after it is looked at.
    pub fn call_with<T: Send + 'static>(
        &self,
        method: &str,
        params: Value,
        max: Duration,
        take: impl FnOnce(Value) -> T + Send + 'static,
    ) -> Result<T, Error> {
        may_wait(method)?;
        let (tx, rx) = mpsc::channel();
        let id = self.ask(method, params, move |answer| {
            let _ = tx.send(answer.map(take));
        })?;
        match rx.recv_timeout(max) {
            Ok(answer) => answer.map_err(Error::Refused),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.forget(id);
                Err(Error::Timeout)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(Error::Lost),
        }
    }

    fn alive(&self) -> bool {
        lock(&self.waiting).is_some()
    }

    /// Ends it, whoever does so first. Its reading thread may stay a while: on Windows a read that waits isn't woken by
    /// a shutdown of the same side. What it still delivers does no harm (`Track::output` knows how far the output got).
    fn shut(&self) {
        let _ = lock(&self.stream).shutdown(Shutdown::Both);
        // whoever waits for an answer hears of it
        lock(&self.waiting).take();
        let _ = self.over.send(());
    }
}

/// A connection that hasn't said hello yet: one request at a time.
struct Early {
    stream: TcpStream,
    reader: BufReader<TcpStream>,
    kept: Vec<u8>,
    /// `Inner::stopped`
    stopped: Arc<AtomicBool>,
    /// `Inner::room`
    room: Arc<AtomicBool>,
}

/// Whether the daemon ended a connection to make room for a newer one.
fn says_restart(close: &[u8]) -> bool {
    close.starts_with(&1012u16.to_be_bytes())
}

/// Whether the daemon ended a connection because the user stopped it.
fn says_stopped(close: &[u8]) -> bool {
    close.starts_with(&CLOSE_STOPPED.to_be_bytes())
}

impl Early {
    /// `silence`: how long the daemon may say nothing at all.
    fn call(&mut self, method: &str, params: Value, silence: Duration) -> Result<Value, Error> {
        let offline = |e: std::io::Error| Error::Offline(e.to_string());
        let mask = || Some((ws::random() as u32).to_le_bytes());
        // on the handle that reads: on Windows a cloned socket has a timeout of its own
        self.reader
            .get_ref()
            .set_read_timeout(Some(silence))
            .map_err(offline)?;
        let message = json!({ "jsonrpc": "2.0", "id": 0, "method": method, "params": params });
        self.stream
            .write_all(&ws::frame(ws::TEXT, message.to_string().as_bytes(), mask()))
            .map_err(offline)?;
        loop {
            match ws::read(&mut self.reader, &mut self.kept).map_err(offline)? {
                (ws::TEXT, data) => {
                    let v: Value = serde_json::from_slice(&data).unwrap_or_default();
                    if v["id"] == 0 {
                        return answer_of(v).map_err(Error::Refused);
                    }
                }
                (ws::PING, data) => {
                    self.stream
                        .write_all(&ws::frame(ws::PONG, &data, mask()))
                        .map_err(offline)?;
                }
                (ws::CLOSE, data) => {
                    if says_stopped(&data) {
                        self.stopped.store(true, Ordering::SeqCst);
                    }
                    self.room.store(says_restart(&data), Ordering::SeqCst);
                    return Err(Error::Offline("daepilot closed the connection".into()));
                }
                _ => {}
            }
        }
    }
}

impl Early {
    /// Whether the other end is the daemon that wrote `token`. After a crash `daemon.json` stays, and anybody may have
    /// taken the port since. Nothing else it says counts before that.
    fn proves(&mut self, token: &str, port: u16) -> bool {
        let nonce: Vec<u8> = (0..4).flat_map(|_| ws::random().to_le_bytes()).collect();
        let nonce = URL_SAFE_NO_PAD.encode(nonce);
        let ask = json!({ "jsonrpc": "2.0", "id": 0, "method": "daemon.prove", "params": { "nonce": nonce } });
        let mask = Some((ws::random() as u32).to_le_bytes());
        let frame = ws::frame(ws::TEXT, ask.to_string().as_bytes(), mask);
        let timeout = self.reader.get_ref().set_read_timeout(Some(PROOF_MAX));
        if timeout.is_err() || self.stream.write_all(&frame).is_err() {
            return false;
        }
        let Ok((ws::TEXT, data)) = ws::read(&mut self.reader, &mut self.kept) else {
            return false;
        };
        let v: Value = serde_json::from_slice(&data).unwrap_or_default();
        let given = v["result"]["proof"].as_str().unwrap_or("");
        proof(token, port, &nonce).is_some_and(|right| same(given, &right))
    }
}

fn answer_of(mut v: Value) -> Answer {
    match v.get("error") {
        Some(e) if !e.is_null() => Err(Failure::from_wire(e)),
        _ => Ok(v["result"].take()),
    }
}

/// Where a process's output goes and how far it got.
struct Sink {
    /// per stream: the next byte expected
    next: Vec<u64>,
    on_output: OnOutput,
}

struct Track {
    name: String,
    /// which run of that name; set once the daemon has said so
    id: OnceLock<String>,
    sink: Mutex<Sink>,
    on_exit: Mutex<Option<OnExit>>,
}

impl Track {
    fn output(
        &self,
        Output {
            stream,
            at,
            data,
            size,
        }: Output,
    ) {
        let sink = &mut *lock(&self.sink);
        if stream >= sink.next.len() {
            sink.next.resize(stream.min(7) + 1, 0);
        }
        let Some(next) = sink.next.get_mut(stream) else {
            return;
        };
        let end = at + data.len() as u64;
        if end <= *next {
            return;
        }
        // what was had already is cut off
        let had = next.saturating_sub(at) as usize;
        let data = if had == 0 { data } else { data[had..].to_vec() };
        *next = end;
        (sink.on_output)(Output {
            stream,
            at: at + had as u64,
            data,
            size,
        });
    }

    fn is(&self, id: &Value) -> bool {
        self.id.get().is_none_or(|mine| id.as_str() == Some(mine))
    }
}

#[derive(Default)]
struct State {
    closed: bool,
    away: bool,
    /// how the latest try went, or that the connection it made ended; None before the first is over
    tried: Option<Result<(), Error>>,
    /// how many tries have begun, and whether the last is over
    begun: u64,
    over: bool,
    /// the app wants the next try now
    now: bool,
    /// since when there is no connection
    down: Option<Instant>,
    /// the first try that counts since the app asked for another
    counts: u64,
    /// the user was asked and this came of it: not asked again before `retry`
    asked: Option<Error>,
    /// the user removed the app: the token there was then
    removed: Option<Option<String>>,
}

/// Whether trying again changes nothing: somebody has to do something first.
fn lasts(e: &Error) -> bool {
    match e {
        Error::Refused(f) => f.kind != ErrorKind::Draining,
        Error::NoDaemon(_) | Error::Untrusted(_) => true,
        Error::Offline(_) | Error::Lost | Error::Timeout => false,
    }
}

type OnEvent = Arc<dyn Fn(&str, &Value) + Send + Sync>;

pub struct Inner {
    options: Options,
    conn: Mutex<Option<Arc<Conn>>>,
    /// the connection being made, so that `close` can end it
    making: Mutex<Option<TcpStream>>,
    tracks: Mutex<HashMap<String, Arc<Track>>>,
    /// processes to end at the next connect: killed while offline, or started without the app hearing of it. What
    /// `process.kill` takes
    doomed: Mutex<Vec<Value>>,
    on_event: Mutex<Vec<OnEvent>>,
    pub tasks: Tasks,
    pub prompts: Prompts,
    /// the thread that makes the connections: it can't wait for one
    keeper: OnceLock<ThreadId>,
    /// the user stopped the daemon: it isn't started from here until the app wants something new
    stopped: Arc<AtomicBool>,
    /// the daemon ended a connection that hadn't said hello to make room for a newer one
    room: Arc<AtomicBool>,
    /// the app wants something new since there is no connection, or was just started: a stop doesn't hold for that
    wanted: AtomicBool,
    /// the version of `Options::program`
    brought: OnceLock<Option<Version>>,
    /// when the daemon started that was told of it: once is enough
    told: AtomicU64,
    state: Mutex<State>,
    changed: Condvar,
}

impl Inner {
    pub fn new(options: Options) -> Arc<Inner> {
        Arc::new(Inner {
            options,
            conn: Mutex::default(),
            making: Mutex::default(),
            tracks: Mutex::default(),
            doomed: Mutex::default(),
            on_event: Mutex::default(),
            tasks: Tasks::default(),
            prompts: Prompts::default(),
            keeper: OnceLock::new(),
            stopped: Arc::default(),
            room: Arc::default(),
            wanted: AtomicBool::new(true),
            brought: OnceLock::new(),
            told: AtomicU64::new(0),
            state: Mutex::default(),
            changed: Condvar::new(),
        })
    }

    pub fn conn(&self) -> Option<Arc<Conn>> {
        lock(&self.conn).clone().filter(|c| c.alive())
    }

    pub fn live(&self) -> Result<Arc<Conn>, Error> {
        self.conn().ok_or_else(|| {
            let why = self.error().map(|e| format!(": {e}")).unwrap_or_default();
            Error::Offline(format!("not connected to daepilot{why}"))
        })
    }

    /// Why there is no connection. None: there is one, or the first try isn't over.
    pub fn error(&self) -> Option<Error> {
        if self.conn().is_some() {
            return None;
        }
        lock(&self.state).tried.clone()?.err()
    }

    /// `live`, for a request that, if it's a new one, starts a stopped daemon and has the user asked who removed the
    /// app. Not waited for.
    pub fn live_for(&self, method: &str) -> Result<Arc<Conn>, Error> {
        self.live().inspect_err(|_| {
            if NEW.contains(&method) {
                let mut state = lock(&self.state);
                state.now |= state.removed.take().is_some();
                self.stopped.store(false, Ordering::SeqCst);
                self.wanted.store(true, Ordering::SeqCst);
                self.changed.notify_all();
            }
        })
    }

    /// For a request that may wait for a connection. Asked again when that does no harm, or when the daemon says that
    /// it wasn't done. `take` gets the answer before anything that came after it is looked at.
    pub fn ask<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
        max: Duration,
        take: impl Fn(Value) -> Value + Clone + Send + 'static,
    ) -> Result<T, Error> {
        may_wait(method)?;
        let until = Instant::now() + PATIENCE;
        let mut tries = 0;
        let answer = loop {
            let conn = self.live_soon(method, until)?;
            let answer = conn.call_with(method, params.clone(), max, take.clone());
            let again = match &answer {
                Err(Error::Refused(f)) => f.kind == ErrorKind::Draining,
                Err(Error::Lost) => !NEW.contains(&method) || conn.room.load(Ordering::SeqCst),
                // not sent
                Err(Error::Offline(_)) => true,
                _ => false,
            };
            if !again || tries == ROOM_TRIES {
                break answer?;
            }
            thread::sleep(ROOM_WAIT * 2u32.pow(tries));
            tries += 1;
        };
        serde_json::from_value(answer)
            .map_err(|e| Error::Refused(Failure::internal(format!("{method}: {e}"))))
    }

    /// `live_for`, waiting until there is a connection.
    fn live_soon(&self, method: &str, until: Instant) -> Result<Arc<Conn>, Error> {
        loop {
            let e = match self.live_for(method) {
                Ok(conn) => return Ok(conn),
                Err(e) => e,
            };
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() || self.keeper.get() == Some(&thread::current().id()) {
                return Err(e);
            }
            if let Err(why) = self.wait(left) {
                return Err(if lasts(&why) { why } else { e });
            }
        }
    }

    /// Why whoever waits for something of the daemon shouldn't any more: there will be no connection.
    pub fn hopeless(&self) -> Option<Error> {
        if self.conn().is_some() {
            return None;
        }
        let state = lock(&self.state);
        if state.closed {
            return Some(Error::Offline("closed".into()));
        }
        let why = state.tried.clone()?.err()?;
        let patience = match &why {
            // another one may be on its way
            Error::NoDaemon(_) => PATIENCE_NONE,
            e if lasts(e) => Duration::ZERO,
            _ => PATIENCE,
        };
        (state.down?.elapsed() >= patience).then_some(why)
    }

    pub fn on_event(&self, f: OnEvent) {
        lock(&self.on_event).push(f);
    }

    pub fn wait(&self, max: Duration) -> Result<(), Error> {
        if self.conn().is_some() {
            return Ok(());
        }
        may_wait("a connection")?;
        let until = until(max);
        let mut state = lock(&self.state);
        // what an earlier try came upon may be over: another one now, unless one is on its way
        let fresh = if state.over && !max.is_zero() {
            state.now = true;
            self.changed.notify_all();
            state.begun + 1
        } else {
            state.begun
        };
        loop {
            match &state.tried {
                Some(Ok(())) if self.conn().is_some() => return Ok(()),
                Some(Err(e))
                    if lasts(e) && state.over && state.begun >= fresh.max(state.counts) =>
                {
                    return Err(e.clone());
                }
                _ => {}
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() || state.closed {
                return match &state.tried {
                    Some(Err(e)) => Err(e.clone()),
                    _ => Err(Error::Timeout),
                };
            }
            let waited = self.changed.wait_timeout(state, left);
            state = waited.unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Tries again now, as if nobody had said no or stopped the daemon.
    pub fn retry(&self) {
        if self.conn().is_some() {
            return;
        }
        let mut state = lock(&self.state);
        state.asked = None;
        state.counts = state.begun + 1;
        state.now = true;
        self.stopped.store(false, Ordering::SeqCst);
        self.wanted.store(true, Ordering::SeqCst);
        self.changed.notify_all();
    }

    pub fn close(&self) {
        lock(&self.state).closed = true;
        self.changed.notify_all();
        self.hang_up();
        // their callbacks go too: whoever reads a process's output through them sees its end
        drop(std::mem::take(&mut *lock(&self.tracks)));
        self.tasks.clear();
    }

    pub fn offline(&self, away: bool) {
        lock(&self.state).away = away;
        self.changed.notify_all();
        if away {
            self.hang_up();
        }
    }

    fn hang_up(&self) {
        if let Some(s) = lock(&self.making).take() {
            let _ = s.shutdown(Shutdown::Both);
        }
        if let Some(c) = lock(&self.conn).take() {
            c.shut();
        }
    }

    // ---- making the connection ----

    /// The client's thread: connects, reads until the connection ends, and again.
    pub fn keep(self: Arc<Self>, on_link: &dyn Fn(Link)) {
        let _ = self.keeper.set(thread::current().id());
        let mut retry = RETRY_FIRST;
        let mut down_since = Instant::now();
        loop {
            let (closed, away) = {
                let mut s = lock(&self.state);
                s.now = false;
                if !s.away {
                    s.begun += 1;
                    s.over = false;
                }
                (s.closed, s.away)
            };
            if closed {
                return;
            }
            if !away {
                match self.connect_to_who_stays(on_link) {
                    Ok((early, daemon)) => {
                        let up_since = Instant::now();
                        self.run(early, || on_link(Link::Up { daemon }));
                        down_since = Instant::now();
                        // one that ends right away again isn't hurried back to
                        retry = if up_since.elapsed() > HELLO_MAX {
                            RETRY_FIRST
                        } else {
                            (retry * 2).min(RETRY_LAST)
                        };
                        self.failed(Error::Lost, on_link);
                    }
                    Err(e) => {
                        lock(&self.making).take();
                        if matches!(e, Error::NoDaemon(_)) {
                            self.lose_all();
                        }
                        retry = (retry * 2).min(RETRY_LAST);
                        self.failed(e, on_link);
                    }
                }
            }
            if down_since.elapsed() >= self.options.lost_after {
                self.lose_all();
            }
            // while processes wait for it, looked after often enough to be back before the daemon ends them
            let nap = if !lock(&self.tracks).is_empty() {
                retry.min(Duration::from_secs(1))
            } else if self.stopped.load(Ordering::SeqCst) || lock(&self.state).removed.is_some() {
                retry.min(LOOK)
            } else {
                retry
            };
            let state = lock(&self.state);
            let stopped = self.stopped.load(Ordering::SeqCst);
            let same = |s: &mut State| {
                let as_before = self.stopped.load(Ordering::SeqCst) == stopped;
                !s.closed && !s.now && s.away == away && as_before
            };
            drop(self.changed.wait_timeout_while(state, nap, same));
        }
    }

    fn failed(&self, e: Error, on_link: &dyn Fn(Link)) {
        let closed = {
            let mut s = lock(&self.state);
            s.tried = Some(Err(e.clone()));
            s.over = true;
            s.down.get_or_insert_with(Instant::now);
            s.closed
        };
        self.changed.notify_all();
        if !closed {
            on_link(Link::Down(e));
        }
    }

    /// `connect`, again at once when it came upon a daemon that makes room for a newer one: nothing failed.
    fn connect_to_who_stays(&self, on_link: &dyn Fn(Link)) -> Result<(Early, DaemonInfo), Error> {
        for _ in 1..ROOM_TRIES {
            self.room.store(false, Ordering::SeqCst);
            match self.connect(on_link) {
                Err(e)
                    if self.room.load(Ordering::SeqCst)
                        || e.kind() == Some(ErrorKind::Draining) => {}
                r => return r,
            }
            thread::sleep(RETRY_FIRST);
        }
        self.connect(on_link)
    }

    /// A connection that said hello, the user asked for leave if need be.
    fn connect(&self, on_link: &dyn Fn(Link)) -> Result<(Early, DaemonInfo), Error> {
        let o = &self.options;
        if !valid_id(&o.app) {
            return Err(Error::Refused(Failure::invalid(format!(
                "not an app id: {:?}",
                o.app
            ))));
        }
        #[cfg(feature = "testing")]
        crate::testing::may_use(&o.home)?;
        let path = home::app_token(&o.home, &o.app);
        if !self.may_ask(&path, false) {
            return Err(Error::removed());
        }
        // the last token that was tried, and whether it's the one the user just said yes to
        let mut tried = None;
        let mut registered = false;
        loop {
            while let Some(token) = self.other_token(&path, tried.as_deref()) {
                let (mut early, daemon) = self.reach()?;
                let answer = self.hello(&mut early, &token);
                tried = Some(token);
                match answer {
                    Ok(grants) if o.grants.iter().all(|g| grants.contains(g)) => {
                        return Ok((early, daemon));
                    }
                    // it needs more than it was given
                    Ok(_) => break,
                    // it may just have been replaced, by another running copy of the app
                    Err(e) if e.kind() == Some(ErrorKind::Unauthorized) => {}
                    Err(e) => return Err(e),
                }
            }
            if registered {
                return Err(Error::Offline("another copy of the app was let in".into()));
            }
            if let Some(e) = &lock(&self.state).asked {
                return Err(e.clone());
            }
            if !self.may_ask(&path, true) {
                return Err(Error::removed());
            }
            let (mut early, daemon) = self.reach()?;
            // another copy may have got one while the daemon started
            let late = home::read_token(&path);
            if late.is_some() && late != tried {
                continue;
            }
            let token = self.register(&mut early, on_link)?;
            registered = true;
            home::write_token(&path, &token)
                .map_err(|e| Error::Offline(format!("{}: {e}", path.display())))?;
            // on the same connection: while it's there, a copy that asks the same gets the same answer
            match self.hello(&mut early, &token) {
                Err(e) if e.kind() == Some(ErrorKind::Unauthorized) => tried = Some(token),
                answer => return answer.map(|_| (early, daemon)),
            }
        }
    }

    /// Whether the user may be asked: when the app wants something, not because it was removed. Until then the daemon is
    /// left alone, as long as no other copy has got a token. `refused`: by the daemon, just now.
    fn may_ask(&self, path: &Path, refused: bool) -> bool {
        let token = home::read_token(path);
        let mut state = lock(&self.state);
        let quiet = !self.wanted.load(Ordering::SeqCst)
            && (refused || state.removed.as_ref() == Some(&token));
        state.removed = quiet.then_some(token);
        !quiet
    }

    /// Asks the user. The token they gave the app.
    fn register(&self, early: &mut Early, on_link: &dyn Fn(Link)) -> Result<String, Error> {
        let o = &self.options;
        let daemon_token = home::read_token(&o.home.join("daemon.token"))
            .ok_or_else(|| Error::Offline("the daemon's token can't be read".into()))?;
        on_link(Link::Asking);
        let params = json!({ "daemonToken": daemon_token, "app": o.app, "name": o.name, "grants": o.grants });
        // as long as the user takes: the daemon pings meanwhile
        let answer = early.call("app.register", params, SILENCE);
        match &answer {
            // whatever becomes of it, once is enough
            Ok(_) => self.wanted.store(false, Ordering::SeqCst),
            // one that is about to stop didn't ask
            Err(Error::Refused(f)) if f.kind != ErrorKind::Draining => {
                lock(&self.state).asked = Some(Error::Refused(f.clone()));
            }
            Err(_) => {}
        }
        Ok(answer?["token"].as_str().unwrap_or("").into())
    }

    /// The token kept for the app. After one was `refused`: another one, if it's there within a moment.
    fn other_token(&self, path: &Path, refused: Option<&str>) -> Option<String> {
        let until = Instant::now()
            + if refused.is_some() {
                TOKEN_CHANGES
            } else {
                Duration::ZERO
            };
        loop {
            let token = home::read_token(path);
            if refused.is_none() || token.as_deref() != refused {
                return token;
            }
            if Instant::now() >= until {
                return None;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn hello(&self, early: &mut Early, token: &str) -> Result<Vec<Grant>, Error> {
        let o = &self.options;
        let client = json!({ "name": o.name, "version": o.version });
        let params =
            json!({ "protocol": PROTOCOL, "app": o.app, "token": token, "client": client });
        let answer = early.call("hello", params, HELLO_MAX)?;
        // a grant this version doesn't know isn't one it needs
        let grants = answer["grants"].as_array().into_iter().flatten();
        Ok(grants
            .filter_map(|g| serde_json::from_value(g.clone()).ok())
            .collect())
    }

    /// A WebSocket to the daemon, started if none answers.
    fn reach(&self) -> Result<(Early, DaemonInfo), Error> {
        let o = &self.options;
        let mut found = self.knock()?;
        let brought = o
            .program
            .as_deref()
            .filter(|_| o.start && std::env::var_os("DAEPILOT_BIN").is_none_or(|b| b.is_empty()));
        if let (Some((_, daemon)), Some(program)) = (&found, brought)
            && self.told.swap(daemon.started_at, Ordering::SeqCst) != daemon.started_at
            && self.brings_newer(program, &daemon.version)
        {
            drop(found.take());
            // when it can't be replaced now, or at all, the old one does
            let _ = home::install(program, &o.home);
            found = self.knock()?;
        }
        let (early, daemon) = match found {
            Some(found) => found,
            None if !o.start => return Err(Error::NoDaemon("no daepilot daemon runs".into())),
            None if self.is_stopped() => {
                return Err(Error::NoDaemon(STOPPED.into()));
            }
            None => {
                let installed = brought.map_or(Ok(()), |p| home::install(p, &o.home));
                // without it, one that was there before will do
                self.started().map_err(|e| match e {
                    Error::NoDaemon(_) => installed.err().unwrap_or(e),
                    e => e,
                })?
            }
        };
        if let Some(check) = &o.check {
            check(&early.stream).map_err(Error::Untrusted)?;
        }
        Ok((early, daemon))
    }

    /// Starts the daemon. The one found by then may be about to make room for a newer one: then once more.
    fn started(&self) -> Result<(Early, DaemonInfo), Error> {
        for _ in 0..ROOM_TRIES {
            home::start(&self.options.home)?;
            if let Some(found) = self.knock()? {
                return Ok(found);
            }
            if home::stopped(&self.options.home) {
                break;
            }
        }
        let why = "the daemon started but doesn't answer";
        Err(Error::Offline(why.into()))
    }

    /// By the user, as the daemon said or, if this wasn't connected then, left in a file.
    fn is_stopped(&self) -> bool {
        if !self.wanted.load(Ordering::SeqCst) && home::stopped(&self.options.home) {
            self.stopped.store(true, Ordering::SeqCst);
        }
        self.stopped.load(Ordering::SeqCst)
    }

    fn brings_newer(&self, program: &Path, running: &str) -> bool {
        let version = || home::version(program, &self.options.home);
        let brought = self.brought.get_or_init(version);
        brought.as_ref().is_some_and(|b| *b > home::parse(running))
    }

    /// A WebSocket to the daemon the files in `home` tell of. None: it isn't there, whoever else may be.
    fn knock(&self) -> Result<Option<(Early, DaemonInfo)>, Error> {
        let home = &self.options.home;
        // written in this order
        let token = home::read_token(&home.join("daemon.token"));
        let (Some(token), Some(info)) = (token, home::info(home)) else {
            return Ok(None);
        };
        let at = SocketAddr::from(([127, 0, 0, 1], info.port));
        let Ok(mut stream) = TcpStream::connect_timeout(&at, Duration::from_secs(2)) else {
            return Ok(None);
        };
        let offline = |e: std::io::Error| Error::Offline(e.to_string());
        *lock(&self.making) = Some(stream.try_clone().map_err(offline)?);
        self.wanted()?;
        stream.set_nodelay(true).map_err(offline)?;
        stream.set_write_timeout(Some(WRITE_MAX)).map_err(offline)?;
        let early = ws::handshake(&mut stream, info.port)
            .map(|reader| Early {
                stream,
                reader,
                kept: vec![],
                stopped: self.stopped.clone(),
                room: self.room.clone(),
            })
            .ok()
            .and_then(|mut e| e.proves(&token, info.port).then_some(e));
        // hung up by `close` meanwhile: no reason to start a daemon
        self.wanted()?;
        Ok(early.map(|e| (e, info)))
    }

    fn wanted(&self) -> Result<(), Error> {
        let s = lock(&self.state);
        if s.closed || s.away {
            return Err(Error::Offline("closed".into()));
        }
        Ok(())
    }

    // ---- while it's open ----

    /// Reads until the connection ends. `up` is called once the processes from before go on.
    fn run(self: &Arc<Self>, early: Early, up: impl FnOnce()) {
        let Early {
            stream,
            reader,
            kept,
            ..
        } = early;
        self.stopped.store(false, Ordering::SeqCst);
        self.wanted.store(false, Ordering::SeqCst);
        let _ = reader.get_ref().set_read_timeout(Some(SILENCE));
        let (over, ended) = mpsc::channel();
        let conn = Arc::new(Conn {
            stream: Mutex::new(stream),
            waiting: Mutex::new(Some(HashMap::new())),
            next: AtomicU64::new(1),
            room: AtomicBool::new(false),
            over,
        });
        let (me, c) = (self.clone(), conn.clone());
        thread::spawn(move || {
            READS.set(true);
            let _end = ShutOnDrop(&c);
            me.read(&c, reader, kept);
        });
        *lock(&self.conn) = Some(conn.clone());
        lock(&self.making).take();
        let (closed, away) = {
            let s = lock(&self.state);
            (s.closed, s.away)
        };
        if closed || away {
            conn.shut();
        }
        for which in std::mem::take(&mut *lock(&self.doomed)) {
            let _ = conn.call("process.kill", which, START_WAIT);
        }
        let tracks: Vec<Arc<Track>> = lock(&self.tracks)
            .values()
            .filter(|t| t.id.get().is_some())
            .cloned()
            .collect();
        for t in tracks {
            self.go_on(&conn, &t);
        }
        self.tasks.back(&conn);
        self.prompts.back(&conn);
        if conn.alive() {
            let mut state = lock(&self.state);
            state.tried = Some(Ok(()));
            state.over = true;
            state.down = None;
            // a yes, if another copy got it
            state.asked = None;
            drop(state);
            self.changed.notify_all();
            up();
        }
        let _ = ended.recv();
        let mut current = lock(&self.conn);
        if current.as_ref().is_some_and(|c| Arc::ptr_eq(c, &conn)) {
            *current = None;
        }
    }

    fn read(&self, conn: &Conn, mut reader: BufReader<TcpStream>, mut kept: Vec<u8>) {
        while let Ok((opcode, data)) = ws::read(&mut reader, &mut kept) {
            if !conn.alive() {
                break;
            }
            match opcode {
                ws::TEXT => self.message(conn, serde_json::from_slice(&data).unwrap_or_default()),
                ws::PING => drop(conn.send(ws::PONG, &data)),
                ws::CLOSE => {
                    self.stopped.store(says_stopped(&data), Ordering::SeqCst);
                    conn.room.store(says_restart(&data), Ordering::SeqCst);
                    break;
                }
                _ => {}
            }
        }
    }

    fn message(&self, conn: &Conn, mut v: Value) {
        let Some(method) = v["method"].as_str().map(String::from) else {
            let answer = v["id"]
                .as_u64()
                .and_then(|id| lock(&conn.waiting).as_mut()?.remove(&id));
            if let Some(take) = answer {
                take(answer_of(v));
            }
            return;
        };
        if !v["id"].is_null() {
            let error = Failure::new(ErrorKind::UnknownMethod, method).to_wire();
            let message = json!({ "jsonrpc": "2.0", "id": v["id"], "error": error });
            let _ = conn.send(ws::TEXT, message.to_string().as_bytes());
            return;
        }
        let params = v["params"].take();
        let track = || {
            lock(&self.tracks)
                .get(params["name"].as_str()?)
                .cloned()
                .filter(|t| t.is(&params["id"]))
        };
        match method.as_str() {
            "process.output" => {
                if let Some(t) = track() {
                    let data = B64
                        .decode(params["b64"].as_str().unwrap_or(""))
                        .unwrap_or_default();
                    t.output(Output {
                        stream: params["stream"].as_u64().unwrap_or(0) as usize,
                        at: params["at"].as_u64().unwrap_or(0),
                        data,
                        size: serde_json::from_value(params["size"].clone()).ok(),
                    });
                }
            }
            "process.exit" => {
                if let Some(t) = track() {
                    self.ended(
                        &t,
                        Exit {
                            code: params["code"].as_i64(),
                            lost: false,
                            end: serde_json::from_value(params["end"].clone()).ok(),
                        },
                    );
                }
            }
            _ => {
                self.tasks.event(conn, &method, &params);
                self.prompts.event(&method, &params);
            }
        }
        let listeners = lock(&self.on_event).clone();
        for f in listeners {
            f(&method, &params);
        }
    }

    // ---- processes ----

    pub fn untrack(&self, name: &str, id: &str) {
        let mut tracks = lock(&self.tracks);
        let its = |t: &Arc<Track>| t.id.get().is_some_and(|mine| mine == id);
        if tracks.get(name).is_some_and(its) {
            tracks.remove(name);
        }
    }

    fn ended(&self, t: &Arc<Track>, exit: Exit) {
        {
            let mut tracks = lock(&self.tracks);
            if tracks.get(&t.name).is_some_and(|x| Arc::ptr_eq(x, t)) {
                tracks.remove(&t.name);
            }
        }
        if let Some(f) = lock(&t.on_exit).take() {
            // off the reading thread: an exit may well ask the daemon for something
            thread::spawn(move || f(exit));
        }
    }

    fn lose_all(&self) {
        let all: Vec<Arc<Track>> = lock(&self.tracks).values().cloned().collect();
        for t in all {
            self.ended(&t, Exit::LOST);
        }
    }

    /// `process.start` or `process.open`, its output going to `on_output` from the first byte on.
    pub fn attach(
        &self,
        method: &str,
        params: Value,
        name: &str,
        next: Vec<u64>,
        on_output: OnOutput,
        on_exit: OnExit,
    ) -> Result<Process, Error> {
        let conn = self.live_for(method)?;
        let track = Arc::new(Track {
            name: name.into(),
            id: OnceLock::new(),
            sink: Mutex::new(Sink { next, on_output }),
            on_exit: Mutex::new(Some(on_exit)),
        });
        {
            let mut tracks = lock(&self.tracks);
            if tracks.contains_key(name) {
                let failure =
                    Failure::new(ErrorKind::Exists, format!("{name} is open here already"));
                return Err(Error::Refused(failure));
            }
            // before the request: output can come ahead of its answer
            tracks.insert(name.into(), track.clone());
        }
        let answer = conn.call(method, params, START_WAIT).and_then(|mut v| {
            serde_json::from_value::<Process>(v["process"].take())
                .map_err(|e| Error::Refused(Failure::internal(format!("{method}: {e}"))))
        });
        match answer {
            Ok(process) => {
                let _ = track.id.set(process.id.clone());
                // a new connection that came up before the id was known didn't take this process along
                if let Some(now) = self.conn().filter(|now| !Arc::ptr_eq(now, &conn)) {
                    self.go_on(&now, &track);
                }
                Ok(process)
            }
            Err(e) => {
                let mut tracks = lock(&self.tracks);
                if tracks.get(name).is_some_and(|x| Arc::ptr_eq(x, &track)) {
                    tracks.remove(name);
                }
                drop(tracks);
                if method == "process.start" && e.maybe_done() {
                    self.doom(json!({ "name": name }));
                }
                Err(e)
            }
        }
    }

    pub fn doom(&self, which: Value) {
        let told = self
            .conn()
            .is_some_and(|c| c.notify("process.kill", which.clone()).is_ok());
        if !told {
            lock(&self.doomed).push(which);
        }
    }

    /// Takes a process along to `conn`, from where its output stopped.
    fn go_on(&self, conn: &Conn, t: &Arc<Track>) {
        let mut params = json!({ "name": t.name });
        let next = lock(&t.sink).next.clone();
        if !next.is_empty() {
            params["from"] = json!(next);
        }
        match conn.call("process.open", params, START_WAIT) {
            Ok(v) if t.is(&v["process"]["id"]) => {}
            // gone from the daemon, or its name went to another
            Ok(_) => self.ended(t, Exit::LOST),
            Err(e) if e.kind() == Some(ErrorKind::NotFound) => self.ended(t, Exit::LOST),
            // the connection went again: at the next one
            Err(_) => {}
        }
    }
}

fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
}

/// However the reading ends, a panic in a callback included.
struct ShutOnDrop<'a>(&'a Conn);

impl Drop for ShutOnDrop<'_> {
    fn drop(&mut self) {
        self.0.shut();
    }
}
