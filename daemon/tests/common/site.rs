//! A daemon with remote access whose private network is 127.0.0.1, and somebody in the middle of its connections.

use super::{Client, Home, MAX, split};
use daepilot::module::*;
use daepilot::process::Processes;
use daepilot::remote::{Around, Range, Remote, Url};
use daepilot::server::line::{Line, Reads, Transport};
use daepilot::server::{Daemon, Limits, Modules, Options, serve, ws};
use daepilot_protocol::Failure;
use serde_json::{Value, json};
use std::io::{BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

struct Yes;

impl Consent for Yes {
    fn ask(&self, _: &Question, still: &dyn Fn() -> bool) -> bool {
        still()
    }
}

/// Gives back what it gets, and counts.
struct Echo(Arc<AtomicUsize>, Ctx, Arc<AtomicUsize>);

impl Module for Echo {
    fn methods(&self) -> &'static [Method] {
        &[("test.echo", None), ("test.flood", None)]
    }
    fn call(&self, who: &Caller, method: &str, params: Value) -> Result<Value, Failure> {
        self.0.fetch_add(1, Ordering::SeqCst);
        if method == "test.flood" {
            let much = json!("x".repeat(100_000));
            while self.1.out.to_conn(who.conn, "test.much", much.clone()) {}
        }
        Ok(params)
    }
    fn stop(&self) {
        std::thread::sleep(Duration::from_millis(
            self.2.swap(0, Ordering::SeqCst) as u64
        ));
    }
}

pub struct Site {
    daemon: Option<Daemon>,
    limits: Limits,
    /// its private addresses
    pub ips: Arc<Mutex<Vec<IpAddr>>>,
    /// its Tailscale addresses
    pub tailnet: Arc<Mutex<Vec<IpAddr>>>,
    /// the address it calls from
    pub outgoing: Arc<Mutex<Vec<IpAddr>>>,
    /// seconds its computer slept
    pub slept: Arc<AtomicUsize>,
    /// calls of `test.echo`
    pub calls: Arc<AtomicUsize>,
    /// milliseconds one of its parts, the last one, needs to stop: 0 once it began
    pub stops: Arc<AtomicUsize>,
    /// app `one`'s
    token: String,
    pub home: Home,
}

impl Site {
    pub fn new(limits: Limits) -> Site {
        let mut s = Site {
            daemon: None,
            limits,
            ips: Arc::new(Mutex::new(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)])),
            tailnet: Arc::default(),
            outgoing: Arc::new(Mutex::new(vec!["10.0.0.1".parse().unwrap()])),
            slept: Arc::default(),
            calls: Arc::default(),
            stops: Arc::default(),
            token: String::new(),
            home: Home::new(),
        };
        s.start();
        s.token = s.home.register("one", json!(["process", "remote"]));
        s
    }

    pub fn start(&mut self) {
        let (calls, ips) = (self.calls.clone(), self.ips.clone());
        let stops = self.stops.clone();
        let tailnet = self.tailnet.clone();
        let (outgoing, slept) = (self.outgoing.clone(), self.slept.clone());
        let modules = move |ctx: Ctx, accept: Accept| {
            let echo = Arc::new(Echo(calls, ctx.clone(), stops));
            let processes = Processes::new(ctx.clone());
            let quick = Duration::from_millis(5);
            let around = Around {
                tailscale: Range {
                    find: Box::new(move || tailnet.lock().unwrap().clone()),
                    of_it: |ip| ip.is_loopback(),
                },
                lan: Range {
                    find: Box::new(move || ips.lock().unwrap().clone()),
                    of_it: |ip| ip.is_loopback(),
                },
                outgoing: Box::new(move || outgoing.lock().unwrap().clone()),
                clock: Box::new(move || {
                    SystemTime::now() + Duration::from_secs(slept.load(Ordering::SeqCst) as u64)
                }),
                look: quick,
                tick: quick,
                autostart: None,
            };
            let remote = Remote::with(ctx, accept, around);
            let r = remote.clone();
            Modules {
                all: vec![echo, processes, remote.clone()],
                extensions: None,
                devices: Some(remote),
                started: vec![Box::new(move |_| r.started())],
            }
        };
        let options = Options {
            consent: Arc::new(Yes),
            modules: Box::new(modules),
            limits: self.limits,
        };
        self.daemon = Some(serve(&self.home.0, options).unwrap());
    }

    pub fn stop(&mut self) {
        self.daemon.take();
    }

    pub fn app(&self) -> Client {
        let mut c = self.home.connect();
        c.hello("one", &self.token).expect("hello");
        c
    }

    pub fn enable(&self, how: Value) -> Value {
        self.app().call("remote.enable", how).expect("on")["remote"].take()
    }

    pub fn status(&self) -> Value {
        self.app().call("remote.status", json!({})).unwrap()["remote"].take()
    }

    pub fn invite(&self) -> Value {
        let grants = json!({ "grants": ["process"] });
        self.app().call("remote.invite", grants).expect("a code")
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        // before its home goes
        self.stop();
    }
}

