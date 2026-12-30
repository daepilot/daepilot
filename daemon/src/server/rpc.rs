//! One connection: who it is, what it may do, and its requests in their order.

use super::apps::{NAME_MAX, valid_id, valid_name};
use super::hub::Conn;
use super::questions::{Given, Wish};
use super::ws::{self, End, Message};
use super::{Counted, Server, VERSION, dashboard, files, lock, spawn};
use crate::module::{Caller, Kind, Opens, Outbox, Question, Way, Who};
use crate::{peer, safe};
use daepilot_protocol::{CLOSE_REMOVED, ErrorKind, Failure, Grant, PROTOCOL};
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::{Value, json};
use std::io::{BufReader, Read};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The server's own methods after `hello`.
pub const OWN: [&str; 5] = [
    "daemon.status",
    "daemon.stop",
    "app.list",
    "app.remove",
    "dashboard.open",
];
const BEFORE_HELLO: [&str; 4] = ["daemon.prove", "hello", "app.register", "device.pair"];
/// Refused while draining, as `app.register` is.
const NEW_WORK: [&str; 4] = [
    "process.start",
    "task.run",
    "task.runReadOnly",
    "extension.start",
];
/// They ask the person, do who knows what, or end what kept the daemon from its update: nobody can just call them again,
/// so that waits until they are answered. For new work too.
const NOT_TWICE: [&str; 6] = [
    "extension.install",
    "extension.call",
    "remote.enable",
    "process.stop",
    "process.kill",
    "task.cancel",
];

/// Connections waiting for their `hello`, by `Way`, and the largest message of one.
const STRANGERS_MAX: [usize; 4] = [256, 32, 32, 32];
const STRANGER_MESSAGE_MAX: usize = 64 * 1024;
/// How long a refused `device.pair` takes.
const REFUSED: Duration = Duration::from_secs(1);
/// Refusals in the log per minute, for all who come over the network.
const REFUSALS_MAX: usize = 10;
/// Connections of one app, one device, one extension: each has threads and a queue.
const CONNECTIONS_MAX: usize = 64;

type Answer = Result<Value, Failure>;

/// Counts something for as long as it's kept.
struct Count<'a>(&'a AtomicUsize);

impl Count<'_> {
    fn of(n: &AtomicUsize, max: usize) -> Option<Count<'_>> {
        let before = n.fetch_add(1, Ordering::SeqCst);
        let c = Count(n);
        (before < max).then_some(c)
    }
}

impl Drop for Count<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct From<'a>(&'a Conn);

impl Read for From<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.receive(buf)
    }
}

/// Serves a connection until it ends. `opens` makes its handshake.
pub fn speak(server: &Arc<Server>, opens: Opens, way: Way) {
    let from = way as usize;
    let mut stranger = Count::of(&server.strangers[from], STRANGERS_MAX[from]);
    if stranger.is_none() {
        return;
    }
    let Ok(socket) = opens(server.limits.write) else {
        return;
    };
    let Ok(conn) = server.hub.add(socket, way != Way::Here) else {
        return;
    };
    if server.stopping() {
        conn.close(server.goodbye());
    }
    let mut from = ws::Reader::new(BufReader::new(From(&conn)), STRANGER_MESSAGE_MAX, true);
    let code = loop {
        let got = from.read();
        // it may have lost its rights while this was on its way
        if !conn.open() {
            break 1000;
        }
        conn.hear();
        match got {
            Ok(Message::Text(t)) => {
                message(server, &conn, &t);
                if conn.caller().is_some() {
                    from.max = ws::MESSAGE_MAX;
                    stranger = None;
                }
            }
            Ok(Message::Ping(data)) => {
                conn.push(Arc::new(ws::pong(&data)));
            }
            Ok(Message::Pong | Message::Binary(_)) => {}
            Ok(Message::Close) | Err(End::Gone) => break 1000,
            Err(End::Bad(code)) => break code,
        }
    };
    drop(stranger);
    conn.close(code);
    server.hub.remove(conn.id);
    if let Some(who) = conn.caller() {
        // each part once its own calls are through; one that waits in another part doesn't hold it up
        let mut left = (0..server.modules.len()).collect();
        while let Some(i) = conn.next_done(&mut left) {
            guard(server, "gone", || server.modules[i].gone(who));
        }
    }
}

