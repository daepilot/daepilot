//! A relay's process, and callers that needn't be a daemon or a device.
#![allow(dead_code)]

use crate::common::site::{BINARY, TEXT, frame};
use crate::common::{MAX, split};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use daepilot::remote::Url;
use daepilot::server::line::{Line, Reads, Transport};
use daepilot::server::ws::{Message, Reader};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

/// Ended with the test.
pub struct Running {
    child: Child,
    pub at: String,
}

impl Running {
    pub fn new(args: &[&str]) -> Running {
        Running::on("127.0.0.1:0", args)
    }

    pub fn on(listen: &str, args: &[&str]) -> Running {
        let mut relay = Command::new(env!("CARGO_BIN_EXE_daepilot-relay"));
        Running::by(relay.args(["--listen", listen]).args(args))
    }

    pub fn by(command: &mut Command) -> Running {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut said = String::new();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        out.read_line(&mut said).unwrap();
        let at = said
            .trim()
            .strip_prefix("listening on ")
            .expect("an address");
        Running {
            at: at.into(),
            child,
        }
    }

    pub fn url(&self) -> String {
        format!("ws://{}", self.at)
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// `kill <pid>`: its exit code.
    #[cfg(unix)]
    pub fn end(mut self) -> Option<i32> {
        let id = self.id().to_string();
        assert!(Command::new("kill").arg(id).status().unwrap().success());
        self.child.wait().unwrap().code()
    }

    /// Gone without a word, as in a crash.
    pub fn kill(mut self) -> String {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        self.at.clone()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Any WebSocket to a relay.
pub struct Raw {
    pub line: Arc<Line>,
    pub from: Reader<BufReader<Reads>>,
}

impl Raw {
    pub fn to(url: &str) -> std::io::Result<Raw> {
        let (at, path) = split(url);
        let line = Arc::new(Url::parse(&at).unwrap().dial(&path, MAX)?);
        let mut from = Reader::new(BufReader::new(Reads(line.clone())), 1 << 20, false);
        from.binary = true;
        Ok(Raw { line, from })
    }

    pub fn send(&self, data: &[u8]) -> bool {
        self.line.write(&frame(BINARY, data, true)).is_ok()
    }

    pub fn say(&self, text: &str) -> bool {
        self.line.write(&frame(TEXT, text.as_bytes(), true)).is_ok()
    }

    fn next(&mut self) -> Option<Message> {
        loop {
            match self.from.read().ok()? {
                Message::Ping(_) | Message::Pong => {}
                Message::Close => return None,
                m => return Some(m),
            }
        }
    }

    pub fn get(&mut self) -> Option<Vec<u8>> {
        self.from.binary = true;
        match self.next()? {
            Message::Binary(b) => Some(b),
            _ => None,
        }
    }

    pub fn hear(&mut self) -> Option<Value> {
        self.from.binary = false;
        match self.next()? {
            Message::Text(t) => serde_json::from_str(&t).ok(),
            _ => None,
        }
    }

    /// The code it was closed with; what came before is dropped.
    pub fn closed(&mut self) -> Option<u16> {
        while self.next().is_some() {}
        self.from.closed
    }
}

/// A daemon's key, as far as a relay is concerned.
pub struct Daemon {
    keys: snow::Keypair,
    pub host: String,
}

impl Daemon {
    pub fn new() -> Daemon {
        let noise = snow::Builder::new("Noise_NK_25519_ChaChaPoly_SHA256".parse().unwrap());
        let keys = noise.generate_keypair().unwrap();
        let host = URL_SAFE_NO_PAD.encode(Sha256::digest(&keys.public));
        Daemon { keys, host }
    }

    pub fn hello(&self) -> Value {
        json!({ "v": 1, "key": URL_SAFE_NO_PAD.encode(&self.keys.public) })
    }

    /// Answers the relay's handshake. False: it closed the line instead of starting one.
    pub fn prove(&self, raw: &mut Raw) -> bool {
        let Some(first) = raw.get() else { return false };
        let mut h = snow::Builder::new("Noise_NK_25519_ChaChaPoly_SHA256".parse().unwrap())
            .prologue(b"daepilot-relay-v1")
            .unwrap()
            .local_private_key(&self.keys.private)
            .unwrap()
            .build_responder()
            .unwrap();
        let mut second = [1; 48];
        // made for another key: nonsense goes back
        if h.read_message(&first, &mut []).is_ok() {
            h.write_message(&[], &mut second).unwrap();
        }
        raw.send(&second)
    }

    /// Its line, once it's ready. Err: the code it was closed with, if it got that far.
    pub fn line(&self, relay: &str, hello: Value) -> Result<Raw, Option<u16>> {
        let mut raw = Raw::to(&format!("{relay}/v1/host")).map_err(|_| None)?;
        raw.say(&hello.to_string());
        if self.prove(&mut raw) && raw.hear() == Some(json!({ "ready": true })) {
            return Ok(raw);
        }
        Err(raw.closed())
    }

    pub fn device(&self, relay: &str) -> Raw {
        Raw::to(&format!("{relay}/v1/to/{}", self.host)).unwrap()
    }
}

/// Fetches the next device the relay tells of on `line`.
pub fn fetch(relay: &str, line: &mut Raw) -> Raw {
    let open = line.hear().expect("a device");
    let id = open["open"].as_str().expect("its id");
    Raw::to(&format!("{relay}/v1/accept/{id}")).unwrap()
}
