//! WebSocket (RFC 6455), the server's side, as much of it as handing messages on needs. Its own, because nearly all
//! connections do nothing nearly all of the time: here such a one holds no buffer worth naming, however much went
//! through it before.

use crate::{MESSAGE_MAX, Stream};
use base64::{Engine, engine::general_purpose::STANDARD};
use sha1::{Digest, Sha1};
use std::io::{Cursor, Error, ErrorKind, Result};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, Chain, ReadHalf, WriteHalf, split};
use tokio::time::timeout;

const PART: u8 = 0x0;
pub const TEXT: u8 = 0x1;
pub const BINARY: u8 = 0x2;
pub const CLOSE: u8 = 0x8;
pub const PING: u8 = 0x9;
pub const PONG: u8 = 0xA;

/// What a client's key is accepted with.
pub fn accept_key(key: &str) -> String {
    STANDARD.encode(Sha1::digest(
        format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
    ))
}

/// One frame. A message in several comes as several, and goes on so.
#[derive(Debug, PartialEq)]
pub struct Frame {
    /// the last one of its message
    pub last: bool,
    pub opcode: u8,
    pub data: Vec<u8>,
}

impl Frame {
    /// The code of a closing one, if it's one that may be sent.
    pub fn code(&self) -> u16 {
        let code = self
            .data
            .first_chunk()
            .map_or(0, |c| u16::from_be_bytes(*c));
        match code {
            1000..=1003 | 1007..=1014 | 3000..=4999 => code,
            _ => 1000,
        }
    }
}

/// What came with the handshake, then the rest.
type Bytes = Chain<Cursor<Vec<u8>>, ReadHalf<Box<dyn Stream>>>;

pub struct From {
    from: BufReader<Bytes>,
    /// a message whose last frame hasn't come: what it is, and its bytes so far
    begun: Option<(u8, usize)>,
}

pub struct To {
    to: WriteHalf<Box<dyn Stream>>,
    /// a frame was begun and not finished: nothing can follow
    broken: bool,
}

pub struct Ws {
    pub from: From,
    pub to: To,
}

fn bad(why: &str) -> Error {
    Error::new(ErrorKind::InvalidData, why)
}

impl From {
    /// The next frame. Not to be given up halfway, or the rest makes no sense. An error of kind `FileTooLarge`: more
    /// than a message may have.
    pub async fn next(&mut self) -> Result<Frame> {
        let mut head = [0; 2];
        self.from.read_exact(&mut head).await?;
        let (last, opcode) = (head[0] & 0x80 != 0, head[0] & 0x0F);
        if head[0] & 0x70 != 0 || head[1] & 0x80 == 0 {
            return Err(bad("not a client's frame"));
        }
        let len = match head[1] & 0x7F {
            126 => self.from.read_u16().await?.into(),
            127 => usize::try_from(self.from.read_u64().await?).unwrap_or(usize::MAX),
            n => n.into(),
        };
        match opcode {
            CLOSE | PING | PONG if !last || len > 125 => return Err(bad("a control frame")),
            CLOSE | PING | PONG => {}
            TEXT | BINARY | PART => {
                let (what, before) = match (opcode, self.begun) {
                    (PART, Some(begun)) => begun,
                    (TEXT | BINARY, None) => (opcode, 0),
                    _ => return Err(bad("out of turn")),
                };
                let all = before.saturating_add(len);
                if all > MESSAGE_MAX {
                    return Err(ErrorKind::FileTooLarge.into());
                }
                self.begun = (!last).then_some((what, all));
            }
            _ => return Err(bad("another opcode")),
        }
        let mut mask = [0; 4];
        self.from.read_exact(&mut mask).await?;
        let mut data = vec![0; len];
        self.from.read_exact(&mut data).await?;
        for (b, k) in data.iter_mut().zip(mask.iter().cycle()) {
            *b ^= k;
        }
        Ok(Frame { last, opcode, data })
    }

    /// The next message, if it's of this kind and in one frame: while greeting, nothing else is due.
    pub async fn message(&mut self, opcode: u8) -> Option<Vec<u8>> {
        let f = self.next().await.ok()?;
        (f.opcode == opcode && f.last).then_some(f.data)
    }
}

impl To {
    pub async fn send(&mut self, frame: &Frame) -> Result<()> {
        if self.broken {
            return Err(ErrorKind::BrokenPipe.into());
        }
        let n = frame.data.len();
        let mut out = Vec::with_capacity(n + 4);
        out.push(if frame.last { 0x80 } else { 0 } | frame.opcode);
        if n < 126 {
            out.push(n as u8);
        } else {
            out.push(126);
            // no frame is larger
            out.extend((n as u16).to_be_bytes());
        }
        out.extend(&frame.data);
        self.broken = true;
        self.to.write_all(&out).await?;
        self.to.flush().await?;
        self.broken = false;
        Ok(())
    }

