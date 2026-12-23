//! The open connections, and what is on its way to each. Sending only queues: every connection has a thread of its own
//! that writes, so one that doesn't read holds nobody up and is dropped when too much waits for it.

use super::{Limits, apps::Apps, files, lock, ws};
use crate::module::{Caller, Module, Outbox};
use daepilot_protocol::{ErrorKind, Failure, Grant};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

type Frame = Arc<Vec<u8>>;
type Answer = Result<Value, Failure>;

/// Calls one connection may have on threads of their own.
const SLOW_MAX: usize = 256;
/// What a queued frame costs besides its bytes.
const FRAME_COST: usize = 64;
/// Bytes that may wait for a connection before its `hello`.
const STRANGER_QUEUE: usize = 1024 * 1024;

#[derive(Default)]
struct Out {
    frames: VecDeque<Frame>,
    /// waiting, `held` and the frame being written included
    bytes: usize,
    /// While a request is worked on in order, everything else waits here, to go out after its answer.
    held: Option<Vec<Frame>>,
    /// Some: nothing more is taken; what waits is written, then this code
    closing: Option<u16>,
    /// and only until then: it may read too slowly on purpose
    until: Option<Instant>,
}

pub struct Conn {
    pub id: u64,
    /// it came from another computer
    pub network: bool,
    pub socket: TcpStream,
    caller: OnceLock<Caller>,
    out: Mutex<Out>,
    wake: Condvar,
    queue_max: usize,
    /// for what waits once it ends
    write: Duration,
    /// requests of the daemon waiting for this connection's answer
    asked: Mutex<HashMap<u64, Sender<Answer>>>,
    /// `daemon.prove` was answered
    pub proved: AtomicBool,
    /// a register of it waits for the person at the computer
    pub asking: AtomicBool,
    /// calls on threads of their own: the module of each
    slow: Mutex<Vec<Option<usize>>>,
    slow_done: Condvar,
    /// when the wait for its `hello` began, and when it was last heard
    pub since: Mutex<Instant>,
    pub heard: Mutex<Instant>,
}

impl Conn {
    /// Who it said it is. None before `hello`.
    pub fn caller(&self) -> Option<&Caller> {
        self.caller.get()
    }

    pub fn is(&self, who: Caller) {
        let _ = self.caller.set(who);
    }

    pub fn open(&self) -> bool {
        lock(&self.out).closing.is_none()
    }

    /// Queues a frame. False: the connection is ending.
    pub fn push(&self, f: Frame) -> bool {
        self.queue(&mut lock(&self.out), f, false)
    }

    /// From now on frames wait for `release`.
    pub fn hold(&self) {
        lock(&self.out).held.get_or_insert_default();
    }

    /// Queues the answer, then what was held.
    pub fn release(&self, answer: Frame) {
        let mut o = lock(&self.out);
        self.queue(&mut o, answer, true);
        let held = o.held.take().unwrap_or_default();
        if o.closing.is_none() {
            o.frames.extend(held);
        }
        self.wake.notify_one();
    }

    fn queue(&self, o: &mut Out, f: Frame, first: bool) -> bool {
        if o.closing.is_some() {
            return false;
        }
        o.bytes += f.len() + FRAME_COST;
        let stranger = self.caller.get().is_none();
        if o.bytes > self.queue_max || (stranger && o.bytes > STRANGER_QUEUE) {
            // it doesn't read
            self.cut(o);
            return false;
        }
        match &mut o.held {
            Some(h) if !first => h.push(f),
            _ => {
                o.frames.push_back(f);
                self.wake.notify_one();
            }
        }
        true
    }

    fn cut(&self, o: &mut Out) {
        *o = Out {
            closing: Some(1008),
            ..Out::default()
        };
        self.wake.notify_one();
        let _ = self.socket.shutdown(Shutdown::Both);
    }

    /// Ends it once what waits is written.
    pub fn close(&self, code: u16) {
        let mut o = lock(&self.out);
        if o.closing.is_none() {
            o.closing = Some(code);
            o.until = Some(Instant::now() + self.write);
            let held = o.held.take().unwrap_or_default();
            o.frames.extend(held);
            self.wake.notify_one();
        }
        drop(o);
        // nobody will answer these any more
        lock(&self.asked).clear();
    }

    /// Counts a call on a thread of its own. False: there are too many.
    pub fn slow_begins(&self, module: Option<usize>) -> bool {
        let mut slow = lock(&self.slow);
        let room = slow.len() < SLOW_MAX;
        if room {
            slow.push(module);
        }
        room
    }

    pub fn slow_ends(&self, module: Option<usize>) {
        let mut slow = lock(&self.slow);
        if let Some(i) = slow.iter().position(|m| *m == module) {
            slow.swap_remove(i);
        }
        self.slow_done.notify_all();
    }

    /// Waits until one of `modules` has no call of this connection left, and takes it out.
    pub fn next_done(&self, modules: &mut Vec<usize>) -> Option<usize> {
        let mut slow = lock(&self.slow);
        while !modules.is_empty() {
            if let Some(i) = modules.iter().position(|m| !slow.contains(&Some(*m))) {
                return Some(modules.remove(i));
            }
            slow = self.slow_done.wait(slow).unwrap_or_else(|e| e.into_inner());
        }
        None
    }

