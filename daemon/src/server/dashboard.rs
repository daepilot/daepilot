//! The dashboard: a page in the user's browser that shows what the daemon does for whom, and can end it. It gives
//! nobody anything: that is asked in a system dialog only.
//!
//! It has a port of its own, on this computer only, for as long as somebody looks at it. The way in is a key that works
//! once and soon, behind the `#` of the address, which a browser sends nowhere. The page changes it for a token that it
//! keeps for itself and sends along by hand: with no cookie there is nothing another page could make the browser send.

use super::rpc;
use super::{Server, files, lock, spawn, ws};
use crate::overview::overview;
use crate::{peer, safe};
use daepilot_protocol::{ErrorKind, Failure};
use serde_json::{Value, json};
use std::io::{Error, Read, Result, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A key is taken within this.
const KEY: Duration = Duration::from_secs(60);
/// The page asks every two seconds, and every minute while nobody sees it.
const IDLE: Duration = Duration::from_secs(10 * 60);
/// For a request to come, and for its answer to go.
const REQUEST: Duration = Duration::from_secs(5);
const BODY_MAX: usize = 4096;
/// Keys and pages at a time: the oldest go. And connections.
const OPEN_MAX: usize = 8;
const CONNECTIONS_MAX: usize = 32;
/// An app that asks again so soon has the page already.
const AGAIN: Duration = Duration::from_secs(2);

/// What the page may ask the daemon, as the command line does.
const CALLS: [&str; 5] = [
    "task.stop",
    "app.remove",
    "device.remove",
    "remote.disable",
    "daemon.stop",
];

/// Its files: path, kind and content.
const FILES: [(&str, &str, &[u8]); 7] = [
    ("/", "text/html", include_bytes!("dashboard/index.html")),
    (
        "/tokens.css",
        "text/css",
        include_bytes!("dashboard/tokens.css"),
    ),
    (
        "/parts.css",
        "text/css",
        include_bytes!("dashboard/parts.css"),
    ),
    (
        "/page.css",
        "text/css",
        include_bytes!("dashboard/page.css"),
    ),
    (
        "/page.js",
        "text/javascript",
        include_bytes!("dashboard/page.js"),
    ),
    (
        "/logo.png",
        "image/png",
        include_bytes!("dashboard/logo.png"),
    ),
    (
        "/fonts/PretendardVariable.woff2",
        "font/woff2",
        include_bytes!("dashboard/fonts/PretendardVariable.woff2"),
    ),
];

#[derive(Default)]
pub struct Dashboard {
    open: Mutex<Option<Open>>,
    shown: Mutex<Option<Instant>>,
}

struct Open {
    port: u16,
    over: Arc<AtomicBool>,
    /// hashes, the oldest first
    keys: Vec<(String, Instant)>,
    tokens: Vec<String>,
    seen: Instant,
}

/// Makes a way in, and gives its address.
pub fn open(server: &Arc<Server>) -> Result<String> {
    let mut st = lock(&server.dashboard.open);
    let open = match &mut *st {
        Some(open) => open,
        none => none.insert(listen(server)?),
    };
    let key = safe::token();
    open.seen = Instant::now();
    open.keys.push((safe::hash(&key), Instant::now()));
    let more = open.keys.len().saturating_sub(OPEN_MAX);
    open.keys.drain(..more);
    Ok(format!("http://127.0.0.1:{}/#{key}", open.port))
}

/// For an app: in the user's browser. The app isn't told the address, which would let it do what the user can.
pub fn show(server: &Arc<Server>) -> std::result::Result<(), Failure> {
    {
        let mut shown = lock(&server.dashboard.shown);
        if shown.is_some_and(|at| at.elapsed() < AGAIN) {
            return Ok(());
        }
        *shown = Some(Instant::now());
    }
    let url = open(server).map_err(Failure::internal)?;
    server
        .consent
        .browse(&url)
        .map_err(|e| Failure::new(ErrorKind::Unsupported, e))
}

fn listen(server: &Arc<Server>) -> Result<Open> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = listener.local_addr()?.port();
    let over = Arc::new(AtomicBool::new(false));
    let (s, ends) = (server.clone(), over.clone());
    let accepts = spawn(move || {
        let at_work = Arc::new(AtomicUsize::new(0));
        for socket in listener.incoming() {
            if ends.load(Ordering::SeqCst) {
                return;
            }
            let Ok(socket) = socket else {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            };
            let n = at_work.clone();
            if n.fetch_add(1, Ordering::SeqCst) >= CONNECTIONS_MAX {
                n.fetch_sub(1, Ordering::SeqCst);
                continue;
            }
            let (s, left) = (s.clone(), at_work.clone());
            let started = spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _ = serve(&s, &socket);
                }));
                n.fetch_sub(1, Ordering::SeqCst);
            });
            if !started {
                left.fetch_sub(1, Ordering::SeqCst);
            }
        }
    });
    let (s, ends) = (server.clone(), over.clone());
    let watches = accepts
        && spawn(move || {
            loop {
                s.rest(Duration::from_secs(1));
                let mut st = lock(&s.dashboard.open);
                let idle = st.as_ref().is_none_or(|o| o.seen.elapsed() > IDLE);
                if idle || s.stopping() {
                    *st = None;
                    break;
                }
            }
            end(&ends, port);
        });
    if !watches {
        end(&over, port);
        return Err(Error::other("no thread for it"));
    }
    Ok(Open {
        port,
        over,
        keys: vec![],
        tokens: vec![],
        seen: Instant::now(),
    })
}

