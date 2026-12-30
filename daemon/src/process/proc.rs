//! One process of an app: its kept output, the connections attached to it, and its end.
//!
//! Every attached connection has a place in each stream, and one thread (`pump`) sends each connection what lies
//! between its place and the end. Opening again only sets the place, so what is replayed and what comes next are one
//! sequence without a gap or an overlap. The one that reads fastest sets the pace of the process. The others may fall
//! behind, up to what is kept: then they go on at the oldest kept byte.
//!
//! A terminal's output only reads right at the size it was written for, so that is kept with it.

use super::input::Input;
use super::spawn::{self, Started};
use super::tree::Tree;
use crate::module::Outbox;
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use daepilot_protocol::{End, Failure, Grant, Process, ProcessStart, Terminal};
use portable_pty::{MasterPty, PtySize};
use serde_json::json;
use std::collections::VecDeque;
use std::io::Read;
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Output kept per stream.
pub const KEEP_TERMINAL: usize = 1024 * 1024;
pub const KEEP_PIPE: usize = 8 * 1024 * 1024;
pub const KEEP_ENDED: usize = 1024 * 1024;
/// Less than `PIECE` waits this long for more, and an event carries at most `PIECE`.
const WINDOW: Duration = Duration::from_millis(16);
pub const PIECE: usize = 64 * 1024;
/// A stream isn't read further while every attached connection has more than this still to be sent: a single one never
/// misses anything. Far below what is kept.
const LAG: u64 = 256 * 1024;
/// A connection gets nothing more while this much is on its way to it. One that doesn't read at all is dropped by the
/// server.
const ON_ITS_WAY: usize = 4 * 1024 * 1024;
/// How long the last output may take once the process has ended: something it started may hold its output open.
const DRAIN: Duration = Duration::from_secs(2);
/// More than a pipe or a terminal holds of what a process wrote before it ended.
const LAST: u64 = 1024 * 1024;

/// How long things last once nobody needs them.
#[derive(Clone, Copy)]
pub struct Times {
    /// a process without `keep`, after its last connection
    pub lease: Duration,
    /// an ended process
    pub ended: Duration,
    /// an ended one with `keep`, with `KEEP_ENDED` of its output after `ended`: for the app to find, not only for the
    /// window that saw it
    pub kept: Duration,
}

impl Default for Times {
    fn default() -> Times {
        Times {
            lease: Duration::from_secs(10),
            ended: Duration::from_secs(10 * 60),
            // a weekend
            kept: Duration::from_secs(3 * 24 * 60 * 60),
        }
    }
}

struct Attached {
    conn: u64,
    /// per stream: the offset it gets next
    next: Vec<u64>,
    /// false until the answer to its `start` or `open` is on its way
    live: bool,
    told_exit: bool,
}

#[derive(Default)]
struct Stream {
    start: u64,
    data: VecDeque<u8>,
    /// a terminal's sizes, by where each begins: the oldest is that of the oldest byte
    sizes: VecDeque<(u64, Terminal)>,
}

impl Stream {
    fn end(&self) -> u64 {
        self.start + self.data.len() as u64
    }

    /// The size from here on.
    fn resized(&mut self, to: Terminal) {
        let at = self.end();
        self.sizes.retain(|(from, _)| *from < at);
        self.sizes.push_back((at, to));
    }

    /// The size what is at `at` was written for, and where the next one begins.
    fn size(&self, at: u64) -> (Option<&Terminal>, u64) {
        let next = self.sizes.partition_point(|(from, _)| *from <= at);
        let size = next.checked_sub(1).map(|i| &self.sizes[i].1);
        (size, self.sizes.get(next).map_or(u64::MAX, |s| s.0))
    }