    fn write_out(&self) {
        loop {
            let mut o = lock(&self.out);
            while o.frames.is_empty() && o.closing.is_none() {
                o = self.wake.wait(o).unwrap_or_else(|e| e.into_inner());
            }
            let Some(f) = o.frames.pop_front() else {
                let end = ws::close(o.closing.unwrap_or(1000));
                drop(o);
                let _ = (&self.socket).write_all(&end);
                let _ = self.socket.shutdown(Shutdown::Both);
                return;
            };
            let late = o.until.is_some_and(|u| Instant::now() > u);
            // not held while it's sent
            drop(o);
            let sent = !late && (&self.socket).write_all(&f).is_ok();
            let mut o = lock(&self.out);
            if !sent {
                return self.cut(&mut o);
            }
            o.bytes = o.bytes.saturating_sub(f.len() + FRAME_COST);
        }
    }

    /// Reads what the client sends. On Windows a read doesn't end when this side closes the connection, so it's
    /// looked at in between.
    pub fn receive(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        while !readable(&self.socket, 250)? {
            if !self.open() {
                return Ok(0);
            }
        }
        (&self.socket).read(buf)
    }

    /// An answer to one of the daemon's own requests.
    pub fn answered(&self, id: &Value, answer: Answer) {
        let to = id.as_u64().and_then(|id| lock(&self.asked).remove(&id));
        if let Some(to) = to {
            let _ = to.send(answer);
        }
    }
}

/// Waits until there is something to read, or the connection's end. False: not within `ms`.
#[cfg(windows)]
fn readable(s: &TcpStream, ms: i32) -> std::io::Result<bool> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{POLLRDNORM, WSAPOLLFD, WSAPoll};
    let mut p = WSAPOLLFD {
        fd: s.as_raw_socket() as usize,
        events: POLLRDNORM,
        revents: 0,
    };
    // SAFETY: one entry, as said; the socket is open as long as `s`
    match unsafe { WSAPoll(&mut p, 1, ms) } {
        n if n < 0 => Err(std::io::Error::last_os_error()),
        n => Ok(n > 0),
    }
}

#[cfg(unix)]
fn readable(s: &TcpStream, ms: i32) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    let mut p = libc::pollfd {
        fd: s.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one entry, as said; the socket is open as long as `s`
    match unsafe { libc::poll(&mut p, 1, ms) } {
        n if n < 0 => match std::io::Error::last_os_error() {
            e if e.kind() == std::io::ErrorKind::Interrupted => Ok(false),
            e => Err(e),
        },
        n => Ok(n > 0),
    }
}

pub struct Hub {
    /// known once they are made: they hold the hub themselves
    modules: OnceLock<Vec<Weak<dyn Module>>>,
    home: PathBuf,
    pub apps: Apps,
    limits: Limits,
    next: AtomicU64,
    conns: Mutex<Vec<Arc<Conn>>>,
    /// threads still writing
    writing: Arc<AtomicUsize>,
}

impl Hub {
    pub fn new(home: PathBuf, limits: Limits) -> Hub {
        let apps = Apps::load(&home);
        Hub {
            modules: OnceLock::new(),
            home,
            apps,
            limits,
            next: AtomicU64::new(1),
            conns: Mutex::default(),
            writing: Arc::default(),
        }
    }

    /// Takes a connection after its handshake and starts its writer.
    pub fn add(&self, socket: TcpStream, network: bool) -> std::io::Result<Arc<Conn>> {
        socket.set_write_timeout(Some(self.limits.write))?;
        socket.set_nodelay(true)?;
        let now = Instant::now();
        let conn = Arc::new(Conn {
            id: self.next.fetch_add(1, Ordering::Relaxed),
            network,
            socket,
            caller: OnceLock::new(),
            out: Mutex::default(),
            wake: Condvar::new(),
            queue_max: self.limits.queue,
            write: self.limits.write,
            asked: Mutex::default(),
            proved: AtomicBool::new(false),
            asking: AtomicBool::new(false),
            slow: Mutex::default(),
            slow_done: Condvar::new(),
            since: Mutex::new(now),
            heard: Mutex::new(now),
        });
        let (c, writing) = (conn.clone(), self.writing.clone());
        writing.fetch_add(1, Ordering::SeqCst);
        let started = thread::Builder::new().spawn(move || {
            c.write_out();
            writing.fetch_sub(1, Ordering::SeqCst);
        });
        if let Err(e) = started {
            self.writing.fetch_sub(1, Ordering::SeqCst);
            return Err(e);
        }
        lock(&self.conns).push(conn.clone());
        Ok(conn)
    }

    pub fn serves(&self, modules: &[Arc<dyn Module>]) {
        let _ = self
            .modules
            .set(modules.iter().map(Arc::downgrade).collect());
    }

