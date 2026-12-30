//! Running one: started again when it ends, until it is stopped or ends too often.

use super::log::Lines;
use super::*;
use std::collections::VecDeque;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};

/// This many ends within `Times::window`: it is failed.
pub(super) const ENDS: usize = 5;
/// Pings it leaves unanswered, one every 30 s, until that is told; and until it is ended. One that is only busy has
/// minutes: nobody can tell it from one that hangs.
const QUIET: u32 = 3;
const HANGS: u32 = 20;
/// The end of what it wrote to stderr, kept to say why it ended.
const TAIL: usize = 600;

impl Extensions {
    /// Runs it again and again, until it is stopped or ends too often.
    pub(super) fn keep(&self, name: &str, to: &Sender<Msg>, rx: &Receiver<Msg>) {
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
            if began.elapsed() >= self.times.window {
                pauses = 1;
            }
            let pause = self.times.pause * pauses;
            let mut back = None;
            if let Some(ext) = self.lock().all.get_mut(name) {
                ext.last_error = Some(Trouble::now(why.clone()));
                ext.log.say(&if failed {
                    format!("it ended {ENDS} times in a short time, and isn't started again")
                } else {
                    format!("it starts again in {} s", pause.as_secs())
                });
                let is = if failed { Is::Failed } else { Is::Starting };
                self.turn(ext, is, Some(why));
                back = (failed && ext.trial).then_some(ext.run);
            }
            if failed {
                // not from here: what puts it back waits for this thread to end
                if let (Some(run), Some(me)) = (back, self.me.upgrade()) {
                    let name = name.to_string();
                    std::thread::spawn(move || me.go_back(&name, run));
                }
                return;
            }
            let until = Instant::now() + pause;
            pauses = (pauses * 2).min(60);
            loop {
                match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                    Ok(Msg::Stop(_)) => return,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        }
    }

