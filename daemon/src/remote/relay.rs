//! The daemon's line to a relay: it calls the relay and stays, and the relay says on it when a device wants in. Each
//! device then gets a connection of its own (`accept`), sealed to its end.
//!
//! The relay isn't trusted. All it can send here is a few short texts; what they start is counted, and the rest of
//! the daemon never waits for it.

use super::key::{self, Key};
use super::sealed::Sealed;
use super::{Remote, State};
use crate::module::Way;
use crate::safe;
use crate::server::files;
use crate::server::line::{Line, Reads, Transport};
use crate::server::ws::{self, Message, Reader};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use serde_json::{Value, json};
use std::io::{BufReader, Error, ErrorKind, Result};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

/// For connecting, TLS and the handshakes, together.
const DIAL: Duration = Duration::from_secs(10);
/// The relay pings every 30 s.
const SILENT: Duration = Duration::from_secs(90);
const TEXT_MAX: usize = 1024;
/// Connections to it that aren't open yet: more than the server would let wait makes no sense.
const DIALS_MAX: usize = 32;
/// A line that held this long was a good one: the next wait starts small again.
const GOOD: Duration = Duration::from_secs(60);

/// Where a relay is: `wss://name[:port]`, or `ws://127.0.0.1[:port]`, for tests.
#[derive(Clone, Debug, PartialEq)]
pub struct Url {
    tls: bool,
    /// as in a `Host` header
    at: String,
    name: String,
    port: u16,
}

impl Url {
    pub fn parse(text: &str) -> Option<Url> {
        let (tls, at) = match text.split_once("://")? {
            ("wss", at) => (true, at),
            ("ws", at) => (false, at),
            _ => return None,
        };
        let at = at.strip_suffix('/').unwrap_or(at).to_ascii_lowercase();
        let (name, port) = match at.rsplit_once(':') {
            // an IPv6 address has its colons in brackets
            Some((name, port)) if !port.ends_with(']') => {
                if !port.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                (name, port.parse().ok().filter(|p| *p != 0)?)
            }
            _ => (&at[..], if tls { 443 } else { 80 }),
        };
        let name = match name.strip_prefix('[') {
            Some(v6) => v6
                .strip_suffix(']')
                .filter(|a| a.parse::<std::net::Ipv6Addr>().is_ok())?,
            None if name.contains(':') => return None,
            None => name,
        };
        ServerName::try_from(name).ok()?;
        (tls || name == "127.0.0.1").then(|| Url {
            tls,
            name: name.into(),
            port,
            at: at.clone(),
        })
    }

    /// Opens a WebSocket to `path` there.
    pub fn dial(&self, path: &str, max: Duration) -> Result<Line> {
        let until = Instant::now() + max;
        let mut last = Error::from(ErrorKind::NotFound);
        for to in (self.name.as_str(), self.port).to_socket_addrs()? {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(ErrorKind::TimedOut.into());
            }
            match TcpStream::connect_timeout(&to, left) {
                Ok(tcp) => return self.greet(tcp, path, max, until),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn greet(&self, tcp: TcpStream, path: &str, max: Duration, until: Instant) -> Result<Line> {
        let mut line = Line::new(tcp, max)?;
        line.until(Some(until));
        if self.tls {
            let name = ServerName::try_from(self.name.clone()).map_err(Error::other)?;
            line = line.secure(tls()?, name)?;
        }
        let rest = ws::upgrade(&line, &line, &self.at, path, "")?;
        line.unread(rest);
        Ok(line)
    }
}

impl std::fmt::Display for Url {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}://{}", if self.tls { "wss" } else { "ws" }, self.at)
    }
}

/// With this computer's roots: whoever runs a relay with a certificate of their own has told it to trust that. Read
/// each time, they may change.
fn tls() -> Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    if roots.is_empty() {
        return Err(Error::other("this computer has no root certificates"));
    }
    // deprecated for want of post-quantum keys; what goes through is sealed already, and the other one needs more to build
    #[allow(deprecated)]
    let ring = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(ring)
        .with_safe_default_protocol_versions()
        .map_err(Error::other)?;
    Ok(Arc::new(
        config.with_root_certificates(roots).with_no_client_auth(),
    ))
}

