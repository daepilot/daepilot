//! The daemon's side of docs/protocol.md, as far as an app sees it: hello, consent, tasks, processes and approvals. It
//! runs what it's asked to; it checks no executables and shows no dialog.

mod tasks;

use super::apart;
use crate::home;
use crate::ws;
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use daepilot_protocol::{
    AnsweredBy, Approval, ApprovalAsk, CLOSE_STOPPED, CMD_QUOTE, Choice, End, ErrorKind, Failure,
    Grant, PROTOCOL, Process, ProcessStart, Terminal, is_env_name, line_for_cmd, proof,
};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};
pub use tasks::{Tasks, known};

pub const LEASE: Duration = Duration::from_millis(1200);
const KEEP_TERMINAL: usize = 1024 * 1024;
const KEEP_PIPE: usize = 8 * 1024 * 1024;

/// In place of a message: the user stops the daemon.
const STOPPED: &str = "";

type Answer = Result<Value, Failure>;

fn no(kind: ErrorKind) -> Failure {
    Failure::new(kind, format!("{kind:?}"))
}

struct Peer {
    out: mpsc::Sender<String>,
    stream: TcpStream,
    /// after its hello: the app, and what it holds
    app: Mutex<Option<(String, Vec<Grant>)>>,
}

struct Running {
    app: String,
    start: ProcessStart,
    id: String,
    pid: Option<u32>,
    input: Mutex<Option<Box<dyn Write + Send>>>,
    master: Option<Mutex<Box<dyn MasterPty + Send>>>,
    state: Mutex<Ran>,
    /// who has it killed
    ending: Mutex<Option<End>>,
}

/// What changes while it runs. One lock, so that output, exit and attaching have one order.
struct Ran {
    /// per stream: the offset of the oldest byte kept, and the bytes
    kept: Vec<(u64, Vec<u8>)>,
    /// a terminal's sizes, and where in its output each begins
    sizes: Vec<(u64, Terminal)>,
    attached: HashSet<u64>,
    /// since when no connection is attached
    alone: Instant,
    /// its code, and why
    ended: Option<(Option<i64>, End)>,
}

struct Prompt {
    approval: Approval,
    app: String,
    choice: Option<Choice>,
}

/// A yes of the person's. Copies of an app that connect together are one question: it is one for whoever asks the same
/// while who asked is still connected.
struct Yes {
    conn: u64,
    app: String,
    name: Value,
    grants: Vec<Grant>,
    token: String,
    at: Instant,
}

struct Shared {
    stop: AtomicBool,
    next: AtomicU64,
    daemon_token: String,
    tokens: Mutex<HashMap<String, (String, Vec<Grant>)>>,
    /// held while somebody is asked: one question at a time
    given: Mutex<Vec<Yes>>,
    peers: Mutex<HashMap<u64, Arc<Peer>>>,
    running: Mutex<HashMap<(String, String), Arc<Running>>>,
    prompts: Mutex<HashMap<String, Prompt>>,
    answered: Condvar,
    tasks: Tasks,
    home: PathBuf,
}

pub struct Fake {
    shared: Arc<Shared>,
    port: u16,
    threads: Vec<thread::JoinHandle<()>>,
}