/// What a message is about, also of one that is nested too deeply to be read.
#[derive(Deserialize)]
struct Outline {
    #[serde(default)]
    id: Value,
    method: Option<IgnoredAny>,
}

fn message(server: &Arc<Server>, conn: &Arc<Conn>, text: &str) {
    let refuse = |f: Failure| {
        conn.push(server.hub.answer(&Value::Null, &Err(f)));
    };
    let mut m = match safe::json(text.as_bytes()) {
        Ok(Value::Object(m)) => m,
        Ok(_) => return refuse(Failure::invalid("a message is one JSON object")),
        Err(e) => {
            let why = Err(Failure::invalid(format!("this can't be read: {e}")));
            // who waits for an answer is told all the same
            let id = match serde_json::from_str(text) {
                Ok(Outline { id, method: None }) => return conn.answered(&id, why),
                Ok(Outline { id, .. }) if id.is_string() || id.is_number() => id,
                _ => Value::Null,
            };
            conn.push(server.hub.answer(&id, &why));
            return;
        }
    };
    let id = m.remove("id");
    if id
        .as_ref()
        .is_some_and(|id| !id.is_string() && !id.is_number())
    {
        return refuse(Failure::invalid("an id is a string or a number"));
    }
    let method = match m.remove("method") {
        Some(Value::String(s)) => s,
        // an answer to a request of the daemon
        None if id.is_some() && (m.contains_key("result") || m.contains_key("error")) => {
            let answer = match m.remove("error") {
                Some(e) => Err(Failure::from_wire(&e)),
                None => Ok(m.remove("result").unwrap_or_default()),
            };
            return conn.answered(&id.unwrap_or_default(), answer);
        }
        _ => return refuse(Failure::invalid("no method")),
    };
    let params = m
        .remove("params")
        .filter(|p| !p.is_null())
        .unwrap_or_else(|| json!({}));

    let id = id.as_ref();
    let no = |f: Failure| reply(server, conn, id, &Err(f));
    let (module, slow) = match route(server, conn, &method) {
        Ok(r) => r,
        Err(f) => return no(f),
    };
    if slow {
        if !conn.slow_begins(module, &method) {
            return no(Failure::invalid("too many requests at once"));
        }
        let (s, c, i) = (server.clone(), conn.clone(), id.cloned());
        let started = spawn(move || {
            let _once = once(&s, &method);
            let answer = run(&s, &c, module, &method, params);
            reply(&s, &c, i.as_ref(), &answer);
            answered(&s, &c, module, &method, &answer);
            c.slow_ends(module);
        });
        if !started {
            conn.slow_ends(module);
            no(Failure::internal("no thread for it"));
        }
        return;
    }
    let _once = once(server, &method);
    // events its call causes go out after its answer
    if id.is_some() {
        conn.hold();
    }
    let answer = run(server, conn, module, &method, params);
    if let Some(id) = id {
        conn.release(server.hub.answer(id, &answer));
    }
    answered(server, conn, module, &method, &answer);
}

fn once<'a>(server: &'a Server, method: &str) -> Option<Counted<'a>> {
    let is = NOT_TWICE.contains(&method) || NEW_WORK.contains(&method);
    is.then(|| Counted::new(&server.once))
}

fn reply(server: &Server, conn: &Conn, id: Option<&Value>, answer: &Answer) {
    if let Some(id) = id {
        conn.push(server.hub.answer(id, answer));
    }
}