/// What the daemon keeps calling.
#[derive(Clone, PartialEq)]
pub struct Relay {
    pub url: Url,
    pub token: Option<String>,
}

/// How long to wait before calling again.
fn after(wait: Duration, held: Duration) -> Duration {
    if held >= GOOD {
        Duration::from_secs(1)
    } else {
        (wait * 2).min(Duration::from_secs(60))
    }
}

/// Keeps a line to the relay for as long as it is `turn`.
pub fn keep(me: Weak<Remote>, turn: u64, relay: Relay) {
    std::thread::spawn(move || {
        let dials = Arc::new(AtomicUsize::new(0));
        let mut wait = Duration::from_secs(1);
        let mut said = String::new();
        loop {
            let Some(r) = me.upgrade() else { return };
            let Some(moves) = r.with_turn(turn, |st| st.moves) else {
                return;
            };
            let begun = Instant::now();
            let why = r.host(turn, &relay, &dials, &mut said);
            if r.with_turn(turn, |st| (st.line, st.missed) = (None, turn))
                .is_none()
            {
                return;
            }
            // what it says may be long
            let why: String = format!("no line to the relay: {why}")
                .chars()
                .take(200)
                .collect();
            if why != said {
                files::log(&r.ctx.home, &why);
                said = why;
            }
            let tick = r.net.tick;
            drop(r);
            let until = Instant::now() + wait;
            let mut hurry = false;
            while Instant::now() < until && !hurry {
                std::thread::sleep(tick.min(until.saturating_duration_since(Instant::now())));
                let now = me.upgrade().and_then(|r| r.with_turn(turn, |st| st.moves));
                let Some(now) = now else { return };
                // what the last calls met with says nothing about the network there is now
                hurry = now != moves;
            }
            wait = if hurry {
                Duration::from_secs(1)
            } else {
                after(wait, begun.elapsed().saturating_sub(wait))
            };
        }
    });
}

/// A relay's name for one device's connection: it goes into a path.
fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// One of `DIALS_MAX`, given back when it's dropped.
struct Dial(Arc<AtomicUsize>);

impl Dial {
    fn new(n: &Arc<AtomicUsize>) -> Option<Dial> {
        let before = n.fetch_add(1, Ordering::SeqCst);
        let d = Dial(n.clone());
        (before < DIALS_MAX).then_some(d)
    }
}

impl Drop for Dial {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Remote {
    /// `f` with the state, unless it was turned on or off since.
    pub(super) fn with_turn<T>(&self, turn: u64, f: impl FnOnce(&mut State) -> T) -> Option<T> {
        let mut st = self.lock();
        (st.turn == turn).then(|| f(&mut st))
    }

    /// One line, from the call to its end. Why it ended.
    fn host(
        &self,
        turn: u64,
        relay: &Relay,
        dials: &Arc<AtomicUsize>,
        said: &mut String,
    ) -> String {
        let mut closed = None;
        match self.talk(turn, relay, dials, said, &mut closed) {
            _ if closed == Some(4401) => "it wants another token".into(),
            _ if closed == Some(4429) => "it has too many".into(),
            Ok(()) => "it hung up".into(),
            Err(e) => e.to_string(),
        }
    }

