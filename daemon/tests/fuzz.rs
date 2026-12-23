//! Nonsense for whatever reads bytes of strangers: `cargo test --release --test fuzz -- --ignored`. For so many seconds
//! each: `FUZZ_SECONDS`.

mod common;

use common::site::{self, BINARY, Phone, Site, TEXT};
use common::{Client, MAX, split, wait_for};
use daepilot::remote::{Url, decode};
use daepilot::server::line::Transport;
use daepilot::server::ws::{self, Message, Reader, Serves};
use daepilot::server::{Limits, files};
use serde_json::json;
use std::io::{Cursor, Read, Result, Write};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Numbers that look random, the same ones in every run.
struct Dice(u64);

impl Dice {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn to(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    /// Changes, doubles, moves, drops and adds bytes here and there.
    fn meddle(&mut self, mut b: Vec<u8>) -> Vec<u8> {
        const EDGES: [u8; 12] = [0, 1, 125, 126, 127, 128, 129, 130, 254, 255, b'"', b'\n'];
        for _ in 0..self.to(6) {
            let (at, n) = (self.to(b.len() + 1), self.to(9));
            let end = (at + n).min(b.len());
            match self.to(6) {
                0 => b.truncate(at),
                1 => drop(b.drain(at..end)),
                2 => b.splice(at..at, vec![self.next() as u8; n]).for_each(drop),
                3 => {
                    let part = b[at..end].to_vec();
                    let to = self.to(b.len() + 1);
                    b.splice(to..to, part).for_each(drop);
                }
                4 if at < b.len() => b[at] = EDGES[self.to(EDGES.len())],
                _ if at < b.len() => b[at] ^= 1 << self.to(8),
                _ => {}
            }
        }
        b
    }
}

/// Calls `f` until the time is up.
fn rounds(what: &str, mut f: impl FnMut(&mut Dice)) {
    let seconds = std::env::var("FUZZ_SECONDS").ok();
    let max = Duration::from_secs(seconds.and_then(|s| s.parse().ok()).unwrap_or(20));
    let (mut dice, begun, mut n) = (Dice(0x9E37_79B9_7F4A_7C15), Instant::now(), 0u64);
    while begun.elapsed() < max {
        f(&mut dice);
        n += 1;
    }
    println!("{what}: {n} rounds");
}

#[test]
#[ignore = "takes a while"]
fn frames() {
    rounds("frames", |d| {
        let masked = d.to(2) == 0;
        let mut bytes = vec![];
        for _ in 0..d.to(5) {
            let opcode = [0, 1, 2, 8, 9, 10, 3][d.to(7)];
            let n = [0, 1, 2, 124, 125, 126, 127, 300, 1000][d.to(9)];
            let mut f = site::frame(opcode, &vec![b'a'; n], masked);
            if d.to(3) == 0 {
                f[0] &= 0x7F;
            }
            bytes.extend(f);
        }
        let max = [0, 1, 125, 1000][d.to(4)];
        let mut r = Reader::new(Cursor::new(d.meddle(bytes)), max, masked);
        r.binary = d.to(2) == 0;
        while let Ok(m) = r.read() {
            match m {
                Message::Text(t) => assert!(t.len() <= max && !r.binary),
                Message::Binary(b) => assert!(b.len() <= max && r.binary),
                Message::Ping(p) => assert!(p.len() <= 125),
                Message::Pong | Message::Close => {}
            }
        }
    });
}

struct Pipe(Mutex<(Cursor<Vec<u8>>, Vec<u8>)>);

impl Read for &Pipe {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.0.lock().unwrap().0.read(buf)
    }
}