    /// Adds `more` and drops what is over `keep`, but nothing from `needed` on, up to twice `keep`.
    fn add(&mut self, more: &[u8], keep: usize, needed: Option<u64>) {
        self.data.extend(more);
        let mut over = self.data.len().saturating_sub(keep);
        if let Some(n) = needed
            && self.data.len() <= 2 * keep
        {
            over = over.min(n.saturating_sub(self.start) as usize);
        }
        self.data.drain(..over);
        self.start += over as u64;
        while self.sizes.get(1).is_some_and(|s| s.0 <= self.start) {
            self.sizes.pop_front();
        }
    }

    fn copy(&self, from: u64, len: usize) -> Vec<u8> {
        let skip = (from - self.start) as usize;
        self.data.range(skip..skip + len).copied().collect()
    }
}

#[derive(Clone, Copy)]
struct Ended {
    at: Instant,
    code: Option<i64>,
    end: End,
}

#[derive(Default)]
struct State {
    streams: Vec<Stream>,
    attached: Vec<Attached>,
    /// the connection an event is being sent to right now
    sending: Option<u64>,
    /// since when nobody is attached
    alone: Option<Instant>,
    /// what the daemon did to end it, as long as it had not ended by itself
    ending: Option<End>,
    ended: Option<Ended>,
    /// all of the app's connections heard that it ended
    announced: bool,
    /// no longer listed: the pump ends once everyone has everything
    forgotten: bool,
}

enum Event {
    Output {
        stream: usize,
        at: u64,
        data: Vec<u8>,
        size: Option<Terminal>,
    },
    Exit(Ended),
}

impl State {
    fn ends(&self) -> Vec<u64> {
        self.streams.iter().map(Stream::end).collect()
    }

    /// What the live connection that has most of a stream still has to get of it.
    fn lag(&self, stream: usize) -> u64 {
        let end = self.streams[stream].end();
        self.attached
            .iter()
            .filter(|a| a.live)
            .map(|a| end - a.next[stream])
            .min()
            .unwrap_or(0)
    }

    /// Whether a stream isn't read further because every connection has too much of it still to get.
    fn held_back(&self) -> bool {
        (0..self.streams.len()).any(|s| self.lag(s) > LAG)
    }

    fn unsent(&self) -> bool {
        let ends = self.ends();
        let mut live = self.attached.iter().filter(|a| a.live);
        live.any(|a| a.next != ends || self.ended.is_some() && !a.told_exit)
    }

    /// The next event, and who gets it: what lies before `until`, or a full piece. Its place moves on. Connections
    /// that have no `room` are passed over, and who gets one has its next turn after the others.
    fn next(&mut self, until: &[u64], room: impl Fn(u64) -> bool) -> Option<(u64, Event)> {
        let turns = self.attached.iter_mut().enumerate();
        for (i, a) in turns.filter(|(_, a)| a.live && room(a.conn)) {
            let conn = a.conn;
            for (stream, s) in self.streams.iter().enumerate() {
                let at = a.next[stream].max(s.start);
                let unsent = (s.end() - at) as usize;
                if unsent > 0 && (at < until[stream] || unsent >= PIECE || self.ended.is_some()) {
                    let (size, until) = s.size(at);
                    let same = usize::try_from(until - at).unwrap_or(usize::MAX);
                    let data = s.copy(at, unsent.min(PIECE).min(same));
                    a.next[stream] = at + data.len() as u64;
                    let size = size.cloned();
                    let output = Event::Output {
                        stream,
                        at,
                        data,
                        size,
                    };
                    self.attached[i..].rotate_left(1);
                    return Some((conn, output));
                }
            }
            if let Some(ended) = self.ended
                && !a.told_exit
            {
                a.told_exit = true;
                return Some((conn, Event::Exit(ended)));
            }
        }
        None
    }

    fn remove(&mut self, conn: u64) {
        let had = !self.attached.is_empty();
        self.attached.retain(|a| a.conn != conn);
        if had && self.attached.is_empty() {
            self.alone = Some(Instant::now());
        }
    }
}

/// The state and its changes, apart from `Proc` so that a thread still reading holds nothing else.
#[derive(Default)]
struct Feed {
    state: Mutex<State>,
    changed: Condvar,
}

