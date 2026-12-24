//! WebSocket (RFC 6455): the handshake and text messages, both ends of it.

use crate::safe;
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use sha1::{Digest, Sha1};
use std::io::{Error, Read, Result, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

/// The largest message either side sends.
pub const MESSAGE_MAX: usize = 16 * 1024 * 1024;
const HEAD_MAX: usize = 16 * 1024;

pub(crate) const PART: u8 = 0x0;
pub(crate) const TEXT: u8 = 0x1;
pub(crate) const BINARY: u8 = 0x2;
pub(crate) const CLOSE: u8 = 0x8;
pub(crate) const PING: u8 = 0x9;
pub(crate) const PONG: u8 = 0xA;

fn accept_key(key: &str) -> String {
    B64.encode(Sha1::digest(
        format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
    ))
}

/// Reads for so long at most, however slowly it comes.
pub(super) struct Until<'a>(pub &'a TcpStream, pub Instant);

impl Read for Until<'_> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let left = self.1.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Error::other("no handshake"));
        }
        self.0.set_read_timeout(Some(left))?;
        self.0.read(buf)
    }
}

/// Reads up to the empty line. Returns the head and what came after it.
pub(super) fn read_head(mut s: impl Read) -> Result<(String, Vec<u8>)> {
    let mut got = vec![];
    let mut buf = [0u8; 2048];
    loop {
        if let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = got.split_off(end + 4);
            return Ok((String::from_utf8_lossy(&got).into_owned(), rest));
        }
        if got.len() > HEAD_MAX {
            return Err(Error::other("no handshake"));
        }
        match s.read(&mut buf)? {
            0 => return Err(Error::other("closed")),
            n => got.extend_from_slice(&buf[..n]),
        }
    }
}

pub(super) fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    let mut lines = head.lines().skip(1).filter_map(|l| l.split_once(':'));
    lines
        .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
}

/// What a listener serves: `/v1`, `/v1/sealed`, or both.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Serves {
    Plain,
    Sealed,
    Both,
}

/// The answer to a handshake: the accept key and whether it's for `/v1/sealed`, or the status that refuses it.
fn check(head: &str, serves: Serves) -> std::result::Result<(String, bool), &'static str> {
    let has = |name: &str, word: &str| {
        header(head, name)
            .is_some_and(|v| v.split(',').any(|v| v.trim().eq_ignore_ascii_case(word)))
    };
    let mut first = head.lines().next().unwrap_or("").split(' ');
    let get = first.next() == Some("GET");
    let sealed = match first.next().and_then(|p| p.split('?').next()) {
        // a web page has nothing here without the daemon's key
        Some("/v1/sealed") if get && serves != Serves::Plain => true,
        // elsewhere it can't leave this header out
        _ if header(head, "origin").is_some() => return Err("403 Forbidden"),
        Some("/v1") if get && serves != Serves::Sealed => false,
        _ => return Err("404 Not Found"),
    };
    if !has("upgrade", "websocket")
        || !has("connection", "upgrade")
        || !has("sec-websocket-version", "13")
    {
        return Err("400 Bad Request");
    }
    header(head, "sec-websocket-key")
        .map(|k| (accept_key(k), sealed))
        .ok_or("400 Bad Request")
}

/// The daemon's side of the handshake. Whether it's for `/v1/sealed`, and the bytes that already came after it. How
/// long that may take is for `s` to say.
pub fn accept<S: Copy + Read + Write>(mut s: S, serves: Serves) -> Result<(bool, Vec<u8>)> {
    let (head, rest) = read_head(s)?;
    match check(&head, serves) {
        Ok((key, sealed)) => {
            let upgrade =
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n";
            s.write_all(format!("{upgrade}Sec-WebSocket-Accept: {key}\r\n\r\n").as_bytes())?;
            Ok((sealed, rest))
        }
        Err(status) => {
            s.write_all(
                format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )?;
            Err(Error::other(status))
        }
    }
}