/// What follows an answer that is queued.
fn answered(
    server: &Arc<Server>,
    conn: &Conn,
    module: Option<usize>,
    method: &str,
    answer: &Answer,
) {
    let (Ok(result), Some(who)) = (answer, conn.caller()) else {
        return;
    };
    match (module, method) {
        (Some(i), _) => guard(server, method, || {
            server.modules[i].answered(who, method, result)
        }),
        (None, "hello") => server
            .modules
            .iter()
            .for_each(|m| guard(server, "came", || m.came(who))),
        (None, "daemon.stop") if server.stop_asked.load(Ordering::SeqCst) => server.stop_now(),
        (None, "daemon.stop") => server.watch(),
        _ => {}
    }
}

/// A part that panics doesn't take the others with it.
fn guard(server: &Server, what: &str, f: impl FnOnce()) {
    if catch_unwind(AssertUnwindSafe(f)).is_err() {
        files::log(&server.home, &format!("a part panicked in {what}"));
    }
}

/// Checks that the connection may call `method`. Which module has it (None: the server), and whether it runs on a
/// thread of its own.
fn route(server: &Server, conn: &Conn, method: &str) -> Result<(Option<usize>, bool), Failure> {
    let before = BEFORE_HELLO.contains(&method);
    let Some(who) = conn.caller() else {
        // over the network an app can't register, and which methods there are is nobody's business
        let known = before && !(conn.network && ["app.register", "daemon.prove"].contains(&method));
        return if known {
            Ok((None, method == "app.register"))
        } else {
            Err(unauthorized("say hello first"))
        };
    };
    if before {
        return Err(Failure::invalid(format!(
            "{method} is for a new connection"
        )));
    }
    let unknown = || Failure::new(ErrorKind::UnknownMethod, format!("no method {method}"));
    let (needs, module) = server.routes.get(method).ok_or_else(unknown)?;
    let forbidden = |why: String| Err(Failure::new(ErrorKind::Forbidden, why));
    let open = method == "daemon.status" || (method == "dashboard.open" && who.kind == Kind::App);
    if module.is_none() && !open && who.kind != Kind::Cli {
        return forbidden(format!("{method} is for the daepilot command"));
    }
    if let Some(g) = needs.filter(|g| !who.can(*g)) {
        return forbidden(format!(
            "{method} needs the grant {}",
            json!(g).as_str().unwrap_or("")
        ));
    }
    let slow = match module {
        Some(i) => server.modules[*i].slow(method),
        // one waits for the modules to clean up, one for a browser
        None => matches!(method, "app.remove" | "dashboard.open"),
    };
    Ok((*module, slow))
}

/// Runs a method `route` let through.
fn run(
    server: &Arc<Server>,
    conn: &Conn,
    module: Option<usize>,
    method: &str,
    params: Value,
) -> Answer {
    let call = || match (module, conn.caller()) {
        (Some(i), Some(who)) => {
            let _work = if NEW_WORK.contains(&method) {
                Some(server.start_work()?)
            } else {
                None
            };
            server.modules[i].call(who, method, params)
        }
        _ => match method {
            "daemon.prove" => prove(server, conn, params),
            "hello" => hello(server, conn, params),
            "app.register" => register(server, conn, params),
            "device.pair" => pair(server, conn, params),
            // only the command line is told the address
            "dashboard.open" if conn.caller().is_some_and(|w| w.kind == Kind::Cli) => {
                let url = dashboard::open(server).map_err(Failure::internal)?;
                Ok(json!({ "url": url }))
            }
            "dashboard.open" => dashboard::show(server).map(|()| json!({})),
            _ => own(server, method, params),
        },
    };
    catch_unwind(AssertUnwindSafe(call)).unwrap_or_else(|_| {
        files::log(&server.home, &format!("{method} panicked"));
        Err(Failure::internal(format!(
            "{method} failed inside the daemon"
        )))
    })
}