impl Fake {
    pub fn serve(home: &Path, tasks: Tasks) -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            // no id is one that the daemon before it gave
            next: AtomicU64::new(now()),
            daemon_token: format!("{:016x}", ws::random()),
            tokens: Mutex::default(),
            given: Mutex::default(),
            peers: Mutex::default(),
            running: Mutex::default(),
            prompts: Mutex::default(),
            answered: Condvar::new(),
            tasks,
            home: home.into(),
        });
        // registered apps outlive a daemon
        if let Ok(text) = std::fs::read_to_string(home.join("apps.json")) {
            *shared.tokens.lock().unwrap() = serde_json::from_str(&text).unwrap();
        }
        home::write_token(&home.join("daemon.token"), &shared.daemon_token).unwrap();
        let info = json!({ "pid": std::process::id(), "port": port, "version": "0.0.0-fake", "protocol": PROTOCOL, "startedAt": now() });
        std::fs::write(home.join("daemon.json"), info.to_string()).unwrap();
        let s = shared.clone();
        let accepting = thread::spawn(move || {
            for stream in listener.incoming() {
                if s.stop.load(SeqCst) {
                    return;
                }
                let s = s.clone();
                if let Ok(stream) = stream {
                    thread::spawn(move || s.connection(stream));
                }
            }
        });
        let s = shared.clone();
        let tending = thread::spawn(move || {
            while !s.stop.load(SeqCst) {
                s.tend();
                thread::sleep(Duration::from_millis(50));
            }
        });
        Fake {
            shared,
            port,
            threads: vec![accepting, tending],
        }
    }

    pub fn remove(&self, app: &str) {
        self.shared.replace(app, None);
    }

    pub fn stop(self) {
        let s = &self.shared;
        s.stop.store(true, SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        let _ = std::fs::remove_file(s.home.join("daemon.json"));
        let running: Vec<_> = s.running.lock().unwrap().values().cloned().collect();
        thread::scope(|scope| {
            for r in &running {
                scope.spawn(|| r.kill(End::Daemon));
            }
        });
        s.tasks.interrupt();
        for p in s.peers.lock().unwrap().values() {
            let _ = p.out.send(STOPPED.into());
        }
        for t in self.threads {
            let _ = t.join();
        }
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

impl Shared {
    fn id(&self) -> u64 {
        self.next.fetch_add(1, SeqCst)
    }

    fn event(&self, conn: u64, method: &str, params: &Value) {
        if let Some(p) = self.peers.lock().unwrap().get(&conn) {
            let _ = p
                .out
                .send(json!({ "jsonrpc": "2.0", "method": method, "params": params }).to_string());
        }
    }

    /// To the connections of the app that hold `needs`.
    fn event_to_app(&self, app: &str, needs: Option<Grant>, method: &str, params: &Value) {
        let theirs = |p: &Peer| {
            let peer = p.app.lock().unwrap();
            peer.as_ref()
                .is_some_and(|(a, grants)| a == app && needs.is_none_or(|n| grants.contains(&n)))
        };
        let conns: Vec<u64> = self
            .peers
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p)| theirs(p))
            .map(|(c, _)| *c)
            .collect();
        conns.iter().for_each(|c| self.event(*c, method, params));
    }

    fn connection(self: Arc<Self>, stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            if line.trim().is_empty() {
                break;
            }
        }
        let mut writer = stream.try_clone().unwrap();
        let _ = writer.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n");
        let conn = self.id();
        let (out, queue) = mpsc::channel::<String>();
        thread::spawn(move || {
            for message in queue {
                if message == STOPPED {
                    let code = CLOSE_STOPPED.to_be_bytes();
                    let _ = writer.write_all(&ws::frame(ws::CLOSE, &code, None));
                    let _ = writer.shutdown(Shutdown::Both);
                    return;
                }
                if writer
                    .write_all(&ws::frame(ws::TEXT, message.as_bytes(), None))
                    .is_err()
                {
                    return;
                }
            }
        });
        let peer = Arc::new(Peer {
            out,
            stream,
            app: Mutex::new(None),
        });
        self.peers.lock().unwrap().insert(conn, peer.clone());
        let mut kept = vec![];
        while let Ok((ws::TEXT | ws::PONG, data)) = ws::read(&mut reader, &mut kept) {
            let Ok(v) = serde_json::from_slice::<Value>(&data) else {
                continue;
            };
            let method = v["method"].as_str().unwrap_or("").to_string();
            let reply = {
                let (peer, id) = (peer.clone(), v["id"].clone());
                move |answer: Answer| {
                    let message = match answer {
                        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                        Err(f) => json!({ "jsonrpc": "2.0", "id": id, "error": f.to_wire() }),
                    };
                    if !id.is_null() {
                        let _ = peer.out.send(message.to_string());
                    }
                }
            };
            let app = peer.app.lock().unwrap().clone();
            let Some((app, grants)) = app else {
                reply(self.before_hello(conn, &peer, &method, &v["params"]));
                continue;
            };
            let needs = match method.split_once('.') {
                Some(("process", _)) => Some(Grant::Process),
                Some(("task" | "agent", _)) => Some(Grant::Run),
                Some(("approval", what)) if what != "list" => Some(Grant::Process),
                _ => None,
            };
            if needs.is_some_and(|g| !grants.contains(&g)) {
                let why = format!("{method} needs a grant this app doesn't have");
                reply(Err(Failure::new(ErrorKind::Forbidden, why)));
                continue;
            }
            let slow = matches!(
                method.as_str(),
                "approval.wait" | "process.kill" | "process.stop" | "task.get"
            );
            let me = self.clone();
            let run = move || {
                if let Some(answer) = me.call(conn, &app, &method, &v["params"], &reply) {
                    reply(answer);
                }
            };
            if slow {
                drop(thread::spawn(run))
            } else {
                run()
            }
        }
        self.peers.lock().unwrap().remove(&conn);
        for r in self.running.lock().unwrap().values() {
            r.detach(conn);
        }
    }

    fn before_hello(&self, conn: u64, peer: &Peer, method: &str, p: &Value) -> Answer {
        match method {
            "daemon.prove" => {
                let port = peer.stream.local_addr().map_err(Failure::internal)?.port();
                let nonce = p["nonce"].as_str().unwrap_or("");
                let proof =
                    proof(&self.daemon_token, port, nonce).ok_or_else(|| no(ErrorKind::Invalid))?;
                Ok(json!({ "proof": proof }))
            }
            "hello" => {
                let app = p["app"].as_str().unwrap_or("").to_string();
                let tokens = self.tokens.lock().unwrap();
                let (token, grants) = tokens
                    .get(&app)
                    .ok_or_else(|| no(ErrorKind::Unauthorized))?;
                if p["token"] != json!(token) {
                    return Err(no(ErrorKind::Unauthorized));
                }
                *peer.app.lock().unwrap() = Some((app.clone(), grants.clone()));
                Ok(
                    json!({ "protocol": PROTOCOL, "version": "0.0.0-fake", "app": app, "grants": grants }),
                )
            }
            "app.register" => {
                if p["daemonToken"] != json!(self.daemon_token) {
                    return Err(no(ErrorKind::Unauthorized));
                }
                let grants: Vec<Grant> =
                    serde_json::from_value(p["grants"].clone()).map_err(Failure::invalid)?;
                let app = p["app"].as_str().unwrap_or("");
                let mut given = self.given.lock().unwrap();
                given.retain(|y| self.stands(y));
                let same = |y: &&Yes| {
                    let all = grants.iter().all(|g| y.grants.contains(g));
                    y.app == app && y.name == p["name"] && all
                };
                if let Some(y) = given.iter().find(same) {
                    return Ok(json!({ "token": y.token, "grants": y.grants }));
                }
                if !self.consent() {
                    let why = "the user said no";
                    return Err(Failure::new(ErrorKind::ConsentDenied, why));
                }
                let token = format!("{:016x}{:016x}", ws::random(), ws::random());
                self.replace(app, Some((token.clone(), grants.clone())));
                let answer = json!({ "token": token, "grants": grants });
                given.push(Yes {
                    conn,
                    app: app.into(),
                    name: p["name"].clone(),
                    grants,
                    token,
                    at: Instant::now(),
                });
                Ok(answer)
            }
            _ => Err(no(ErrorKind::Unauthorized)),
        }
    }

    fn stands(&self, y: &Yes) -> bool {
        let there = self.peers.lock().unwrap().contains_key(&y.conn);
        let tokens = self.tokens.lock().unwrap();
        let now = tokens.get(&y.app).map(|t| &t.0);
        there && now == Some(&y.token) && y.at.elapsed() < Duration::from_secs(10)
    }

    /// What an app was given, or that it was removed. Nobody keeps what was allowed before.
    fn replace(&self, app: &str, given: Option<(String, Vec<Grant>)>) {
        let mut tokens = self.tokens.lock().unwrap();
        match given {
            Some(given) => tokens.insert(app.into(), given),
            None => tokens.remove(app),
        };
        std::fs::write(self.home.join("apps.json"), json!(*tokens).to_string()).unwrap();
        drop(tokens);
        for peer in self.peers.lock().unwrap().values() {
            let its = peer.app.lock().unwrap();
            if its.as_ref().is_some_and(|(a, _)| a == app) {
                let _ = peer.stream.shutdown(Shutdown::Both);
            }
        }
    }

    /// What the person at the computer says.
    fn consent(&self) -> bool {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.home.join("daemon.log"));
        writeln!(log.unwrap(), "NOBODY WAS ASKED").unwrap();
        std::fs::read_to_string(self.home.join("consent")).is_ok_and(|t| t == "allow")
    }

    fn grants(&self, app: &str) -> Vec<Grant> {
        let tokens = self.tokens.lock().unwrap();
        tokens.get(app).map(|t| t.1.clone()).unwrap_or_default()
    }

    /// None: it answered already.
    fn call(
        self: &Arc<Self>,
        conn: u64,
        app: &str,
        method: &str,
        p: &Value,
        reply: &dyn Fn(Answer),
    ) -> Option<Answer> {
        let name = p["name"].as_str().unwrap_or("").to_string();
        let find = || {
            let key = (app.to_string(), name.clone());
            let found = self.running.lock().unwrap().get(&key).cloned();
            found
                .filter(|r| p["id"].as_str().is_none_or(|id| id == r.id))
                .ok_or_else(|| no(ErrorKind::NotFound))
        };
        let done = |r: Result<(), Failure>| r.map(|()| json!({}));
        Some(match method {
            "daemon.status" => {
                let busy = self
                    .running
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|r| r.runs())
                    .count();
                let connections = self.peers.lock().unwrap().len();
                Ok(
                    json!({ "version": "0.0.0-fake", "protocol": PROTOCOL, "pid": std::process::id(), "startedAt": 0,
                    "connections": connections, "busy": busy, "draining": false }),
                )
            }
            "process.start" => {
                let start = serde_json::from_value(p.clone()).map_err(Failure::invalid);
                match start.and_then(|start| self.start(conn, app, start)) {
                    Ok(r) => {
                        reply(Ok(json!({ "process": r.wire() })));
                        self.changed(&r);
                        return None;
                    }
                    Err(e) => Err(e),
                }
            }
            "process.open" => match find() {
                Ok(r) => {
                    r.open(self, conn, &p["from"], reply);
                    return None;
                }
                Err(e) => Err(e),
            },
            "process.detach" => done(find().map(|r| r.detach(conn))),
            "process.get" => find().map(|r| json!({ "process": r.wire() })),
            "process.list" => {
                let all = self.running.lock().unwrap();
                let mine: Vec<Process> = all
                    .iter()
                    .filter(|((a, _), _)| a == app)
                    .map(|(_, r)| r.wire())
                    .collect();
                Ok(json!({ "processes": mine }))
            }
            "process.write" => done(find().and_then(|r| r.write(&p["b64"]))),
            "process.resize" => done(find().and_then(|r| {
                r.resize(p)?;
                self.changed(&r);
                Ok(())
            })),
            "process.closeInput" => done(find().and_then(|r| match r.master {
                Some(_) => Err(no(ErrorKind::Invalid)),
                None => {
                    r.input.lock().unwrap().take();
                    Ok(())
                }
            })),
            // asked or killed is the same here: it's gone at once
            "process.stop" => find().map(|r| {
                r.kill(End::Stopped);
                json!({ "process": r.wire() })
            }),
            "process.kill" => done(find().and_then(|r| match r.kill(End::Killed) {
                true => Ok(()),
                false => Err(no(ErrorKind::Internal)),
            })),
            "process.forget" => done(find().and_then(|r| match r.runs() {
                true => Err(no(ErrorKind::Invalid)),
                false => {
                    self.running
                        .lock()
                        .unwrap()
                        .remove(&(app.to_string(), name.clone()));
                    Ok(())
                }
            })),
            "approval.ask" => serde_json::from_value(p.clone())
                .map_err(Failure::invalid)
                .map(|ask| {
                    let approval = self.ask(app, ask, None);
                    json!({ "approval": approval })
                }),
            "approval.wait" => {
                let id = p["id"].as_str().unwrap_or("");
                let max = Duration::from_millis(p["waitMs"].as_u64().unwrap_or(0));
                let choice = self.answer_to(id, max);
                let prompts = self.prompts.lock().unwrap();
                match prompts.get(id).is_some_and(|x| x.app == app) {
                    true => Ok(json!({ "choice": choice })),
                    false => Err(no(ErrorKind::NotFound)),
                }
            }
            "approval.answer" => match serde_json::from_value(p["choice"].clone()) {
                Ok(c @ (Choice::Allow | Choice::Always | Choice::Deny)) => {
                    done(self.resolve(app, &p["id"], c))
                }
                _ => Err(no(ErrorKind::Invalid)),
            },
            "approval.withdraw" => done(self.resolve(app, &p["id"], Choice::Withdrawn)),
            "approval.list" => {
                let prompts = self.prompts.lock().unwrap();
                let open = prompts
                    .values()
                    .filter(|x| x.app == app && x.choice.is_none());
                let mut open: Vec<_> = open.map(|x| &x.approval).collect();
                // the oldest first: they are numbered
                open.sort_by_key(|a| (a.id.len(), &a.id));
                Ok(json!({ "approvals": open }))
            }
            _ => self.task_call(app, method, p),
        })
    }

    fn changed(&self, r: &Running) {
        let params = json!({ "process": r.wire() });
        self.event_to_app(&r.app, Some(Grant::Process), "process.changed", &params);
    }

    fn ask(&self, app: &str, ask: ApprovalAsk, task: Option<String>) -> Approval {
        let approval = Approval {
            id: format!("a{}", self.id()),
            ask,
            task,
            answered_by: AnsweredBy::App,
            asked_at: now(),
        };
        let prompt = Prompt {
            approval: approval.clone(),
            app: app.into(),
            choice: None,
        };
        self.prompts
            .lock()
            .unwrap()
            .insert(approval.id.clone(), prompt);
        let params = json!({ "approval": approval });
        self.event_to_app(app, None, "approval.requested", &params);
        approval
    }

    /// Waits for the answer to a prompt for at most `max`.
    fn answer_to(&self, id: &str, max: Duration) -> Option<Choice> {
        let prompts = self.prompts.lock().unwrap();
        let unanswered =
            |m: &mut HashMap<String, Prompt>| m.get(id).is_some_and(|x| x.choice.is_none());
        let waited = self.answered.wait_timeout_while(prompts, max, unanswered);
        waited.unwrap().0.get(id)?.choice
    }

    fn resolve(&self, app: &str, id: &Value, choice: Choice) -> Result<(), Failure> {
        let mut prompts = self.prompts.lock().unwrap();
        let open = |x: &&mut Prompt| x.app == app && x.choice.is_none();
        let prompt = id.as_str().and_then(|id| prompts.get_mut(id)).filter(open);
        prompt.ok_or_else(|| no(ErrorKind::NotFound))?.choice = Some(choice);
        self.event_to_app(
            app,
            None,
            "approval.resolved",
            &json!({ "id": id, "choice": choice }),
        );
        self.answered.notify_all();
        Ok(())
    }

    /// Processes nobody holds on to end.
    fn tend(&self) {
        let running: Vec<_> = self.running.lock().unwrap().values().cloned().collect();
        for r in running.into_iter().filter(|r| !r.start.keep && r.runs()) {
            let alone = {
                let s = r.state.lock().unwrap();
                s.attached.is_empty() && s.alone.elapsed() > LEASE
            };
            if alone {
                thread::spawn(move || r.kill(End::Killed));
            }
        }
    }

    fn start(
        self: &Arc<Self>,
        conn: u64,
        app: &str,
        start: ProcessStart,
    ) -> Result<Arc<Running>, Failure> {
        let key = (app.to_string(), start.name.clone());
        let mut running = self.running.lock().unwrap();
        if running.get(&key).is_some_and(|r| r.runs()) {
            return Err(no(ErrorKind::Exists));
        }
        if start
            .folder
            .as_ref()
            .is_some_and(|f| !Path::new(f).is_absolute() || !Path::new(f).is_dir())
        {
            return Err(no(ErrorKind::Invalid));
        }
        let mut names = start
            .env
            .keys()
            .chain(start.base_env.iter().flat_map(|b| b.keys()));
        if !names.all(|n| is_env_name(n)) {
            return Err(no(ErrorKind::Invalid));
        }
        let mut command = start.command.clone();
        let line = line_for_cmd(&mut command);
        let mut env: BTreeMap<String, String> = start.base_env.clone().unwrap_or_else(|| {
            let own = apart::environment(&self.home).into_iter();
            own.filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
                .collect()
        });
        for (k, v) in &start.env {
            env.retain(|name, _| !(name == k || cfg!(windows) && name.eq_ignore_ascii_case(k)));
            env.extend(v.clone().map(|v| (k.clone(), v)));
        }
        if line {
            env.insert(CMD_QUOTE.0.into(), CMD_QUOTE.1.into());
        }
        let path = env.iter().find(|(k, _)| k.eq_ignore_ascii_case("PATH"));
        let path = path.map_or("", |(_, v)| v);
        let program = command.first().ok_or_else(|| no(ErrorKind::Invalid))?;
        let program = apart::find(program, path)
            .ok_or_else(|| Failure::invalid(format!("command: not found: {program}")))?;
        let folder = start.folder.clone().map(PathBuf::from);
        let folder = folder.unwrap_or_else(|| apart::user(&self.home));
        let id = format!("p{}", self.id());
        let state = |streams| {
            Mutex::new(Ran {
                kept: vec![(0, vec![]); streams],
                sizes: start.terminal.iter().map(|t| (0, t.clone())).collect(),
                attached: HashSet::from([conn]),
                alone: Instant::now(),
                ended: None,
            })
        };
        let made = if let Some(Terminal { cols, rows }) = start.terminal {
            let size = PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            };
            let pair = native_pty_system()
                .openpty(size)
                .map_err(Failure::internal)?;
            let mut cmd = CommandBuilder::new(&program);
            cmd.args(&command[1..]);
            cmd.env_clear();
            env.iter().for_each(|(k, v)| cmd.env(k, v));
            cmd.cwd(&folder);
            let child = pair.slave.spawn_command(cmd).map_err(Failure::invalid)?;
            drop(pair.slave);
            let out = pair.master.try_clone_reader().map_err(Failure::internal)?;
            let input = pair.master.take_writer().map_err(Failure::internal)?;
            let r = Arc::new(Running {
                app: app.into(),
                id,
                pid: child.process_id(),
                input: Mutex::new(Some(input)),
                master: Some(Mutex::new(pair.master)),
                state: state(1),
                ending: Mutex::new(None),
                start,
            });
            // the pseudo terminal's output stays open after the exit: what is on its way gets a moment
            self.read(&r, 0, out);
            let (s, x) = (self.clone(), r.clone());
            thread::spawn(move || {
                let code = x.reap(child);
                thread::sleep(Duration::from_millis(200));
                x.end(&s, code);
                s.changed(&x);
            });
            r
        } else {
            let mut cmd = Command::new(&program);
            cmd.args(&command[1..]).env_clear().envs(&env);
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            cmd.current_dir(&folder);
            #[cfg(windows)]
            std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
            let mut child = cmd.spawn().map_err(Failure::invalid)?;
            let r = Arc::new(Running {
                app: app.into(),
                id,
                pid: Some(child.id()),
                input: Mutex::new(
                    child
                        .stdin
                        .take()
                        .map(|i| Box::new(i) as Box<dyn Write + Send>),
                ),
                master: None,
                state: state(2),
                ending: Mutex::new(None),
                start,
            });
            let readers = [
                self.read(&r, 0, child.stdout.take().unwrap()),
                self.read(&r, 1, child.stderr.take().unwrap()),
            ];
            let (s, x) = (self.clone(), r.clone());
            thread::spawn(move || {
                let code = x.reap(Box::new(child));
                readers.into_iter().for_each(|t| drop(t.join()));
                x.end(&s, code);
                s.changed(&x);
            });
            r
        };
        running.insert(key, made.clone());
        Ok(made)
    }

    fn read(
        self: &Arc<Self>,
        r: &Arc<Running>,
        stream: usize,
        mut from: impl Read + Send + 'static,
    ) -> thread::JoinHandle<()> {
        let (s, r) = (self.clone(), r.clone());
        thread::spawn(move || {
            let mut buf = [0u8; 16 * 1024];
            while let Ok(n) = from.read(&mut buf) {
                if n == 0 {
                    return;
                }
                let mut data = buf[..n].to_vec();
                // ConPTY waits for this answer before it starts anything; the app never sees the question
                if r.master.is_some()
                    && let Some(at) = data.windows(4).position(|w| w == b"\x1b[6n")
                {
                    let _ = r
                        .input
                        .lock()
                        .unwrap()
                        .as_mut()
                        .map(|i| i.write_all(b"\x1b[1;1R"));
                    data.drain(at..at + 4);
                }
                r.output(&s, stream, &data);
            }
        })
    }
}

