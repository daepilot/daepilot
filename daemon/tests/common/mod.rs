//! A temporary home and a client that can also misbehave.
#![allow(dead_code)]

pub mod site;

use daepilot::remote::Url;
use daepilot::remote::sealed::Sealed;
use daepilot::server::line::{Line, Transport};
use daepilot::server::{files, ws};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{BufReader, Cursor, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

pub const MAX: Duration = Duration::from_secs(15);

/// A home that isn't the user's, removed at the end.
pub struct Home(pub PathBuf);

impl Home {
    pub fn new() -> Home {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "daepilot-test-{}-{}-{}",
            std::process::id(),
            daepilot::safe::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        Home(dir)
    }

    pub fn port(&self) -> u16 {
        files::read_info(&self.0).expect("daemon.json").port
    }

    pub fn token(&self) -> String {
        files::read_token(&self.0).expect("daemon.token")
    }

    pub fn connect(&self) -> Client {
        Client::to(self.port(), "").expect("the handshake")
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(files::log_file(&self.0)).unwrap_or_default()
    }

    /// Registers and returns the token. The daemon has seen the connection end: the next to register is asked about.
    pub fn register(&self, app: &str, grants: Value) -> String {
        let mut c = self.connect();
        let r = c.call("app.register", self.register_params(app, grants));
        c.socket.shutdown(Shutdown::Write).unwrap();
        assert!(c.ended());
        r.expect("registered")["token"].as_str().unwrap().into()
    }

    pub fn register_params(&self, app: &str, grants: Value) -> Value {
        json!({ "daemonToken": self.token(), "app": app, "name": app, "grants": grants })
    }

    /// A connection that registered and said hello.
    pub fn app(&self, app: &str, grants: Value) -> Client {
        let token = self.register(app, grants);
        let mut c = self.connect();
        c.hello(app, &token).expect("hello");
        c
    }

    pub fn cli(&self) -> Client {
        let mut c = self.connect();
        c.call(
            "hello",
            json!({ "protocol": 1, "daemonToken": self.token() }),
        )
        .expect("hello");
        c
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        // a process that just ended may still hold a file on Windows
        wait_for("the home to go", || {
            std::fs::remove_dir_all(&self.0).is_ok() || !self.0.exists()
        });
    }
}

pub fn wait_for(what: &str, mut is: impl FnMut() -> bool) {
    let until = Instant::now() + MAX;
    while !is() {
        if Instant::now() > until {
            if std::thread::panicking() {
                return eprintln!("waited too long for {what}");
            }
            panic!("waited too long for {what}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// `ws://127.0.0.1:1` and `/v1/…`
pub fn split(url: &str) -> (String, String) {
    let at = url.find("/v1").expect("a path");
    (url[..at].into(), url[at..].into())
}

struct Unsealed(Arc<Sealed>);

impl Read for Unsealed {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

pub struct Client {
    pub socket: TcpStream,
    /// around the socket, when it's sealed
    pub sealed: Option<Arc<Sealed>>,
    from: ws::Reader<BufReader<Box<dyn Read + Send>>>,
    next: u64,
    /// what came while waiting for something else
    pub events: VecDeque<Value>,
}

impl Client {
    pub fn to(port: u16, headers: &str) -> std::io::Result<Client> {
        Client::on(TcpStream::connect(("127.0.0.1", port))?, headers)
    }

    pub fn on(socket: TcpStream, headers: &str) -> std::io::Result<Client> {
        let rest = ws::connect(&socket, MAX, headers)?;
        let read = socket.try_clone()?;
        socket.set_read_timeout(Some(MAX))?;
        read.set_read_timeout(Some(MAX))?;
        let from: Box<dyn Read + Send> = Box::new(Cursor::new(rest).chain(read));
        let from = ws::Reader::new(BufReader::new(from), ws::MESSAGE_MAX, false);
        Ok(Client {
            socket,
            sealed: None,
            from,
            next: 0,
            events: VecDeque::new(),
        })
    }

    /// A device's connection, sealed to the daemon that has `key`. `url`: as in an invite.
    pub fn sealed(url: &str, key: &str) -> std::io::Result<Client> {
        let (at, path) = split(url);
        let line = Url::parse(&at).expect("a url").dial(&path, MAX)?;
        Client::over(line, key)
    }

    /// The same, on a WebSocket that is open.
    pub fn over(line: Line, key: &str) -> std::io::Result<Client> {
        let socket = line.direct().expect("a socket").try_clone()?;
        let key = daepilot::remote::decode(key).expect("a key");
        let sealed = Arc::new(Sealed::ask(line, &key)?);
        let from: Box<dyn Read + Send> = Box::new(Unsealed(sealed.clone()));
        Ok(Client {
            socket,
            sealed: Some(sealed),
            from: ws::Reader::new(BufReader::new(from), ws::MESSAGE_MAX, false),
            next: 0,
            events: VecDeque::new(),
        })
    }

    fn write(&mut self, frame: &[u8]) -> std::io::Result<()> {
        match &self.sealed {
            Some(s) => s.write(frame),
            None => self.socket.write_all(frame),
        }
    }

    pub fn send_text(&mut self, text: &str) {
        self.write(&ws::client_text(text)).unwrap();
    }

    /// Sends a request without waiting and returns its id.
    pub fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next += 1;
        let ask = json!({ "jsonrpc": "2.0", "id": self.next, "method": method, "params": params });
        self.send_text(&ask.to_string());
        self.next
    }

    /// The next message, or null for a ping, which is answered. None: the connection ended.
    fn read_raw(&mut self) -> Option<Value> {
        match self.from.read() {
            Ok(ws::Message::Text(t)) => Some(serde_json::from_str(&t).unwrap()),
            Ok(ws::Message::Ping(d)) => {
                let _ = self.write(&ws::client_pong(&d));
                Some(Value::Null)
            }
            Ok(ws::Message::Pong | ws::Message::Binary(_)) => Some(Value::Null),
            Ok(ws::Message::Close) | Err(_) => None,
        }
    }

    pub fn read(&mut self) -> Option<Value> {
        loop {
            match self.read_raw()? {
                Value::Null => {}
                v => return Some(v),
            }
        }
    }

    /// The answer to `id`: its result, or the error's `kind`.
    pub fn answer(&mut self, id: u64) -> Result<Value, String> {
        loop {
            let mut v = self.read().ok_or("ended")?;
            if v["id"] == id {
                return match v.get("error") {
                    Some(e) => Err(e["data"]["kind"].as_str().unwrap().into()),
                    None => Ok(v["result"].take()),
                };
            }
            self.events.push_back(v);
        }
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.send(method, params);
        self.answer(id)
    }

    pub fn event(&mut self) -> Value {
        self.events
            .pop_front()
            .or_else(|| self.read())
            .expect("an event")
    }

    pub fn hello(&mut self, app: &str, token: &str) -> Result<Value, String> {
        let client = json!({ "name": "test", "version": "0" });
        self.call(
            "hello",
            json!({ "protocol": 1, "app": app, "token": token, "client": client }),
        )
    }

    /// The code it ended with, if the daemon said one.
    pub fn why(&mut self) -> Option<u16> {
        assert!(self.ended());
        self.from.closed
    }

    /// Whether the daemon ended it.
    pub fn ended(&mut self) -> bool {
        let until = Instant::now() + MAX;
        while self.read_raw().is_some() {
            if Instant::now() > until {
                return false;
            }
        }
        true
    }
}

pub fn kind(k: &str) -> Result<Value, String> {
    Err(k.into())
}

/// The code the daemon ends a connection with.
pub fn goodbye(mut c: Client) -> u16 {
    if c.sealed.is_some() {
        return c.why().expect("it says why");
    }
    let mut got = vec![];
    // Windows may end it with an error after the last byte
    let _ = c.socket.read_to_end(&mut got);
    match got.as_slice() {
        [.., 0x88, 2, a, b] => u16::from_be_bytes([*a, *b]),
        _ => panic!("no close frame: {got:?}"),
    }
}