    pub fn remove(&self, id: u64) {
        lock(&self.conns).retain(|c| c.id != id);
    }

    /// All connections, those before `hello` too.
    pub fn all(&self) -> Vec<Arc<Conn>> {
        lock(&self.conns).clone()
    }

    pub fn of(&self, app: &str) -> Vec<Arc<Conn>> {
        let mut conns = self.all();
        conns.retain(|c| c.caller().is_some_and(|w| w.app == app) && c.open());
        conns
    }

    fn get(&self, id: u64) -> Option<Arc<Conn>> {
        lock(&self.conns).iter().find(|c| c.id == id).cloned()
    }

    /// Closes every connection and gives them a moment to get what waits.
    pub fn close_all(&self, code: u16, max: Duration) {
        let until = Instant::now() + max;
        for c in self.all() {
            c.close(code);
        }
        while self.writing.load(Ordering::SeqCst) > 0 && Instant::now() < until {
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// None: larger than a client would take.
    fn message(&self, text: &str, what: &str) -> Option<Frame> {
        if text.len() > ws::MESSAGE_MAX {
            files::log(
                &self.home,
                &format!("not sent, {} bytes: {what}", text.len()),
            );
            return None;
        }
        Some(Arc::new(ws::text(text)))
    }

    pub fn answer(&self, id: &Value, answer: &Answer) -> Frame {
        let failed =
            |f: &Failure| format!(r#"{{"jsonrpc":"2.0","id":{id},"error":{}}}"#, f.to_wire());
        let text = match answer {
            Ok(r) => format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{r}}}"#),
            Err(f) => failed(f),
        };
        self.message(&text, "an answer").unwrap_or_else(|| {
            Arc::new(ws::text(&failed(&Failure::internal(
                "the answer is too large",
            ))))
        })
    }

    fn event(&self, event: &str, params: &Value) -> Option<Frame> {
        self.message(
            &format!(
                r#"{{"jsonrpc":"2.0","method":{},"params":{params}}}"#,
                json!(event)
            ),
            event,
        )
    }
}

impl Outbox for Hub {
    fn to_conn(&self, conn: u64, event: &str, params: Value) -> bool {
        let Some(c) = self.get(conn) else {
            return false;
        };
        self.event(event, &params).is_some_and(|f| c.push(f))
    }

    fn waiting(&self, conn: u64) -> usize {
        self.get(conn).map_or(0, |c| {
            let o = lock(&c.out);
            if o.closing.is_some() { 0 } else { o.bytes }
        })
    }

    fn waiting_app(&self, app: &str, needs: Option<Grant>) -> usize {
        let to = self.of(app).into_iter();
        to.filter(|c| needs.is_none_or(|g| c.caller().is_some_and(|w| w.can(g))))
            .map(|c| self.waiting(c.id))
            .max()
            .unwrap_or(0)
    }

    fn to_app(&self, app: &str, needs: Option<Grant>, event: &str, params: Value) -> usize {
        let mut to = self.of(app);
        to.retain(|c| needs.is_none_or(|g| c.caller().is_some_and(|w| w.can(g))));
        if to.is_empty() {
            return 0;
        }
        let Some(f) = self.event(event, &params) else {
            return 0;
        };
        to.iter().filter(|c| c.push(f.clone())).count()
    }

    fn request(
        &self,
        conn: u64,
        method: &str,
        params: Value,
        max: Duration,
    ) -> Result<Value, Failure> {
        let gone = || Failure::new(ErrorKind::Interrupted, "the connection ended");
        let c = self.get(conn).ok_or_else(gone)?;
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let ask = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let f = self
            .message(&ask.to_string(), method)
            .ok_or_else(|| Failure::invalid("the request is too large"))?;
        let (tx, rx) = channel();
        lock(&c.asked).insert(id, tx);
        // after the insert: a connection that ends from here on clears it
        if !c.push(f) {
            lock(&c.asked).remove(&id);
            return Err(gone());
        }
        match rx.recv_timeout(max) {
            Ok(answer) => answer,
            Err(RecvTimeoutError::Disconnected) => Err(gone()),
            Err(RecvTimeoutError::Timeout) => {
                lock(&c.asked).remove(&id);
                Err(Failure::new(
                    ErrorKind::Timeout,
                    format!("no answer to {method}"),
                ))
            }
        }
    }

    fn close(&self, conn: u64) {
        if let Some(c) = self.get(conn) {
            c.close(1000);
        }
    }

    fn is_open(&self, conn: u64) -> bool {
        self.get(conn).is_some_and(|c| c.open())
    }

    fn connections(&self, app: &str) -> usize {
        self.of(app).len()
    }

    fn app(&self, app: &str) -> Option<(String, Vec<Grant>)> {
        self.apps.get(app).map(|a| (a.name, a.grants))
    }

    fn forget(&self, app: &str) {
        for c in self.of(app) {
            c.close(1000);
        }
        for m in self
            .modules
            .get()
            .into_iter()
            .flatten()
            .filter_map(Weak::upgrade)
        {
            m.removed(app);
        }
    }
}