impl Running {
    fn runs(&self) -> bool {
        self.state.lock().unwrap().ended.is_none()
    }

    fn wire(&self) -> Process {
        let s = self.state.lock().unwrap();
        Process {
            name: self.start.name.clone(),
            id: self.id.clone(),
            pid: self.pid,
            command: self.start.command.clone(),
            folder: self.start.folder.clone(),
            terminal: s.sizes.last().map(|(_, size)| size.clone()),
            keep: self.start.keep,
            started_at: now(),
            running: s.ended.is_none(),
            exit_code: s.ended.and_then(|e| e.0),
            end: s.ended.map(|e| e.1),
            tree_gone: Some(s.ended.is_some()),
            attached: s.attached.len(),
            kept: s
                .kept
                .iter()
                .map(|(at, d)| [*at, at + d.len() as u64])
                .collect(),
        }
    }

    fn output(&self, shared: &Shared, stream: usize, data: &[u8]) {
        let mut s = self.state.lock().unwrap();
        let (start, kept) = &mut s.kept[stream];
        let at = *start + kept.len() as u64;
        kept.extend(data);
        let over = kept.len().saturating_sub(if self.master.is_some() {
            KEEP_TERMINAL
        } else {
            KEEP_PIPE
        });
        kept.drain(..over);
        *start += over as u64;
        let params = self.piece(stream, at, data, s.sizes.last().map(|(_, size)| size));
        s.attached
            .iter()
            .for_each(|c| shared.event(*c, "process.output", &params));
    }