/// A client's side of the handshake with a daemon on this computer. `more`: extra header lines, each ending in `\r\n`.
pub fn connect(s: &TcpStream, max: Duration, more: &str) -> Result<Vec<u8>> {
    s.set_write_timeout(Some(max))?;
    upgrade(Until(s, Instant::now() + max), s, "127.0.0.1", "/v1", more)
}

/// A client's side of the handshake with any server.
pub fn upgrade(
    from: impl Read,
    mut to: impl Write,
    host: &str,
    path: &str,
    more: &str,
) -> Result<Vec<u8>> {
    let key = B64.encode(safe::random::<16>());
    let ask = "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13";
    let ask = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{ask}");
    to.write_all(format!("{ask}\r\nSec-WebSocket-Key: {key}\r\n{more}\r\n").as_bytes())?;
    let (head, rest) = read_head(from)?;
    if head.split(' ').nth(1) != Some("101")
        || header(&head, "sec-websocket-accept") != Some(&accept_key(&key))
    {
        return Err(Error::other(head.lines().next().unwrap_or("").to_string()));
    }
    Ok(rest)
}

/// One whole frame. A client's is masked, the daemon's isn't.
pub(crate) fn frame(opcode: u8, payload: &[u8], mask: Option<[u8; 4]>) -> Vec<u8> {
    let mut f = Vec::with_capacity(payload.len() + 14);
    f.push(0x80 | opcode);
    let m = if mask.is_some() { 0x80 } else { 0 };
    match payload.len() {
        n if n < 126 => f.push(m | n as u8),
        n if n <= 0xFFFF => {
            f.push(m | 126);
            f.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            f.push(m | 127);
            f.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    match mask {
        Some(k) => {
            f.extend_from_slice(&k);
            f.extend(payload.iter().zip(k.iter().cycle()).map(|(b, k)| b ^ k));
        }
        None => f.extend_from_slice(payload),
    }
    f
}

/// Not the last one of its message.
pub(crate) fn more(mut frame: Vec<u8>) -> Vec<u8> {
    frame[0] &= 0x7F;
    frame
}

/// What is in a whole frame of ours: its opcode, its payload.
pub(crate) fn unframe(f: &[u8]) -> Option<(u8, Vec<u8>)> {
    let at = match f.get(1)? & 0x7F {
        126 => 4,
        127 => 10,
        _ => 2,
    };
    let (opcode, masked) = (f[0] & 0x0F, f[1] & 0x80 != 0);
    if !masked {
        return Some((opcode, f.get(at..)?.to_vec()));
    }
    let (mask, data) = f.get(at..)?.split_at_checked(4)?;
    let data = data.iter().zip(mask.iter().cycle()).map(|(b, k)| b ^ k);
    Some((opcode, data.collect()))
}

pub fn text(s: &str) -> Vec<u8> {
    frame(TEXT, s.as_bytes(), None)
}
pub fn ping() -> Vec<u8> {
    frame(PING, b"", None)
}
pub fn pong(data: &[u8]) -> Vec<u8> {
    frame(PONG, data, None)
}
pub fn close(code: u16) -> Vec<u8> {
    frame(CLOSE, &code.to_be_bytes(), None)
}
pub fn client_text(s: &str) -> Vec<u8> {
    frame(TEXT, s.as_bytes(), Some(safe::random()))
}
pub fn client_pong(data: &[u8]) -> Vec<u8> {
    frame(PONG, data, Some(safe::random()))
}

#[derive(Debug, PartialEq)]
pub enum Message {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong,
    Close,
}

#[derive(Debug, PartialEq)]
pub enum End {
    /// the other side is gone
    Gone,
    /// it broke the rules: the code to close with
    Bad(u16),
}

impl From<Error> for End {
    fn from(_: Error) -> End {
        End::Gone
    }
}

/// Reads messages, putting fragments together.
pub struct Reader<R> {
    from: R,
    /// the largest message taken, its fragments together
    pub max: usize,
    /// whether the other side is a client, which masks its frames
    masked: bool,
    /// binary messages are taken, not text
    pub binary: bool,
    begun: Option<Vec<u8>>,
    /// what the other side closed with
    pub closed: Option<u16>,
}

impl<R: Read> Reader<R> {
    pub fn new(from: R, max: usize, masked: bool) -> Reader<R> {
        Reader {
            from,
            max,
            masked,
            binary: false,
            begun: None,
            closed: None,
        }
    }

    pub fn read(&mut self) -> std::result::Result<Message, End> {
        loop {
            let mut h = [0u8; 2];
            self.from.read_exact(&mut h)?;
            let (last, opcode) = (h[0] & 0x80 != 0, h[0] & 0x0F);
            if h[0] & 0x70 != 0 || (h[1] & 0x80 != 0) != self.masked {
                return Err(End::Bad(1002));
            }
            let len = match h[1] & 0x7F {
                126 => {
                    let mut b = [0u8; 2];
                    self.from.read_exact(&mut b)?;
                    u16::from_be_bytes(b) as u64
                }
                127 => {
                    let mut b = [0u8; 8];
                    self.from.read_exact(&mut b)?;
                    u64::from_be_bytes(b)
                }
                n => n as u64,
            };
            let control = opcode >= 0x8;
            if control && (!last || len > 125) {
                return Err(End::Bad(1002));
            }
            let before = if control {
                0
            } else {
                self.begun.as_ref().map_or(0, Vec::len)
            };
            if len > (self.max - before.min(self.max)) as u64 {
                return Err(End::Bad(1009));
            }
            let mut mask = [0u8; 4];
            if self.masked {
                self.from.read_exact(&mut mask)?;
            }
            // grows as the bytes come: a header alone takes no memory
            let mut data = vec![];
            if self.from.by_ref().take(len).read_to_end(&mut data)? as u64 != len {
                return Err(End::Gone);
            }
            for (b, k) in data.iter_mut().zip(mask.iter().cycle()) {
                *b ^= k;
            }
            match opcode {
                PING => return Ok(Message::Ping(data)),
                PONG => return Ok(Message::Pong),
                CLOSE => {
                    self.closed = data.first_chunk().map(|c| u16::from_be_bytes(*c));
                    return Ok(Message::Close);
                }
                TEXT | BINARY if (opcode == BINARY) != self.binary => return Err(End::Bad(1003)),
                TEXT | BINARY if self.begun.is_none() => self.begun = Some(data),
                PART => match &mut self.begun {
                    Some(b) => b.extend_from_slice(&data),
                    None => return Err(End::Bad(1002)),
                },
                _ => return Err(End::Bad(1002)),
            }
            if last {
                let whole = self.begun.take().unwrap_or_default();
                if self.binary {
                    return Ok(Message::Binary(whole));
                }
                return String::from_utf8(whole)
                    .map(Message::Text)
                    .map_err(|_| End::Bad(1007));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const K: Option<[u8; 4]> = Some([1, 2, 3, 4]);

    fn reader(bytes: Vec<u8>, max: usize) -> Reader<std::io::Cursor<Vec<u8>>> {
        Reader::new(std::io::Cursor::new(bytes), max, true)
    }

    #[test]
    fn the_accept_key_of_the_rfc() {
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn every_length_form_survives() {
        for n in [0, 1, 125, 126, 65535, 65536] {
            let s = "x".repeat(n);
            assert_eq!(
                reader(client_text(&s), MESSAGE_MAX).read(),
                Ok(Message::Text(s))
            );
        }
    }

    #[test]
    fn fragments_are_one_message_with_a_ping_between_them() {
        let bytes = [
            more(frame(TEXT, "안".as_bytes().split_at(1).0, K)),
            frame(PING, b"p", K),
            more(frame(0, "안".as_bytes().split_at(1).1, K)),
            frame(0, b"!", K),
        ];
        let mut r = reader(bytes.concat(), 100);
        assert_eq!(r.read(), Ok(Message::Ping(b"p".to_vec())));
        assert_eq!(r.read(), Ok(Message::Text("안!".into())));
        assert_eq!(r.read(), Err(End::Gone));
    }

    #[test]
    fn the_limit_counts_all_fragments_and_needs_no_payload() {
        let bytes = [more(frame(TEXT, &[b'a'; 60], K)), frame(0, &[b'a'; 60], K)].concat();
        assert_eq!(reader(bytes, 100).read(), Err(End::Bad(1009)));
        // only the header of a huge one
        let huge = [&[0x81, 0xFF][..], &u64::MAX.to_be_bytes()].concat();
        assert_eq!(reader(huge, 100).read(), Err(End::Bad(1009)));
    }

    #[test]
    fn broken_frames_are_refused() {
        let cases = [
            (frame(TEXT, b"a", None), 1002),
            (frame(0, b"a", K), 1002),
            (
                [more(frame(TEXT, b"a", K)), frame(TEXT, b"b", K)].concat(),
                1002,
            ),
            (more(frame(PING, b"", K)), 1002),
            (frame(PING, &[0; 126], K), 1002),
            (frame(0x2, b"a", K), 1003),
            (frame(TEXT, &[0xFF], K), 1007),
        ];
        for (bytes, code) in cases {
            assert_eq!(reader(bytes, 1000).read(), Err(End::Bad(code)));
        }
    }

    #[test]
    fn handshakes_that_are_refused() {
        let good = "GET /v1 HTTP/1.1\r\nUpgrade: websocket\r\nConnection: keep-alive, Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: k\r\n\r\n";
        let check = |head: &str| check(head, Serves::Plain).map(drop);
        assert_eq!(check(good), Ok(()));
        let origin = good.replace("Upgrade: websocket", "Upgrade: websocket\r\norigin: null");
        assert_eq!(check(&origin), Err("403 Forbidden"));
        assert_eq!(check(&good.replace("/v1", "/")), Err("404 Not Found"));
        assert_eq!(check(&good.replace("GET", "POST")), Err("404 Not Found"));
        assert_eq!(check(&good.replace("13", "8")), Err("400 Bad Request"));
        assert_eq!(check(""), Err("404 Not Found"));
        assert_eq!(
            check(&good.replace("/v1", "/v1/sealed")),
            Err("404 Not Found")
        );
    }

    #[test]
    fn a_web_page_may_come_sealed_only() {
        let ask = |path: &str, serves| {
            let head = format!(
                "GET {path} HTTP/1.1\r\nOrigin: https://a.example\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: k\r\n\r\n"
            );
            check(&head, serves).map(|(_, sealed)| sealed)
        };
        for serves in [Serves::Sealed, Serves::Both] {
            assert_eq!(ask("/v1/sealed", serves), Ok(true));
            assert_eq!(ask("/v1", serves), Err("403 Forbidden"));
        }
        assert_eq!(ask("/v1/sealed", Serves::Plain), Err("403 Forbidden"));
    }

    #[test]
    fn a_frame_comes_apart_again() {
        for n in [0, 1, 126, 70_000] {
            let data = vec![7; n];
            for mask in [None, K] {
                let f = frame(BINARY, &data, mask);
                assert_eq!(unframe(&f), Some((BINARY, data.clone())));
            }
        }
        assert_eq!(unframe(&[0x81]), None);
        assert_eq!(unframe(&[0x81, 0xFE, 0]), None);
    }

    #[test]
    fn binary_messages_or_text_never_both() {
        let mut r = reader(
            [frame(BINARY, b"a", K), frame(CLOSE, &[0x11, 0x31], K)].concat(),
            100,
        );
        r.binary = true;
        assert_eq!(r.read(), Ok(Message::Binary(b"a".to_vec())));
        assert_eq!((r.read(), r.closed), (Ok(Message::Close), Some(4401)));
        let mut r = reader(frame(TEXT, b"a", K), 100);
        r.binary = true;
        assert_eq!(r.read(), Err(End::Bad(1003)));
    }
}