impl Feed {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn wait<'a>(&self, st: MutexGuard<'a, State>, until: Option<Instant>) -> MutexGuard<'a, State> {
        match until {
            Some(t) => {
                self.changed
                    .wait_timeout(st, t.saturating_duration_since(Instant::now()))
                    .unwrap()
                    .0
            }
            None => self.changed.wait(st).unwrap(),
        }
    }

    fn add(&self, stream: usize, data: &[u8], keep: usize) {
        let mut st = self.lock();
        while st.ended.is_none() && st.lag(stream) > LAG {
            st = self.wait(st, None);
        }
        // whatever something it started still prints comes after its exit: read, so it isn't stuck, but not kept
        if st.ended.is_none() {
            let needed = st.attached.iter().map(|a| a.next[stream]).min();
            st.streams[stream].add(data, keep, needed);
            self.changed.notify_all();
        }
    }
}

pub struct Proc {
    pub app: String,
    pub name: String,
    pub id: String,
    pub keep: bool,
    command: Vec<String>,
    folder: Option<String>,
    pid: Option<u32>,
    started_at: u64,
    tree: Option<Tree>,
    input: Arc<Input>,
    terminal: Mutex<Option<Terminal>>,
    /// None: not a terminal, or closed
    sizes: Mutex<Option<Sender<PtySize>>>,
    /// held while its app is told how it is: what is told last is how it is now
    telling: Mutex<()>,
    feed: Arc<Feed>,
}

/// ConPTY asks where the cursor is and starts nothing until someone answers.
const CURSOR_QUESTION: &[u8] = b"\x1b[6n";
const CURSOR_ANSWER: &[u8] = b"\x1b[1;1R";