    fn talk(
        &self,
        turn: u64,
        relay: &Relay,
        dials: &Arc<AtomicUsize>,
        said: &mut String,
        closed: &mut Option<u16>,
    ) -> Result<()> {
        let key = self.key()?;
        let line = Arc::new(relay.url.dial("/v1/host", DIAL)?);
        // turned off meanwhile; from here on that ends the line at once
        let Some(moved) = self.with_turn(turn, |st| {
            st.line = Some((line.clone(), false));
            st.moved
        }) else {
            return Ok(());
        };
        let mut hello = json!({ "v": 1, "key": key.public });
        if moved {
            hello["moved"] = json!(true);
        }
        if let Some(t) = &relay.token {
            hello["token"] = json!(t);
        }
        let send = |opcode, data: &[u8]| line.write(&ws::frame(opcode, data, Some(safe::random())));
        send(ws::TEXT, hello.to_string().as_bytes())?;
        let mut from = Reader::new(BufReader::new(Reads(line.clone())), TEXT_MAX, false);
        from.binary = true;
        loop {
            match from.read() {
                Ok(Message::Binary(first)) => {
                    let (second, _) = key.answer(key::RELAY, &first)?;
                    send(ws::BINARY, &second)?;
                    from.binary = false;
                }
                Ok(Message::Text(t)) => {
                    let v: Value = serde_json::from_str(&t).unwrap_or_default();
                    if v["ready"] == true {
                        self.with_turn(turn, |st| {
                            st.line = Some((line.clone(), true));
                            st.moved = false;
                        });
                        let up = "the relay is connected";
                        if said != up {
                            files::log(&self.ctx.home, up);
                            *said = up.into();
                        }
                    }
                    if let Some(id) = v["open"].as_str().filter(|id| valid_id(id)) {
                        self.fetch(turn, &relay.url, id, &key, dials);
                    }
                    line.until(Some(Instant::now() + SILENT));
                }
                Ok(Message::Ping(data)) => {
                    send(ws::PONG, &data)?;
                    if !from.binary {
                        line.until(Some(Instant::now() + SILENT));
                    }
                }
                Ok(Message::Pong) => {}
                Ok(Message::Close) => {
                    *closed = from.closed;
                    return Ok(());
                }
                Err(ws::End::Gone) => return Ok(()),
                Err(ws::End::Bad(_)) => return Err(Error::other("it isn't a relay")),
            }
        }
    }

    /// Hands the server a device's connection. It is opened on a thread of its own, if the server takes it.
    fn fetch(&self, turn: u64, url: &Url, id: &str, key: &Arc<Key>, dials: &Arc<AtomicUsize>) {
        let Some(dial) = Dial::new(dials) else { return };
        let Some(over) = self.with_turn(turn, |st| st.over.clone()) else {
            return;
        };
        let (url, path, key) = (url.clone(), format!("/v1/accept/{id}"), key.clone());
        (self.accept)(
            Way::Relay,
            Box::new(move |max| {
                let line = url.dial(&path, max)?.with(over);
                let sealed = Sealed::answer(line, &key, true)?;
                drop(dial);
                Ok(Box::new(sealed))
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn where_a_relay_may_be() {
        for (text, name, port, back) in [
            (
                "wss://r.example.com",
                "r.example.com",
                443,
                "wss://r.example.com",
            ),
            (
                "wss://R.example.com:8443/",
                "r.example.com",
                8443,
                "wss://r.example.com:8443",
            ),
            ("wss://10.0.0.1:1", "10.0.0.1", 1, "wss://10.0.0.1:1"),
            ("wss://[::1]:9", "::1", 9, "wss://[::1]:9"),
            ("wss://[::1]", "::1", 443, "wss://[::1]"),
            (
                "ws://127.0.0.1:9000",
                "127.0.0.1",
                9000,
                "ws://127.0.0.1:9000",
            ),
        ] {
            let u = Url::parse(text).unwrap_or_else(|| panic!("{text}"));
            assert_eq!((u.name.as_str(), u.port), (name, port), "{text}");
            assert_eq!(u.to_string(), back);
        }
        for bad in [
            "",
            "r.example.com",
            "https://r.example.com",
            "ws://r.example.com",
            "ws://localhost",
            "ws://127.0.0.2",
            "wss://",
            "wss://a/b",
            "wss://a?b",
            "wss://a#b",
            "wss://me@a",
            "wss://a:0",
            "wss://a:+1",
            "wss://a:99999",
            "wss://a b",
            "wss://a\r\nX: y",
            "wss://\u{202e}a",
            "wss://[a]",
            "wss://::1",
        ] {
            assert_eq!(Url::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn an_id_is_no_path() {
        assert!(valid_id("aZ09-_") && valid_id(&"a".repeat(64)));
        for bad in ["", "a/b", "..", "a b", "a\r\nb", "é", &"a".repeat(65)] {
            assert!(!valid_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn it_waits_longer_each_time() {
        let mut wait = Duration::from_secs(1);
        let all: Vec<u64> = (0..8)
            .map(|_| {
                let now = wait.as_secs();
                wait = after(wait, Duration::ZERO);
                now
            })
            .collect();
        assert_eq!(all, [1, 2, 4, 8, 16, 32, 60, 60]);
        assert_eq!(after(wait, GOOD).as_secs(), 1);
    }
}