    /// One run of it, from start to end. Why it ended; None: it was stopped.
    fn once(&self, name: &str, to: &Sender<Msg>, rx: &Receiver<Msg>) -> Option<String> {
        let token = safe::token();
        let (record, url, log) = {
            let mut st = self.lock();
            let url = st.url.clone();
            let ext = st.all.get_mut(name)?;
            ext.token = Some(safe::hash(&token));
            ext.run += 1;
            ext.log
                .say(&format!("version {} starts", ext.record.version));
            (ext.record.clone(), url, ext.log.clone())
        };
        let started = self.spawn(&record, &url, &token, to, &log);
        let mut why = None;
        let mut stopped = false;
        match started {
            Err(e) => {
                let e = format!("it can't be started: {e}");
                log.say(&e);
                why = Some(e);
            }
            Ok(tree) => {
                let mut until = Instant::now() + self.times.hello;
                let mut connected = false;
                let mut since = Instant::now();
                loop {
                    let wait = if connected {
                        self.times.look
                    } else {
                        until.saturating_duration_since(Instant::now())
                    };
                    match rx.recv_timeout(wait) {
                        Ok(Msg::Conns) => {
                            let now = self
                                .lock()
                                .all
                                .get(name)
                                .is_some_and(|e| !e.conns.is_empty());
                            if connected && !now {
                                until = Instant::now() + self.times.hello;
                            }
                            if now && !connected {
                                since = Instant::now();
                            }
                            connected = now;
                        }
                        Ok(Msg::Ended(how)) => {
                            why.get_or_insert(how);
                            break;
                        }
                        Ok(Msg::Stop(how)) => {
                            // the daemon that stops says it to all, and then to each
                            if how == Stop::Warned && !stopped {
                                self.warn(name, &token, &log);
                            }
                            stopped = true;
                            tree.kill();
                        }
                        Err(RecvTimeoutError::Disconnected) => {
                            stopped = true;
                            tree.kill();
                        }
                        Err(RecvTimeoutError::Timeout) if connected && self.answers(name) => {
                            if since.elapsed() > self.times.settle {
                                self.settled(name);
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            let late = if connected {
                                "it didn't answer for minutes, and was ended"
                            } else {
                                "it didn't say hello in time"
                            };
                            if why.is_none() {
                                log.say(late);
                                why = Some(late.into());
                            }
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

    /// Tells it that it is about to be ended, and waits for it to be done, not for long. One that doesn't know the
    /// request says so at once.
    fn warn(&self, name: &str, token: &str, log: &Log) {
        let conn = {
            let st = self.lock();
            st.all.get(name).and_then(|e| e.conns.last().copied())
        };
        let Some(conn) = conn.filter(|c| self.ctx.out.unanswered(*c) < QUIET) else {
            return;
        };
        let max = self.times.finish;
        let ms = json!({ "ms": max.as_millis() as u64 });
        let done = self.ctx.out.request(conn, "extension.stopping", ms, max);
        match done {
            Err(e) if e.kind == ErrorKind::Timeout => {
                log.say("it is ended before it was done stopping");
            }
            Err(e) if e.kind == ErrorKind::Internal => {
                let why = e.message.replace(token, "***");
                log.say(&format!("it failed as it stopped: {why}"));
            }
            _ => {}
        }
    }

    /// It has run for a while: the version before it goes.
    fn settled(&self, name: &str) {
        let trial = self.lock().all.get(name).is_some_and(|e| e.trial);
        if !trial {
            return;
        }
        self.settle(name);
        // not from here: who holds `ops` may wait for this thread to end
        if let Some(me) = self.me.upgrade() {
            std::thread::spawn(move || {
                let _op = me.ops.take();
                me.starts_at_login(None);
            });
        }
    }

    /// Looks whether it still answers, and tells when that changes. False: it hangs.
    fn answers(&self, name: &str) -> bool {
        let mut st = self.lock();
        let Some(ext) = st.all.get_mut(name).filter(|e| e.is == Is::Running) else {
            return true;
        };
        let quiet = ext.conns.iter().map(|c| self.ctx.out.unanswered(*c));
        let quiet = quiet.min().unwrap_or(0);
        if quiet >= HANGS {
            return false;
        }
        match (quiet >= QUIET, ext.error.is_some()) {
            (true, false) => {
                let why = "it doesn't answer: it is busy, or hangs";
                ext.log.say(why);
                ext.last_error = Some(Trouble::now(why.into()));
                self.turn(ext, Is::Running, Some(why.into()));
            }
            (false, true) => {
                ext.log.say("it answers again");
                self.turn(ext, Is::Running, None);
            }
            _ => {}
        }
        true
    }

    /// Starts its program. `to` hears when it has ended.
    fn spawn(
        &self,
        r: &Record,
        url: &str,
        token: &str,
        to: &Sender<Msg>,
        log: &Arc<Log>,
    ) -> std::io::Result<Arc<tree::Tree>> {
        let place = self.dir.join(&r.name);
        // "node" is looked for in PATH; "bin/tool" is in its folder
        let program = Path::new(&r.command[0]);
        let program = if program.components().count() > 1 {
            place.join(program)
        } else {
            program.into()
        };
        let data = data(&self.dir, &r.name);
        safe::create_dir(&data)?;
        let mut cmd = Command::new(program);
        cmd.args(&r.command[1..])
            .current_dir(&place)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd.env_clear()
            .envs(crate::env::user())
            .env("DAEPILOT_URL", url)
            .env("DAEPILOT_EXTENSION", &r.name)
            .env("DAEPILOT_DATA", &data)
            .env("DAEPILOT_TOKEN", token);
        let (mut child, tree) = tree::spawn(&mut cmd)?;
        let tree = Arc::new(tree);
        let (read, done) = channel::<()>();
        let tail: Arc<Mutex<String>> = Arc::default();
        let pipes: [(_, Option<Box<dyn Read + Send>>); 2] = [
            (log::OUT, child.stdout.take().map(|p| Box::new(p) as _)),
            (log::ERR, child.stderr.take().map(|p| Box::new(p) as _)),
        ];
        for (from, pipe) in pipes {
            let (log, tail, read) = (log.clone(), tail.clone(), read.clone());
            let mut lines = Lines::new(token);
            std::thread::spawn(move || {
                let Some(mut pipe) = pipe else { return };
                let keep = |lines: Vec<String>| {
                    log.add(from, &lines);
                    if from == log::ERR {
                        add_to_tail(&mut tail.lock().unwrap(), &lines);
                    }
                };
                let mut buf = [0; 16 * 1024];
                while let Some(n) = pipe.read(&mut buf).ok().filter(|n| *n > 0) {
                    keep(lines.take(&buf[..n]));
                }
                keep(lines.end());
                drop(read);
            });
        }
        drop(read);
        let (own, to, log) = (tree.clone(), to.clone(), log.clone());
        std::thread::spawn(move || {
            let how = own
                .wait(&mut child)
                .map_or_else(|e| e.to_string(), |s| s.to_string());
            // everything it wrote; not forever: something that got away may hold the pipe
            let _ = done.recv_timeout(Duration::from_secs(1));
            let how = format!("it ended ({how})");
            log.say(&how);
            let said = tail.lock().unwrap().trim().to_string();
            let colon = if said.is_empty() { "" } else { ": " };
            let _ = to.send(Msg::Ended(format!("{how}{colon}{said}")));
        });
        Ok(tree)
    }
}

fn add_to_tail(tail: &mut String, lines: &[String]) {
    for line in lines {
        tail.push_str(line);
        tail.push('\n');
    }
    let over = tail.len().saturating_sub(TAIL);
    let over = (over..).find(|i| tail.is_char_boundary(*i)).unwrap_or(0);
    tail.drain(..over);
}