/// What a device keeps.
#[derive(Clone, Debug)]
pub struct Phone {
    pub url: String,
    pub key: String,
    pub id: Value,
    pub token: Value,
}

impl Phone {
    /// Pairs over `url`, or over the invite's `n`th.
    pub fn pair(site: &Site, n: usize) -> Phone {
        let i = site.invite();
        let url = i["urls"][n].as_str().unwrap();
        let key = i["key"].as_str().unwrap();
        let mut c = Client::sealed(url, key).expect("sealed");
        let r = c
            .call("device.pair", json!({ "code": i["code"], "name": "Phone" }))
            .expect("paired");
        Phone {
            url: url.into(),
            key: key.into(),
            id: r["device"].clone(),
            token: r["token"].clone(),
        }
    }

    pub fn hello(&self, c: &mut Client) -> Result<Value, String> {
        let me = json!({ "protocol": 1, "device": self.id, "token": self.token });
        c.call("hello", me)
    }

    /// None: it can't get in.
    pub fn connect(&self) -> Option<Client> {
        let mut c = Client::sealed(&self.url, &self.key).ok()?;
        self.hello(&mut c).ok()?;
        Some(c)
    }

    pub fn at(&self, url: &str) -> Phone {
        Phone {
            url: url.into(),
            ..self.clone()
        }
    }
}

/// Which way a message goes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum To {
    Daemon,
    Device,
}

/// What is sent on instead of the `n`th message (from 0, the handshake's one included): opcode and data of each frame.
pub type Meddle = Arc<dyn Fn(To, usize, Vec<u8>) -> Vec<(u8, Vec<u8>)> + Send + Sync>;

/// Sits between devices and `url`, a WebSocket around sealed messages, and does with them what it likes.
pub fn between(url: &str, meddle: Meddle) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = listener.local_addr().unwrap();
    let (daemon, path) = split(url);
    std::thread::spawn(move || {
        for device in listener.incoming().flatten() {
            let line = Line::new(device, MAX).unwrap();
            let (_, rest) = ws::accept(&line, ws::Serves::Sealed).unwrap();
            line.unread(rest);
            let Ok(there) = Url::parse(&daemon).unwrap().dial(&path, MAX) else {
                line.shut();
                continue;
            };
            let (device, there) = (Arc::new(line), Arc::new(there));
            for (from, on, to) in [
                (device.clone(), there.clone(), To::Daemon),
                (there, device, To::Device),
            ] {
                from.until(None);
                let meddle = meddle.clone();
                std::thread::spawn(move || {
                    let of_client = to == To::Daemon;
                    let reads = BufReader::new(Reads(from.clone()));
                    let mut ws = ws::Reader::new(reads, 1 << 20, of_client);
                    ws.binary = true;
                    let mut n = 0;
                    while let Ok(ws::Message::Binary(b)) = ws.read() {
                        for (opcode, data) in meddle(to, n, b) {
                            let f = frame(opcode, &data, of_client);
                            if on.write(&f).is_err() {
                                break;
                            }
                        }
                        n += 1;
                    }
                    from.shut();
                    on.shut();
                });
            }
        }
    });
    format!("ws://{at}/v1/sealed")
}