/// Does what the command line may, for the dashboard. `daemon.stop` only says so: the caller stops it.
pub fn act(server: &Arc<Server>, method: &str, params: Value) -> Answer {
    let who = Caller {
        conn: 0,
        app: String::new(),
        kind: Kind::Cli,
        grants: vec![Grant::Extension, Grant::Remote],
    };
    match server.routes.get(method) {
        Some((_, Some(i))) => server.modules[*i].call(&who, method, params),
        Some(_) => own(server, method, params),
        None => Err(Failure::new(
            ErrorKind::UnknownMethod,
            format!("no method {method}"),
        )),
    }
}

fn unauthorized(message: &str) -> Failure {
    Failure::new(ErrorKind::Unauthorized, message)
}

// ---- before hello ---------------------------------------------------------------------------------------------

#[derive(Deserialize)]
struct Prove {
    nonce: String,
}

fn prove(server: &Server, conn: &Conn, params: Value) -> Answer {
    let p: Prove = safe::params(params)?;
    let proof = safe::proof(&server.token, server.info.port, &p.nonce)
        .ok_or_else(|| Failure::invalid("nonce: not 32 bytes as base64url"))?;
    if conn.proved.swap(true, Ordering::SeqCst) {
        return Err(Failure::invalid("proved already"));
    }
    Ok(json!({ "proof": proof }))
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Client {
    name: String,
    version: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hello {
    protocol: u32,
    app: Option<String>,
    extension: Option<String>,
    device: Option<String>,
    token: Option<String>,
    daemon_token: Option<String>,
    #[serde(default)]
    client: Client,
}

fn hello(server: &Server, conn: &Conn, params: Value) -> Answer {
    let h: Hello = safe::params(params)?;
    // all it ever spoke: every app shares this daemon, and only some are new
    if !(1..=PROTOCOL).contains(&h.protocol) {
        let why = format!(
            "this daemon speaks protocol 1 to {PROTOCOL}, not {}",
            h.protocol
        );
        return Err(Failure::new(ErrorKind::Unsupported, why));
    }
    // as it's logged: a hidden character is longer there
    let client: String = safe::visible(&format!("{} {}", h.client.name, h.client.version))
        .chars()
        .take(100)
        .collect();
    let before = server.hub.apps.changes();
    match who(server, conn, &h) {
        Ok(w) => {
            let same = |c: &Arc<Conn>| c.caller().is_some_and(|o| o.kind == w.kind);
            if server.hub.of(&w.app).into_iter().filter(same).count() >= CONNECTIONS_MAX {
                return Err(Failure::invalid("too many connections"));
            }
            files::log(
                &server.home,
                &format!("connection {}: {:?} {} ({client})", conn.id, w.kind, w.app),
            );
            let mut result = json!({ "protocol": h.protocol, "version": VERSION, "app": w.app, "grants": w.grants });
            if let (Kind::Device(_), Some(g)) = (&w.kind, &server.devices) {
                result["urls"] = json!(g.urls(conn.id));
            }
            let who = Caller {
                conn: conn.id,
                app: w.app,
                kind: w.kind,
                grants: w.grants,
            };
            let was = (who.app.clone(), who.grants.clone());
            conn.is(who);
            // an app that changed meanwhile closes its connections, and may not have seen this one yet
            if server.hub.apps.changes() != before
                && self::who(server, conn, &h).map(|w| (w.app, w.grants)) != Ok(was)
            {
                conn.close(1000);
            }
            Ok(result)
        }
        // its part lets nobody in any more, and a device takes a refusal for the end of its pairing
        Err(_) if h.device.is_some() && server.closes_to_devices() => Err(Failure::new(
            ErrorKind::Draining,
            "the daemon lets no device in now",
        )),
        Err(why) => {
            // the reason is for the user's log, not for who asks
            let line = format!("connection {}: hello refused, {why} ({client})", conn.id);
            log_refusal(server, conn, &line);
            Err(unauthorized("hello refused"))
        }
    }
}

/// The log goes back only so far. A stranger from the network, who may try without end, can't push the rest out of it.
fn log_refusal(server: &Server, conn: &Conn, line: &str) {
    if conn.network {
        let mut logged = lock(&server.refusals);
        if logged.0.elapsed() > Duration::from_secs(60) {
            *logged = (Instant::now(), 0);
        }
        logged.1 += 1;
        if logged.1 == REFUSALS_MAX {
            files::log(&server.home, "more refusals this minute aren't written");
        }
        if logged.1 >= REFUSALS_MAX {
            return;
        }
    }
    files::log(&server.home, line);
}

fn who(server: &Server, conn: &Conn, h: &Hello) -> Result<Who, &'static str> {
    let token = h.token.as_deref().unwrap_or("");
    if conn.network && h.device.is_none() {
        return Err("only devices come over the network");
    }
    match (&h.app, &h.extension, &h.device, &h.daemon_token) {
        (Some(id), None, None, None) => {
            let app = server.hub.apps.get(id).ok_or("no such app")?;
            if !safe::same(&safe::hash(token), &app.token_sha256) {
                return Err("wrong token");
            }
            let (_, exe) = conn.exe().ok_or("can't tell which program it is")?;
            if !peer::same_exe(&exe, &app.exe) {
                return Err("another executable than the one that registered");
            }
            Ok(Who {
                app: app.app,
                kind: Kind::App,
                grants: app.grants,
            })
        }
        (None, Some(name), None, None) => server
            .extensions
            .as_ref()
            .and_then(|g| g.hello(name, token))
            .ok_or("not a running extension"),
        (None, None, Some(device), None) => {
            let mut w = server
                .devices
                .as_ref()
                .and_then(|g| g.hello(device, token))
                .ok_or("not a paired device")?;
            // whatever it was paired with, never more than its app has now
            w.grants
                .retain(|g| !matches!(g, Grant::Extension | Grant::Remote));
            match server.hub.app(&w.app) {
                Some((_, app)) => w.grants.retain(|g| app.contains(g)),
                // what an extension has is for its module to say
                None if w.app.starts_with("ext:") => {}
                None => return Err("its app is gone"),
            }
            Ok(w)
        }
        (None, None, None, Some(t)) => {
            if !safe::same(&safe::hash(t), &safe::hash(&server.token)) {
                return Err("wrong daemon token");
            }
            Ok(Who {
                app: String::new(),
                kind: Kind::Cli,
                // any program of this user can read that token: it starts nothing without the person's yes
                grants: vec![Grant::Extension, Grant::Remote],
            })
        }
        _ => Err("it says to be nobody, or several"),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Register {
    daemon_token: String,
    app: String,
    name: String,
    grants: Vec<Grant>,
}

/// What the user is asked, for these grants.
fn wants(grants: &[Grant], korean: bool) -> String {
    if korean {
        let can: Vec<&str> = grants
            .iter()
            .map(|g| match g {
                Grant::Run => "내 코딩 에이전트에게 일 맡기기",
                Grant::Folder => "그 일을 폴더 안에서 하게 하기",
                Grant::Process => "이 컴퓨터에서 아무 프로그램이나 실행하기",
                Grant::Extension => "확장 설치하기",
                Grant::Remote => "연결한 기기에서 접속하게 하기",
            })
            .collect();
        return match can.as_slice() {
            [] => "daepilot에 연결하도록 허락할까요?".into(),
            can => format!("{}를 허락할까요?", can.join(", ")),
        };
    }
    let can: Vec<&str> = grants
        .iter()
        .map(|g| match g {
            Grant::Run => "give tasks to your coding agent",
            Grant::Folder => "let those tasks work in folders",
            Grant::Process => "run any program on this computer",
            Grant::Extension => "install extensions",
            Grant::Remote => "let paired devices connect",
        })
        .collect();
    match can.as_slice() {
        [] => "Allow it to connect to daepilot?".into(),
        [one] => format!("Allow it to {one}?"),
        [some @ .., last] => format!("Allow it to {} and {last}?", some.join(", ")),
    }
}

fn register(server: &Server, conn: &Conn, params: Value) -> Answer {
    let mut r: Register = safe::params(params)?;
    if !safe::same(&safe::hash(&r.daemon_token), &safe::hash(&server.token)) {
        return Err(unauthorized("register refused"));
    }
    if !valid_id(&r.app) {
        let what = "app is 1 to 64 of a-z 0-9 . _ - and starts and ends with a letter or digit";
        return Err(Failure::invalid(what));
    }
    let what = || {
        Failure::invalid(format!(
            "name is 1 to {NAME_MAX} visible characters, none of \u{201c}\u{201d}, and not daepilot"
        ))
    };
    let name = valid_name(&r.name).ok_or_else(what)?;
    r.grants.sort();
    r.grants.dedup();
    if server.draining.load(Ordering::SeqCst) {
        return Err(Failure::new(
            ErrorKind::Draining,
            "the daemon is about to stop",
        ));
    }
    let (_, exe) = conn
        .exe()
        .ok_or_else(|| unauthorized("can't tell which program this is"))?;
    if conn.asking.swap(true, Ordering::SeqCst) {
        return Err(Failure::new(ErrorKind::Exists, "already asking"));
    }
    let wish = Wish {
        app: r.app.clone(),
        name: name.into(),
        exe: exe.clone(),
        grants: r.grants.clone(),
    };
    let still = || conn.open() && !server.stopping();
    let there = |conn: u64, app: &str, token: &str| {
        let hub = &server.hub;
        let now = hub.apps.get(app);
        hub.is_open(conn) && now.is_some_and(|a| a.token_sha256 == safe::hash(token))
    };
    let given = match server.questions.same(wish, conn.id, &still, there) {
        Ok(given) => given.unwrap_or_else(|| Err(server.consent.denied())),
        Err(mine) => {
            let given = ask(server, &r.app, name, &exe, &r.grants, &still);
            mine.answer((given.is_ok() || still()).then(|| given.clone()));
            given
        }
    };
    *lock(&conn.since) = Instant::now();
    conn.asking.store(false, Ordering::SeqCst);
    given.map(|(token, grants)| json!({ "token": token, "grants": grants }))
}

/// Asks the user about an app, and registers it with a yes.
fn ask(
    server: &Server,
    app: &str,
    name: &str,
    exe: &str,
    grants: &[Grant],
    still: &dyn Fn() -> bool,
) -> Given {
    let korean = server.consent.korean();
    let mut detail = safe::visible(exe);
    // an id is not shown: another program could ask for this one under a harmless name
    if let Some(old) = server.hub.apps.get(app)
        && !(old.name == name && peer::same_exe(&old.exe, exe))
    {
        let (name, exe) = (&old.name, safe::visible(&old.exe));
        detail.push_str(&if korean {
            format!(
                "\n\n\u{201c}{name}\u{201d} 앱을 대신하고, 그 앱의 작업과 답, 프로그램, 확장, 기기를 모두 넘겨받아요. 원래 앱의 위치:\n{exe}"
            )
        } else {
            format!(
                "\n\nIt comes in place of \u{201c}{name}\u{201d} and gets all that app has here: its tasks and their answers, programs, extensions and devices. That one is\n{exe}"
            )
        });
    }
    let q = Question {
        app: name.into(),
        text: wants(grants, korean),
        detail,
    };
    // by program: it can give itself any id and name. Looked at again when its turn comes, after its other questions
    let enough = || server.noes.enough(exe);
    if enough() {
        return Err(server.consent.denied());
    }
    let may = || still() && !enough();
    let yes = catch_unwind(AssertUnwindSafe(|| server.consent.ask(&q, &may))).unwrap_or(false);
    if yes || !enough() && still() && server.consent.cannot().is_none() {
        server.noes.heard(exe, yes);
    }
    let said = if yes { "allowed" } else { "denied" };
    files::log(
        &server.home,
        &format!("register {app} ({exe}) {grants:?}: {said}"),
    );
    if !yes {
        return Err(server.consent.denied());
    }
    let token = server.hub.apps.register(app, name, exe, grants)?;
    // nobody keeps what was allowed before, its devices neither; who asks now hasn't said hello
    for c in server.hub.of(app) {
        c.close(1000);
    }
    for m in &server.modules {
        m.changed(app, grants);
    }
    Ok((token, grants.to_vec()))
}

#[derive(Deserialize)]
struct Pair {
    code: String,
    name: String,
}

fn pair(server: &Server, conn: &Conn, params: Value) -> Answer {
    let p: Pair = safe::params(params)?;
    let what = || {
        Failure::invalid(format!(
            "name is 1 to {NAME_MAX} visible characters, none of \u{201c}\u{201d}, and not daepilot"
        ))
    };
    let name = valid_name(&p.name).ok_or_else(what)?;
    let gate = server
        .devices
        .as_ref()
        .ok_or_else(|| unauthorized("pairing refused"))?;
    gate.pair(&p.code, name).map_err(|e| {
        log_refusal(server, conn, &format!("pairing refused: {e}"));
        // on the connection's own thread. With the places there are for strangers that is a limit for them all
        std::thread::sleep(REFUSED);
        unauthorized("pairing refused")
    })
}

// ---- the server's own methods ---------------------------------------------------------------------------------

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Stop {
    when_idle: bool,
    restart: bool,
}

#[derive(Deserialize)]
struct Remove {
    app: String,
}

fn own(server: &Arc<Server>, method: &str, params: Value) -> Answer {
    let hub = &server.hub;
    match method {
        "daemon.status" => Ok(json!({
            "version": VERSION,
            "protocol": PROTOCOL,
            "pid": server.info.pid,
            "startedAt": server.info.started_at,
            "connections": hub.all().iter().filter(|c| c.caller().is_some()).count(),
            "busy": server.busy(),
            "draining": server.draining.load(Ordering::SeqCst),
            "cannotAsk": server.consent.cannot(),
        })),
        "daemon.stop" => {
            let how: Stop = safe::params(params)?;
            if how.when_idle || how.restart {
                server.stop_when_idle(how.restart);
            } else {
                files::log(&server.home, "asked to stop");
                server.stop_asked.store(true, Ordering::SeqCst);
            }
            Ok(json!({}))
        }
        "app.list" => {
            let apps = hub.apps.list().into_iter().map(|a| {
                let connected = hub.connections(&a.app) > 0;
                json!({ "app": a.app, "name": a.name, "exe": a.exe, "grants": a.grants, "connected": connected })
            });
            Ok(json!({ "apps": apps.collect::<Vec<_>>() }))
        }
        "app.remove" => {
            let app = safe::params::<Remove>(params)?.app;
            if !hub.apps.remove(&app)? {
                return Err(Failure::new(ErrorKind::NotFound, format!("no app {app}")));
            }
            files::log(&server.home, &format!("app {app} removed"));
            for c in hub.of(&app) {
                let device = c
                    .caller()
                    .is_some_and(|w| matches!(w.kind, Kind::Device(_)));
                c.close(if device { CLOSE_REMOVED } else { 1000 });
            }
            for m in &server.modules {
                m.removed(&app);
            }
            Ok(json!({}))
        }
        _ => Err(Failure::internal(method)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_question_names_every_grant() {
        let two = [Grant::Run, Grant::Folder];
        assert_eq!(
            wants(&two, false),
            "Allow it to give tasks to your coding agent and let those tasks work in folders?"
        );
        assert_eq!(
            wants(&two, true),
            "내 코딩 에이전트에게 일 맡기기, 그 일을 폴더 안에서 하게 하기를 허락할까요?"
        );
    }
}