    fn piece(&self, stream: usize, at: u64, data: &[u8], size: Option<&Terminal>) -> Value {
        let mut piece = json!({ "name": self.start.name, "id": self.id, "stream": stream, "at": at, "b64": B64.encode(data) });
        if let Some(size) = size {
            piece["size"] = json!(size);
        }
        piece
    }

    fn exit(&self, (code, end): (Option<i64>, End)) -> Value {
        json!({ "name": self.start.name, "id": self.id, "code": code, "end": end })
    }

    fn open(&self, shared: &Shared, conn: u64, from: &Value, reply: &dyn Fn(Answer)) {
        let mut wire = self.wire();
        let mut s = self.state.lock().unwrap();
        s.attached.insert(conn);
        wire.attached = s.attached.len();
        reply(Ok(json!({ "process": wire })));
        for (stream, (start, kept)) in s.kept.iter().enumerate() {
            let end = start + kept.len() as u64;
            let mut at = from[stream].as_u64().unwrap_or(0).clamp(*start, end);
            while at < end {
                let next = s.sizes.partition_point(|(from, _)| *from <= at);
                let until = s.sizes.get(next).map_or(end, |(from, _)| *from);
                let until = until.min(at + 64 * 1024).min(end);
                let part = &kept[(at - start) as usize..(until - start) as usize];
                let size = next.checked_sub(1).map(|i| &s.sizes[i].1);
                shared.event(conn, "process.output", &self.piece(stream, at, part, size));
                at = until;
            }
        }
        if let Some(ended) = s.ended {
            shared.event(conn, "process.exit", &self.exit(ended));
        }
    }