pub const TEXT: u8 = 1;
pub const BINARY: u8 = 2;
pub const CLOSE: u8 = 8;
pub const PING: u8 = 9;

/// A whole frame. `masked`: with a mask of zeros.
pub fn frame(opcode: u8, data: &[u8], masked: bool) -> Vec<u8> {
    let m = if masked { 0x80 } else { 0 };
    let mut f = vec![0x80 | opcode];
    match data.len() {
        n if n < 126 => f.push(m | n as u8),
        n if n <= 0xFFFF => {
            f.push(m | 126);
            f.extend((n as u16).to_be_bytes());
        }
        n => {
            f.push(m | 127);
            f.extend((n as u64).to_be_bytes());
        }
    }
    if masked {
        f.extend([0; 4]);
    }
    f.extend(data);
    f
}

/// Passes everything on.
pub fn honest() -> Meddle {
    Arc::new(|_, _, b| vec![(BINARY, b)])
}

// ---- a relay that does as it likes ----

/// A connection to it, after its handshake.
pub struct Call {
    pub path: String,
    pub line: Arc<Line>,
    pub from: ws::Reader<BufReader<Reads>>,
}

impl Call {
    pub fn send(&self, opcode: u8, data: &[u8]) -> bool {
        self.line.write(&frame(opcode, data, false)).is_ok()
    }

    /// As a relay does: takes the daemon's first text, has it show that it has its key, and says it's ready.
    pub fn greet(&mut self) -> Value {
        let Ok(ws::Message::Text(t)) = self.from.read() else {
            panic!("no hello");
        };
        let v: Value = serde_json::from_str(&t).unwrap();
        let key = daepilot::remote::decode(v["key"].as_str().unwrap()).unwrap();
        let mut h = snow::Builder::new("Noise_NK_25519_ChaChaPoly_SHA256".parse().unwrap())
            .prologue(b"daepilot-relay-v1")
            .unwrap()
            .remote_public_key(&key)
            .unwrap()
            .build_initiator()
            .unwrap();
        let mut b = [0; 48];
        assert_eq!(h.write_message(&[], &mut b).unwrap(), 48);
        self.send(BINARY, &b);
        self.from.binary = true;
        let Ok(ws::Message::Binary(second)) = self.from.read() else {
            panic!("no answer");
        };
        h.read_message(&second, &mut []).expect("it has its key");
        self.send(TEXT, br#"{"ready":true}"#);
        self.line.until(None);
        v
    }
}

/// Listens as a relay would and hands each connection to `f`, on a thread of its own. Its address.
pub fn relay(f: impl Fn(Call) + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let at = listener.local_addr().unwrap();
    let f = Arc::new(f);
    std::thread::spawn(move || {
        for s in listener.incoming().flatten() {
            let f = f.clone();
            std::thread::spawn(move || {
                if let Some(c) = take(s) {
                    f(c)
                }
            });
        }
    });
    format!("ws://{at}")
}

fn take(s: TcpStream) -> Option<Call> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use sha1::{Digest, Sha1};
    use std::io::Read;
    let line = Line::new(s, MAX).ok()?;
    let mut head = vec![];
    while !head.ends_with(b"\r\n\r\n") {
        let mut b = [0];
        (&line).read_exact(&mut b).ok()?;
        head.push(b[0]);
    }
    let head = String::from_utf8(head).ok()?;
    let path = head.split(' ').nth(1)?.to_string();
    let key = head.split("Sec-WebSocket-Key: ").nth(1)?.lines().next()?;
    let accept = Sha1::digest(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11"));
    let accept = STANDARD.encode(accept);
    let up = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade";
    (&line)
        .write_all(format!("{up}\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").as_bytes())
        .ok()?;
    let line = Arc::new(line);
    let from = ws::Reader::new(BufReader::new(Reads(line.clone())), 1 << 20, true);
    Some(Call { path, line, from })
}