impl Write for &Pipe {
    fn write(&mut self, data: &[u8]) -> Result<usize> {
        self.0.lock().unwrap().1.write(data)
    }
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

#[test]
#[ignore = "takes a while"]
fn heads() {
    rounds("heads", |d| {
        let path = ["/v1", "/v1/sealed", "/v1?a", "/"][d.to(4)];
        let origin = ["", "Origin: https://a.example\r\n"][d.to(2)];
        let head = format!(
            "GET {path} HTTP/1.1\r\n{origin}Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: k\r\n\r\nrest"
        );
        let head = d.meddle(head.into_bytes());
        let serves = [Serves::Plain, Serves::Sealed, Serves::Both][d.to(3)];
        let pipe = Pipe(Mutex::new((Cursor::new(head.clone()), vec![])));
        let went = ws::accept(&pipe, serves);
        let said = String::from_utf8(pipe.0.into_inner().unwrap().1).unwrap();
        assert_eq!(
            said.matches("\r\n\r\n").count(),
            usize::from(!said.is_empty())
        );
        assert_eq!(went.is_ok(), said.starts_with("HTTP/1.1 101 "));
        if let Ok((sealed, _)) = went {
            assert_ne!(
                serves,
                if sealed {
                    Serves::Plain
                } else {
                    Serves::Sealed
                }
            );
            // a page can't get at the plain one
            let head = String::from_utf8_lossy(&head).to_lowercase();
            assert!(sealed || !head.lines().any(|l| l.starts_with("origin:")));
        }
        // what a relay answers
        let answer = b"HTTP/1.1 101 x\r\nSec-WebSocket-Accept: x\r\n\r\n".to_vec();
        let answer = Cursor::new(d.meddle(answer));
        assert!(ws::upgrade(answer, vec![], "x", "/", "").is_err());
        let url = d.meddle(b"wss://[::1]:443/".to_vec());
        if let Some(url) = Url::parse(&String::from_utf8_lossy(&url)) {
            assert_eq!(Url::parse(&url.to_string()).as_ref(), Some(&url));
        }
        decode(&String::from_utf8_lossy(&d.meddle(vec![b'A'; 43])));
    });
}

/// The daemon answers as before, and no part of it panicked.
fn well(s: &Site, p: &Phone) {
    wait_for("a way in", || p.connect().is_some());
    let log = std::fs::read_to_string(files::log_file(&s.home.0)).unwrap();
    assert!(!log.contains("panicked"), "{log}");
}

#[test]
#[ignore = "takes a while"]
fn a_strangers_messages() {
    let s = Site::new(Limits::default());
    s.enable(json!({ "lan": true }));
    let p = Phone::pair(&s, 0);
    let mut c = Client::sealed(&p.url, &p.key).unwrap();
    let mut n = 0;
    rounds("messages", |d| {
        let all = [
            r#"{"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":1,"device":"a","token":"b","client":{"name":"a","version":"1"}}}"#,
            r#"{"jsonrpc":"2.0","id":"a","method":"device.pair","params":{"code":"ABCDEFGHJK","name":"Phone"}}"#,
            r#"{"jsonrpc":"2.0","id":1e999,"result":{"a":[1,-0.1e-7,"\ud83d\ude00",null]}}"#,
            r#"{"id":1,"error":{"code":1,"message":"x","data":{"kind":"busy"}}}"#,
        ];
        let one = all[d.to(all.len())];
        let text = d.meddle(one.into());
        c.send_text(&String::from_utf8_lossy(&text));
        n += 1;
        // before its 30 s are over
        if n % 200 == 0 {
            c = Client::sealed(&p.url, &p.key).unwrap();
        }
    });
    well(&s, &p);
}

/// Who has the key, or is in between: broken frames, handshakes and sealed messages.
#[test]
#[ignore = "takes a while"]
fn sealed_messages() {
    let s = Site::new(Limits::default());
    s.enable(json!({ "lan": true }));
    let p = Phone::pair(&s, 0);
    let (at, path) = split(&p.url);
    let (at, key) = (Url::parse(&at).unwrap(), decode(&p.key).unwrap());
    rounds("sealed messages", |d| {
        // hung up on while there is no place
        let Ok(line) = at.dial(&path, MAX) else {
            return;
        };
        let noise = "Noise_NK_25519_ChaChaPoly_SHA256".parse().unwrap();
        let noise = snow::Builder::new(noise).prologue(b"daepilot-sealed-v1");
        let noise = noise.unwrap().remote_public_key(&key).unwrap();
        let mut noise = noise.build_initiator().unwrap();
        let mut first = vec![0; 48];
        noise.write_message(&[], &mut first).unwrap();
        if d.to(4) == 0 {
            let f = d.meddle(site::frame(BINARY, &first, true));
            let _ = line.write(&f);
            return line.shut();
        }
        let _ = line.write(&site::frame(BINARY, &first, true));
        let mut from = Reader::new(std::io::BufReader::new(&line), 1 << 20, false);
        from.binary = true;
        let Ok(Message::Binary(second)) = from.read() else {
            return;
        };
        noise.read_message(&second, &mut []).unwrap();
        let mut noise = noise.into_transport_mode().unwrap();
        for _ in 0..8 {
            let part = &br#"{"jsonrpc":"2.0","id":1,"method":"device.pair","params":{}}"#[..];
            let part = &part[..[0, 1, 20, part.len()][d.to(4)]];
            let kind = d.to(4) as u8;
            let plain = d.meddle([&[kind][..], part].concat());
            let mut out = vec![0; plain.len() + 16];
            noise.write_message(&plain, &mut out).unwrap();
            let opcode = if d.to(20) == 0 { TEXT } else { BINARY };
            if line.write(&site::frame(opcode, &out, true)).is_err() {
                break;
            }
        }
        line.shut();
    });
    well(&s, &p);
}

/// What a relay says on the daemon's line.
#[test]
#[ignore = "takes a while"]
fn a_relays_words() {
    let s = Site::new(Limits::default());
    s.enable(json!({ "lan": true }));
    let p = Phone::pair(&s, 0);
    let dice = Mutex::new(Dice(7));
    let said = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n = said.clone();
    let url = site::relay(move |mut c| {
        if c.path == "/v1/host" {
            c.greet();
            loop {
                let mut d = dice.lock().unwrap();
                let all = [
                    r#"{"open":"aZ09-_"}"#,
                    r#"{"ready":true}"#,
                    r#"{"open":["x"]}"#,
                ];
                let one = all[d.to(3)];
                let text = d.meddle(one.into());
                let text = String::from_utf8_lossy(&text).into_owned();
                if !c.send(TEXT, text.as_bytes()) {
                    return;
                }
                n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let junk = dice
            .lock()
            .unwrap()
            .meddle(site::frame(BINARY, &[1; 48], false));
        let _ = c.line.write(&junk);
        c.line.shut();
    });
    s.enable(json!({ "relay": url }));
    rounds("a relay's words", |_| {
        assert!(p.connect().is_some());
        std::thread::sleep(Duration::from_millis(100));
    });
    println!("{said:?} words");
    well(&s, &p);
}