    fn end(&self, shared: &Shared, code: Option<i64>) {
        let mut s = self.state.lock().unwrap();
        let ended = (code, self.ending.lock().unwrap().unwrap_or(End::Exited));
        s.ended = Some(ended);
        let params = self.exit(ended);
        s.attached
            .iter()
            .for_each(|c| shared.event(*c, "process.exit", &params));
    }

    fn detach(&self, conn: u64) {
        let mut s = self.state.lock().unwrap();
        if s.attached.remove(&conn) && s.attached.is_empty() {
            s.alone = Instant::now();
        }
    }

    fn write(&self, b64: &Value) -> Result<(), Failure> {
        let data = B64
            .decode(b64.as_str().unwrap_or(""))
            .map_err(Failure::invalid)?;
        let mut input = self.input.lock().unwrap();
        let input = input.as_mut().ok_or_else(|| no(ErrorKind::Invalid))?;
        input
            .write_all(&data)
            .and_then(|()| input.flush())
            .map_err(Failure::internal)
    }

    fn resize(&self, to: &Value) -> Result<(), Failure> {
        let to: Terminal = serde_json::from_value(to.clone()).map_err(Failure::invalid)?;
        let master = self.master.as_ref().ok_or_else(|| no(ErrorKind::Invalid))?;
        {
            let mut s = self.state.lock().unwrap();
            let at = s.kept[0].0 + s.kept[0].1.len() as u64;
            s.sizes.push((at, to.clone()));
        }
        let _ = master.lock().unwrap().resize(PtySize {
            rows: to.rows,
            cols: to.cols,
            pixel_width: 0,
            pixel_height: 0,
        });
        Ok(())
    }

    /// Ends the process, not what that started: the tests' commands start nothing. Whether it's gone.
    fn kill(&self, why: End) -> bool {
        *self.ending.lock().unwrap() = Some(why);
        let began = Instant::now();
        while self.runs() && began.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(10));
        }
        !self.runs()
    }

    /// Its exit code, once it ended or was killed.
    fn reap(&self, mut child: Box<dyn Child + Send + Sync>) -> Option<i64> {
        loop {
            if let Some(status) = child.try_wait().ok()? {
                return Some(status.exit_code() as i32 as i64);
            }
            if self.ending.lock().unwrap().is_some() {
                let _ = child.kill();
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}