fn end(over: &AtomicBool, port: u16) {
    over.store(true, Ordering::SeqCst);
    // wakes the one that accepts
    let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, port));
}

impl Drop for Open {
    fn drop(&mut self) {
        self.over.store(true, Ordering::SeqCst);
    }
}

/// One request, one answer.
fn serve(server: &Arc<Server>, socket: &TcpStream) -> Result<()> {
    let until = Instant::now() + REQUEST;
    socket.set_nonblocking(false)?;
    socket.set_write_timeout(Some(REQUEST))?;
    let (head, mut body) = ws::read_head(ws::Until(socket, until))?;
    let mut first = head.lines().next().unwrap_or("").split(' ');
    let (verb, path) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
    // a name that isn't this computer's may still lead here: then it's another site's page that asks
    let host = ws::header(&head, "host").unwrap_or("");
    let name = host.rsplit_once(':').map_or(host, |(name, _)| name);
    if !["127.0.0.1", "localhost"].contains(&name) {
        return answer(socket, "403 Forbidden", "text/plain", "");
    }
    if let Some((_, kind, file)) = FILES.iter().find(|f| verb == "GET" && f.0 == path) {
        return send(socket, "200 OK", kind, file);
    }
    let Some(method) = path.strip_prefix("/api/").filter(|_| verb == "POST") else {
        return answer(socket, "404 Not Found", "text/plain", "");
    };
    // a browser says of each such request whose page makes it
    if ws::header(&head, "origin") != Some(&format!("http://{host}")) {
        return answer(socket, "403 Forbidden", "text/plain", "");
    }
    let long = ws::header(&head, "content-length").and_then(|n| n.parse::<usize>().ok());
    let Some(long) = long.filter(|n| *n <= BODY_MAX) else {
        return answer(socket, "413 Content Too Large", "text/plain", "");
    };
    let mut from = ws::Until(socket, until);
    while body.len() < long {
        let mut buf = [0; 1024];
        match from.read(&mut buf)? {
            0 => return Err(Error::other("closed")),
            n => body.extend_from_slice(&buf[..n]),
        }
    }
    let params = serde_json::from_slice(&body[..long]).unwrap_or(Value::Null);
    let say = |status, v: Value| answer(socket, status, "application/json", &v.to_string());
    if method == "enter" {
        let key = params["key"].as_str().unwrap_or("");
        return match enter(server, socket, key) {
            Some(token) => say("200 OK", json!({ "token": token })),
            None => say("401 Unauthorized", json!({})),
        };
    }
    let token = ws::header(&head, "authorization").and_then(|t| t.strip_prefix("Bearer "));
    if !is_in(server, token.unwrap_or("")) {
        return say("401 Unauthorized", json!({}));
    }
    let done = match method {
        "overview" => overview(|m| rpc::act(server, m, json!({}))),
        m if CALLS.contains(&m) => {
            files::log(&server.home, &format!("dashboard: {m}"));
            rpc::act(server, m, params)
        }
        _ => return answer(socket, "404 Not Found", "text/plain", ""),
    };
    let sent = match done {
        Ok(v) => say("200 OK", v),
        Err(f) => say(
            "400 Bad Request",
            json!({ "kind": f.kind, "message": f.message }),
        ),
    };
    if method == "daemon.stop" {
        server.stop_now();
    }
    sent
}

/// A token for a key, once.
fn enter(server: &Server, socket: &TcpStream, key: &str) -> Option<String> {
    // on Linux and macOS every user sees the address on the command line of who opens the browser
    if !peer::same_user(socket) {
        files::log(&server.home, "dashboard: another user came with a key");
        return None;
    }
    let mut st = lock(&server.dashboard.open);
    let open = st.as_mut()?;
    open.keys.retain(|(_, at)| at.elapsed() < KEY);
    let hash = safe::hash(key);
    let at = open.keys.iter().position(|(k, _)| safe::same(k, &hash))?;
    open.keys.remove(at);
    let token = safe::token();
    open.tokens.push(safe::hash(&token));
    let more = open.tokens.len().saturating_sub(OPEN_MAX);
    open.tokens.drain(..more);
    open.seen = Instant::now();
    Some(token)
}

fn is_in(server: &Server, token: &str) -> bool {
    let hash = safe::hash(token);
    let mut st = lock(&server.dashboard.open);
    let open = st
        .as_mut()
        .filter(|o| o.tokens.iter().any(|t| safe::same(t, &hash)));
    open.map(|o| o.seen = Instant::now()).is_some()
}

fn answer(socket: &TcpStream, status: &str, kind: &str, text: &str) -> Result<()> {
    send(socket, status, kind, text.as_bytes())
}

fn send(mut socket: &TcpStream, status: &str, kind: &str, body: &[u8]) -> Result<()> {
    let kind = match kind {
        "font/woff2" | "image/png" => kind.to_owned(),
        text => format!("{text}; charset=utf-8"),
    };
    // nothing but its own files, in no frame, kept nowhere
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\nCross-Origin-Resource-Policy: same-origin\r\n\
         Cross-Origin-Opener-Policy: same-origin\r\n\
         Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; font-src 'self'; img-src 'self'; \
         connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'\r\n\r\n",
        body.len()
    );
    socket.write_all(&[head.as_bytes(), body].concat())?;
    socket.shutdown(Shutdown::Write)
}
