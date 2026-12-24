//! Running one: started again when it ends, until it is stopped or ends too often.

use super::*;
use std::collections::VecDeque;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};

/// This many ends within `Times::window`: it is failed.
pub(super) const ENDS: usize = 5;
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
        cmd.env_clear()
            .envs(crate::env::user())
            .env("DAEPILOT_URL", url)
            .env("DAEPILOT_EXTENSION", &r.name)
            .env("DAEPILOT_TOKEN", token);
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
