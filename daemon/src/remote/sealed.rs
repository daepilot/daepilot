//! `/v1/sealed`: a connection nobody in between can read, change, repeat or cut into, in a WebSocket's binary messages
//! (Noise, see docs/protocol.md). To the server it looks like any client's WebSocket: a part of a message is a frame,
//! a sign of life a pong. So the limits on frames and messages are the server's own.

use super::key::{self, Key};
use crate::safe;
use crate::server::line::{Line, Reads, Transport};
use crate::server::lock;
use crate::server::ws::{self, Message, Reader};
use snow::StatelessTransportState;
use std::io::{BufReader, Error, ErrorKind, Read, Result};
use std::sync::{Arc, Mutex};

/// The largest message Noise has, and what fits in one besides its seal and our first byte.
const NOISE_MAX: usize = 65535;
const PART_MAX: usize = NOISE_MAX - 16 - 1;

const PART: u8 = 0;
const LAST: u8 = 1;
const ALIVE: u8 = 2;
/// The daemon hangs up, and why: a close code. The one of the WebSocket around it can be anybody's.
const END: u8 = 3;

pub struct Sealed {
    line: Arc<Line>,
    noise: StatelessTransportState,
    /// we called: in the WebSocket around it our frames are masked
    calls: bool,
    /// the frames that come out are a client's
    of_client: bool,
    from: Mutex<From>,
    /// messages sent so far. Held while one is sent.
    sent: Mutex<u64>,
}

struct From {
    ws: Reader<BufReader<Reads>>,
    /// messages read so far
    read: u64,
    /// a message whose last part hasn't come
    begun: bool,
    /// a frame on its way out, and how much of it is
    frame: Vec<u8>,
    at: usize,
}

fn bad(why: &str) -> Error {
    Error::new(ErrorKind::InvalidData, why)
}

fn mask(calls: bool) -> Option<[u8; 4]> {
    calls.then(safe::random)
}

/// The next binary message. Pings of who is in between are answered; they say nothing about the other end.
fn next(line: &Line, calls: bool, ws: &mut Reader<BufReader<Reads>>) -> Result<Option<Vec<u8>>> {
    loop {
        match ws.read() {
            Ok(Message::Binary(b)) => return Ok(Some(b)),
            Ok(Message::Ping(data)) => line.write(&ws::frame(ws::PONG, &data, mask(calls)))?,
            Ok(Message::Pong) => {}
            Ok(Message::Close) => return Ok(None),
            _ => return Err(bad("not a sealed message")),
        }
    }
}

impl Sealed {
    /// The daemon's end, on a line whose WebSocket is open. `calls`: the daemon opened it, to a relay.
    pub fn answer(line: Line, key: &Key, calls: bool) -> Result<Sealed> {
        let (line, mut ws) = Sealed::open(line, calls);
        let first = next(&line, calls, &mut ws)?.ok_or(ErrorKind::UnexpectedEof)?;
        let (second, noise) = key.answer(key::SEALED, &first)?;
        line.write(&ws::frame(ws::BINARY, &second, mask(calls)))?;
        Sealed::with(line, ws, noise, calls, true)
    }

    /// A device's end: `key` is the daemon's, from the invite.
    pub fn ask(line: Line, key: &[u8; 32]) -> Result<Sealed> {
        let (line, mut ws) = Sealed::open(line, true);
        let (first, mut noise) = key::ask(key::SEALED, key)?;
        line.write(&ws::frame(ws::BINARY, &first, mask(true)))?;
        let second = next(&line, true, &mut ws)?.ok_or(ErrorKind::UnexpectedEof)?;
        key::read(&mut noise, &second)?;
        Sealed::with(line, ws, noise, true, false)
    }

    fn open(line: Line, calls: bool) -> (Arc<Line>, Reader<BufReader<Reads>>) {
        let line = Arc::new(line);
        let mut ws = Reader::new(BufReader::new(Reads(line.clone())), NOISE_MAX, !calls);
        ws.binary = true;
        (line, ws)
    }