    pub async fn say(&mut self, opcode: u8, data: &[u8]) -> Result<()> {
        let data = data.to_vec();
        let last = true;
        self.send(&Frame { last, opcode, data }).await
    }
}

impl Ws {
    /// `early`: what came with the handshake.
    pub fn new(stream: Box<dyn Stream>, early: Vec<u8>) -> Ws {
        let (from, to) = split(stream);
        let from = Cursor::new(early).chain(from);
        Ws {
            from: From {
                from: BufReader::with_capacity(256, from),
                begun: None,
            },
            to: To { to, broken: false },
        }
    }

    /// Closes it with a code, and gives the other side a moment to read that.
    pub async fn close(mut self, code: u16) {
        let _ = timeout(Duration::from_secs(2), async {
            self.to.say(CLOSE, &code.to_be_bytes()).await?;
            self.to.to.shutdown().await?;
            // what is left unread would take the code with it
            let mut rest = [0; 1024];
            while self.from.from.read(&mut rest).await? > 0 {}
            Ok::<_, Error>(())
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A client's frame.
    fn frame(head: u8, data: &[u8]) -> Vec<u8> {
        let mut f = vec![head];
        match data.len() {
            n if n < 126 => f.push(0x80 | n as u8),
            n if n < 65536 => {
                f.push(0x80 | 126);
                f.extend((n as u16).to_be_bytes());
            }
            n => {
                f.push(0x80 | 127);
                f.extend((n as u64).to_be_bytes());
            }
        }
        f.extend([1, 2, 3, 4]);
        f.extend(
            data.iter()
                .zip([1, 2, 3, 4].iter().cycle())
                .map(|(b, k)| b ^ k),
        );
        f
    }

    fn read(bytes: Vec<u8>) -> Vec<std::result::Result<Frame, ErrorKind>> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let (here, there) = tokio::io::duplex(16);
            drop(there);
            let mut ws = Ws::new(Box::new(here), bytes);
            let mut all = vec![];
            loop {
                let got = ws.from.next().await.map_err(|e| e.kind());
                let end = got.is_err();
                all.push(got);
                if end {
                    return all;
                }
            }
        })
    }

    #[test]
    fn the_accept_key_of_the_rfc() {
        assert_eq!(
            accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn frames_come_as_they_were_sent() {
        let f = |last, opcode, data: &[u8]| {
            Ok(Frame {
                last,
                opcode,
                data: data.to_vec(),
            })
        };
        let big = vec![7; MESSAGE_MAX];
        let bytes = [
            frame(0x82, b"a"),
            frame(0x02, b"b"),
            frame(0x89, b"p"),
            frame(0x80, b"c"),
            frame(0x82, &big),
        ];
        let want = [
            f(true, BINARY, b"a"),
            f(false, BINARY, b"b"),
            f(true, PING, b"p"),
            f(true, PART, b"c"),
            f(true, BINARY, &big),
            Err(ErrorKind::UnexpectedEof),
        ];
        assert_eq!(read(bytes.concat()), want);
    }

    #[test]
    fn broken_frames_are_refused() {
        let unmasked = vec![0x82, 0x01, b'a'];
        let huge = [&[0x82, 0xFF][..], &[0xFF; 8]].concat();
        let sum = [frame(0x02, &[0; 40_000]), frame(0x80, &[0; 40_000])].concat();
        let two = [frame(0x02, b"a"), frame(0x82, b"b")].concat();
        let cases = [
            (unmasked, ErrorKind::InvalidData),
            (frame(0xC2, b"a"), ErrorKind::InvalidData),
            (frame(0x83, b"a"), ErrorKind::InvalidData),
            (frame(0x80, b"a"), ErrorKind::InvalidData),
            (two, ErrorKind::InvalidData),
            (frame(0x09, b""), ErrorKind::InvalidData),
            (frame(0x89, &[0; 126]), ErrorKind::InvalidData),
            (huge, ErrorKind::FileTooLarge),
            (frame(0x82, &[0; MESSAGE_MAX + 1]), ErrorKind::FileTooLarge),
            (sum, ErrorKind::FileTooLarge),
        ];
        for (n, (bytes, kind)) in cases.into_iter().enumerate() {
            assert_eq!(read(bytes).pop(), Some(Err(kind)), "{n}");
        }
    }

    #[test]
    fn codes_that_may_be_sent() {
        let code = |data: &[u8]| {
            let (last, opcode, data) = (true, CLOSE, data.to_vec());
            Frame { last, opcode, data }.code()
        };
        assert_eq!(code(&4404u16.to_be_bytes()), 4404);
        assert_eq!(code(&1008u16.to_be_bytes()), 1008);
        for bad in [
            &[][..],
            &[3],
            &1005u16.to_be_bytes(),
            &1006u16.to_be_bytes(),
            &[0, 0],
        ] {
            assert_eq!(code(bad), 1000);
        }
    }
}