/// Reads a stream to its end.
fn read(mut from: impl Read, mut each: impl FnMut(&[u8])) {
    let mut buf = vec![0; PIECE];
    loop {
        match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => each(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

/// Holds a terminal's own end: resizes it, and closes it once the sender is gone. On its own thread, since a stuck
/// terminal may block either.
fn hold_terminal(master: Box<dyn MasterPty + Send>, feed: Arc<Feed>) -> Sender<PtySize> {
    let (tx, sizes) = channel::<PtySize>();
    thread::spawn(move || {
        while let Ok(size) = sizes.recv() {
            let size = sizes.try_iter().last().unwrap_or(size);
            let (cols, rows) = (size.cols, size.rows);
            // before the program can write anything for it
            feed.lock().streams[0].resized(Terminal { cols, rows });
            let _ = master.resize(size);
        }
    });
    tx
}

impl Proc {
    /// Starts it with `conn` attached. `pump` has to run on a thread of its own.
    pub fn start(app: &str, req: &ProcessStart, conn: u64) -> Result<Arc<Proc>, Failure> {
        let mut id = [0; 8];
        getrandom::fill(&mut id).map_err(Failure::internal)?;
        let Started {
            pid,
            tree,
            input,
            outs,
            wait,
            master,
        } = spawn::start(req)?;

        let feed = Arc::new(Feed::default());
        {
            let mut st = feed.lock();
            st.streams.resize_with(outs.len(), Stream::default);
            if let Some(size) = &req.terminal {
                st.streams[0].resized(size.clone());
            }
            st.attached.push(Attached {
                conn,
                next: vec![0; outs.len()],
                live: false,
                told_exit: false,
            });
        }
        let input = Arc::new(Input::new(input));
        let keep = if master.is_some() {
            KEEP_TERMINAL
        } else {
            KEEP_PIPE
        };
        let (done, drained) = channel::<()>();
        for (stream, out) in outs.into_iter().enumerate() {
            let (feed, input, done) = (feed.clone(), input.clone(), done.clone());
            let mut asks = cfg!(windows) && master.is_some();
            thread::spawn(move || {
                read(out, |data| {
                    if asks
                        && let Some(i) = data
                            .windows(CURSOR_QUESTION.len())
                            .position(|w| w == CURSOR_QUESTION)
                    {
                        // left out, so no terminal that shows the output answers a second time
                        asks = false;
                        let _ = input.write(CURSOR_ANSWER.into());
                        feed.add(
                            stream,
                            &[&data[..i], &data[i + CURSOR_QUESTION.len()..]].concat(),
                            keep,
                        );
                    } else {
                        feed.add(stream, data, keep);
                    }
                });
                drop(done);
            });
        }
        drop(done);

        let proc = Arc::new(Proc {
            app: app.into(),
            name: req.name.clone(),
            id: id.iter().map(|b| format!("{b:02x}")).collect(),
            keep: req.keep,
            command: req.command.clone(),
            folder: req.folder.clone(),
            pid,
            started_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            tree,
            input,
            terminal: Mutex::new(req.terminal.clone()),
            sizes: Mutex::new(master.map(|m| hold_terminal(m, feed.clone()))),
            telling: Mutex::default(),
            feed,
        });
        let p = proc.clone();
        thread::spawn(move || {
            let code = wait();
            // what is asked from here on didn't end it
            let end = p.feed.lock().ending.unwrap_or(End::Exited);
            // on unix its number may soon be another's
            p.tree_gone();
            // ConPTY keeps the output open after the process: closing it brings the last of it, then the end
            p.sizes.lock().unwrap().take();
            // the senders are only ever dropped, by the readers at the end of their streams
            let written = |st: &State| st.ends().iter().sum::<u64>();
            let (before, mut held) = {
                let st = p.feed.lock();
                (written(&st), st.held_back())
            };
            while let Err(RecvTimeoutError::Timeout) = drained.recv_timeout(DRAIN) {
                let st = p.feed.lock();
                // held back by a connection without room. Not forever: what still writes may be something it started
                let still = st.held_back();
                if !(held || still) || written(&st) - before > LAST {
                    break;
                }
                held = still;
            }
            p.input.close();
            let at = Instant::now();
            p.feed.lock().ended = Some(Ended { at, code, end });
            p.feed.changed.notify_all();
        });
        Ok(proc)
    }

    /// Sends the attached connections their events, and ends what nobody needs any more. Returns once the process is
    /// forgotten, or (true) when its time is up and it should be. `ended` is called once it has ended.
    pub fn pump(&self, out: &dyn Outbox, times: Times, ended: impl Fn()) -> bool {
        let mut st = self.feed.lock();
        let mut until = vec![0; st.streams.len()];
        let mut last: Option<Instant> = None;
        let (mut killed, mut cut) = (false, false);
        loop {
            if st.ended.is_some() && !st.announced {
                drop(st);
                self.changed(out);
                ended();
                st = self.feed.lock();
                st.announced = true;
                self.feed.changed.notify_all();
            }
            let now = Instant::now();
            let due = last.map_or(now, |l| l + WINDOW);
            if due <= now && st.unsent() {
                (until, last) = (st.ends(), Some(now));
            }
            // without room for what is unsent it is tried again after `WINDOW`
            if let Some((conn, event)) = st.next(&until, |c| out.waiting(c) < ON_ITS_WAY) {
                st.sending = Some(conn);
                drop(st);
                let there = self.send(out, conn, event);
                st = self.feed.lock();
                st.sending = None;
                if !there {
                    st.remove(conn);
                }
                self.feed.changed.notify_all();
                continue;
            }
            if st.forgotten && !st.unsent() {
                return false;
            }
            let end = match (st.ended, st.alone) {
                (Some(e), _) if self.keep && cut => Some(e.at + times.kept),
                (Some(e), _) => Some(e.at + times.ended),
                (None, Some(since)) if !self.keep && !killed => Some(since + times.lease),
                _ => None,
            };
            if end.is_some_and(|e| e <= now) {
                if st.ended.is_some() {
                    if !self.keep || cut {
                        return true;
                    }
                    cut = true;
                    for s in &mut st.streams {
                        s.add(&[], KEEP_ENDED, None);
                        s.data.shrink_to_fit();
                    }
                    continue;
                }
                killed = true;
                drop(st);
                self.end_tree(End::Killed);
                st = self.feed.lock();
                continue;
            }
            let wake = [st.unsent().then_some(due), end]
                .into_iter()
                .flatten()
                .min();
            st = self.feed.wait(st, wake);
        }
    }

    /// Tells all of the app's connections what it is now, whether they are attached to it or not.
    pub fn changed(&self, out: &dyn Outbox) {
        let _one = self.telling.lock().unwrap();
        out.to_app(
            &self.app,
            Some(Grant::Process),
            "process.changed",
            json!({ "process": self.info() }),
        );
    }

    fn send(&self, out: &dyn Outbox, conn: u64, event: Event) -> bool {
        let (name, id) = (&self.name, &self.id);
        match event {
            Event::Output {
                stream,
                at,
                data,
                size,
            } => {
                let mut params = json!({ "name": name, "id": id, "stream": stream, "at": at, "b64": B64.encode(data) });
                if let Some(size) = size {
                    params["size"] = json!(size);
                }
                out.to_conn(conn, "process.output", params)
            }
            Event::Exit(Ended { code, end, .. }) => out.to_conn(
                conn,
                "process.exit",
                json!({ "name": name, "id": id, "code": code, "end": end }),
            ),
        }
    }

    /// The state once no event is on its way to `conn`: nothing sent for its old place comes after what is done next.
    fn settled(&self, conn: u64) -> MutexGuard<'_, State> {
        let mut st = self.feed.lock();
        while st.sending == Some(conn) {
            st = self.feed.wait(st, None);
        }
        st
    }

    /// Attaches `conn` from the offsets in `from` on. It gets nothing before `go_live`.
    pub fn attach(&self, conn: u64, from: &[u64]) -> Result<(), Failure> {
        let mut st = self.settled(conn);
        if from.len() > st.streams.len() {
            return Err(Failure::invalid(format!(
                "from has {} streams, {} has {}",
                from.len(),
                self.name,
                st.streams.len()
            )));
        }
        let place = |(i, s): (usize, &Stream)| {
            from.get(i)
                .map_or(s.start, |f| (*f).clamp(s.start, s.end()))
        };
        let next = st.streams.iter().enumerate().map(place).collect();
        st.attached.retain(|a| a.conn != conn);
        st.attached.push(Attached {
            conn,
            next,
            live: false,
            told_exit: false,
        });
        st.alone = None;
        Ok(())
    }

    pub fn go_live(&self, conn: u64) {
        let mut st = self.feed.lock();
        for a in st.attached.iter_mut().filter(|a| a.conn == conn) {
            a.live = true;
        }
        self.feed.changed.notify_all();
    }

    pub fn detach(&self, conn: u64) {
        self.settled(conn).remove(conn);
        self.feed.changed.notify_all();
    }

    /// `conn` has ended. Doesn't wait as `detach` does: the server may say so from within a send.
    pub fn lost(&self, conn: u64) {
        self.feed.lock().remove(conn);
        self.feed.changed.notify_all();
    }

    pub fn write(&self, data: Vec<u8>) -> Result<(), Failure> {
        self.input.write(data)
    }

    pub fn close_input(&self) -> Result<(), Failure> {
        if self.terminal.lock().unwrap().is_some() {
            return Err(Failure::invalid(format!(
                "{} is a terminal: its input can't be closed",
                self.name
            )));
        }
        self.input.close();
        Ok(())
    }

    /// False: it has that size already.
    pub fn resize(&self, to: Terminal) -> Result<bool, Failure> {
        let size = spawn::size(&to)?;
        let mut terminal = self.terminal.lock().unwrap();
        if terminal.is_none() {
            return Err(Failure::invalid(format!("{} is not a terminal", self.name)));
        }
        if *terminal == Some(to.clone()) {
            return Ok(false);
        }
        if let Some(sizes) = &*self.sizes.lock().unwrap() {
            let _ = sizes.send(size);
        }
        *terminal = Some(to);
        Ok(true)
    }

    pub fn running(&self) -> bool {
        self.feed.lock().ended.is_none()
    }

    /// Since when it has ended, and roughly the bytes it holds: its output, its words, its thread.
    pub fn ended(&self) -> Option<(Instant, usize)> {
        let st = self.feed.lock();
        let at = st.ended?.at;
        let output: usize = st.streams.iter().map(|s| s.data.len()).sum();
        let words: usize = self.command.iter().map(String::len).sum();
        Some((at, output + words + self.name.len() + 64 * 1024))
    }

    /// Kills whatever is left of its tree, without waiting for it.
    pub fn end_tree(&self, why: End) {
        self.feed.lock().ending = Some(why);
        if let Some(t) = &self.tree {
            t.kill();
        }
    }

    /// Asks it to end and waits until it has, with nothing left. False: not within `max`, or it can't be asked.
    pub fn stop(&self, max: Duration) -> bool {
        self.feed.lock().ending = Some(End::Stopped);
        let asked = self.running() && self.tree.as_ref().is_some_and(Tree::ask);
        // a batch file asks whether it should end, and takes the end of its input for a yes
        if cfg!(windows) && asked && self.terminal.lock().unwrap().is_none() {
            self.input.close();
        }
        self.ends(if asked { max } else { Duration::ZERO }, || ())
    }

    /// Kills its tree and waits until it has ended with nothing left. False: not within `max`.
    pub fn kill(&self, why: End, max: Duration) -> bool {
        // again each time: a process may have been started meanwhile
        self.ends(max, || self.end_tree(why))
    }

    /// Waits until it has ended with nothing left, doing `each` time and again. False: not within `max`.
    fn ends(&self, max: Duration, each: impl Fn()) -> bool {
        let until = Instant::now() + max;
        loop {
            each();
            let step = Instant::now() + Duration::from_millis(10);
            let mut st = self.feed.lock();
            while st.ended.is_none() && Instant::now() < step {
                st = self.feed.wait(st, Some(step));
            }
            let ended = st.ended.is_some();
            drop(st);
            if ended && self.tree_gone() != Some(false) {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            if ended {
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn tree_gone(&self) -> Option<bool> {
        self.tree.as_ref().and_then(Tree::gone)
    }

    /// It is no longer listed.
    pub fn forget(&self) {
        self.feed.lock().forgotten = true;
        self.feed.changed.notify_all();
    }

    /// Waits, for at most `max`, until every connection was sent all there is about its end.
    pub fn told(&self, max: Duration) {
        let until = Instant::now() + max;
        let mut st = self.feed.lock();
        while (!st.announced || st.unsent() || st.sending.is_some()) && Instant::now() < until {
            st = self.feed.wait(st, Some(until));
        }
    }

    pub fn info(&self) -> Process {
        let tree_gone = self.tree_gone();
        let terminal = self.terminal.lock().unwrap().clone();
        let st = self.feed.lock();
        Process {
            name: self.name.clone(),
            id: self.id.clone(),
            pid: self.pid,
            command: self.command.clone(),
            folder: self.folder.clone(),
            terminal,
            keep: self.keep,
            started_at: self.started_at,
            running: st.ended.is_none(),
            exit_code: st.ended.and_then(|e| e.code),
            end: st.ended.map(|e| e.end),
            tree_gone,
            attached: st.attached.len(),
            kept: st.streams.iter().map(|s| [s.start, s.end()]).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_go_with_the_output_they_are_for() {
        let size = |cols| Terminal { cols, rows: 24 };
        let mut s = Stream::default();
        s.resized(size(1));
        s.resized(size(2));
        // nothing was written for the first
        assert_eq!(s.size(0), (Some(&size(2)), u64::MAX));
        s.add(&[0; 10], 15, None);
        s.resized(size(3));
        s.add(&[0; 10], 15, None);
        assert_eq!(s.size(5), (Some(&size(2)), 10));
        s.add(&[0; 10], 15, None);
        assert_eq!(s.size(15), (Some(&size(3)), u64::MAX));
    }
}