    fn with(
        line: Arc<Line>,
        ws: Reader<BufReader<Reads>>,
        noise: snow::HandshakeState,
        calls: bool,
        of_client: bool,
    ) -> Result<Sealed> {
        line.until(None);
        Ok(Sealed {
            line,
            noise: noise
                .into_stateless_transport_mode()
                .map_err(Error::other)?,
            calls,
            of_client,
            from: Mutex::new(From {
                ws,
                read: 0,
                begun: false,
                frame: vec![],
                at: 0,
            }),
            sent: Mutex::new(0),
        })
    }

    fn send(&self, kind: u8, data: &[u8], sent: &mut u64) -> Result<()> {
        let plain = [&[kind][..], data].concat();
        let mut out = vec![0; plain.len() + 16];
        self.noise
            .write_message(*sent, &plain, &mut out)
            .map_err(Error::other)?;
        // never twice, whatever becomes of this one
        *sent += 1;
        self.line
            .write(&ws::frame(ws::BINARY, &out, mask(self.calls)))
    }

    /// The next frame for the reader. False: it was closed.
    fn unseal(&self, from: &mut From) -> Result<bool> {
        let Some(message) = next(&self.line, self.calls, &mut from.ws)? else {
            return Ok(false);
        };
        let mut plain = vec![0; message.len()];
        // counts itself: one that is changed, repeated, left out or moved doesn't open
        let n = self
            .noise
            .read_message(from.read, &message, &mut plain)
            .map_err(|_| bad("it doesn't open"))?;
        from.read += 1;
        plain.truncate(n);
        let (kind, data) = plain.split_first().ok_or_else(|| bad("empty"))?;
        // nothing to hide any more
        let mask = self.of_client.then_some([0; 4]);
        from.frame = match *kind {
            PART | LAST => {
                let opcode = if from.begun { ws::PART } else { ws::TEXT };
                from.begun = *kind == PART;
                let f = ws::frame(opcode, data, mask);
                if from.begun { ws::more(f) } else { f }
            }
            ALIVE if data.is_empty() => ws::frame(ws::PONG, &[], mask),
            END if data.len() == 2 && !self.of_client => ws::frame(ws::CLOSE, data, mask),
            _ => return Err(bad("another first byte")),
        };
        from.at = 0;
        Ok(true)
    }
}

impl Transport for Sealed {
    fn read(&self, buf: &mut [u8]) -> Result<usize> {
        let mut from = lock(&self.from);
        if from.at == from.frame.len() && !self.unseal(&mut from)? {
            return Ok(0);
        }
        let n = (&from.frame[from.at..]).read(buf)?;
        from.at += n;
        Ok(n)
    }

    fn write(&self, frame: &[u8]) -> Result<()> {
        let (opcode, data) = ws::unframe(frame).ok_or_else(|| bad("no frame"))?;
        let mut sent = lock(&self.sent);
        match opcode {
            ws::TEXT => {
                let mut left = &data[..];
                while left.len() > PART_MAX {
                    let (part, rest) = left.split_at(PART_MAX);
                    self.send(PART, part, &mut sent)?;
                    left = rest;
                }
                self.send(LAST, left, &mut sent)
            }
            ws::PING => self.send(ALIVE, &[], &mut sent),
            ws::CLOSE => {
                if self.of_client && data.len() >= 2 {
                    self.send(END, &data[..2], &mut sent)?;
                }
                let plain = 1000u16.to_be_bytes();
                self.line
                    .write(&ws::frame(ws::CLOSE, &plain, mask(self.calls)))
            }
            // an answer to a ping, which there is none of in here
            _ => Ok(()),
        }
    }

    fn quit(&self) {
        self.line.quit();
    }

    fn shut(&self) {
        self.line.shut();
    }
}
