//! WebSocket, as much of it as the daemon needs: a handshake, text frames, ping and close.

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::io::{BufRead, BufReader, Error, Read, Result, Write};
use std::net::TcpStream;

/// The largest frame the protocol allows.
pub const FRAME_MAX: usize = 16 * 1024 * 1024;

pub const TEXT: u8 = 0x1;
pub const CLOSE: u8 = 0x8;
pub const PING: u8 = 0x9;
pub const PONG: u8 = 0xA;

/// Bits nobody can guess: std seeds every `RandomState` from the OS.
pub fn random() -> u64 {
    RandomState::new().hash_one(std::process::id())
}

/// Asks for `/v1` on a connection just made.
pub fn handshake(stream: &mut TcpStream, port: u16) -> Result<BufReader<TcpStream>> {
    let key: Vec<u8> = [random(), random()]
        .iter()
        .flat_map(|n| n.to_le_bytes())
        .collect();
    write!(
        stream,
        "GET /v1 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
        B64.encode(key)
    )?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut status = String::new();
    // Sec-WebSocket-Accept isn't checked: it guards against caches in between, and there are none on this computer
    let mut left = 100;
    loop {
        let mut line = String::new();
        if reader.by_ref().take(8192).read_line(&mut line)? == 0 || left == 0 {
            return Err(Error::other("the daemon closed the connection"));
        }
        left -= 1;
        if status.is_empty() {
            status = line.trim().to_string();
        }
        if line.trim().is_empty() {
            break;
        }
    }
    match status.split_whitespace().nth(1) {
        Some("101") => Ok(reader),
        _ => Err(Error::other(format!("not a WebSocket: {status}"))),
    }
}

/// One whole message as a frame. A client's is masked, a server's isn't.
pub fn frame(opcode: u8, payload: &[u8], mask: Option<[u8; 4]>) -> Vec<u8> {
    let mut f = Vec::with_capacity(payload.len() + 14);
    f.push(0x80 | opcode);
    let bit = if mask.is_some() { 0x80 } else { 0 };
    match payload.len() {
        n if n < 126 => f.push(bit | n as u8),
        n if n <= 0xFFFF => {
            f.push(bit | 126);
            f.extend((n as u16).to_be_bytes());
        }
        n => {
            f.push(bit | 127);
            f.extend((n as u64).to_be_bytes());
        }
    }
    match mask {
        Some(k) => {
            f.extend(k);
            f.extend(payload.iter().enumerate().map(|(i, b)| b ^ k[i % 4]));
        }
        None => f.extend(payload),
    }
    f
}

/// The next message, put together from its fragments: (opcode, payload).
pub fn read(r: &mut impl Read, kept: &mut Vec<u8>) -> Result<(u8, Vec<u8>)> {
    loop {
        let mut head = [0u8; 2];
        r.read_exact(&mut head)?;
        let (last, opcode) = (head[0] & 0x80 != 0, head[0] & 0x0F);
        let mut len = (head[1] & 0x7F) as u64;
        if len == 126 {
            let mut b = [0u8; 2];
            r.read_exact(&mut b)?;
            len = u16::from_be_bytes(b) as u64;
        } else if len == 127 {
            let mut b = [0u8; 8];
            r.read_exact(&mut b)?;
            len = u64::from_be_bytes(b);
        }
        if len > (FRAME_MAX - kept.len().min(FRAME_MAX)) as u64 {
            return Err(Error::other("a message over 16 MB"));
        }
        let mut mask = [0u8; 4];
        if head[1] & 0x80 != 0 {
            r.read_exact(&mut mask)?;
        }
        let mut data = vec![0u8; len as usize];
        r.read_exact(&mut data)?;
        for (i, b) in data.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
        // ping, pong and close may come between the fragments of a message
        if opcode >= CLOSE {
            return Ok((opcode, data));
        }
        kept.extend(data);
        if last {
            return Ok((TEXT, std::mem::take(kept)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_of_every_length_survive() {
        for n in [0, 125, 126, 65535, 65536, 200_000] {
            let payload = vec![b'x'; n];
            for mask in [None, Some([1, 2, 3, 4])] {
                let f = frame(TEXT, &payload, mask);
                assert_eq!(
                    read(&mut f.as_slice(), &mut vec![]).unwrap(),
                    (TEXT, payload.clone())
                );
            }
        }
    }

    #[test]
    fn a_message_in_pieces_is_put_together_around_a_ping() {
        let mut bytes = vec![0x01, 2, b'a', b'b'];
        bytes.extend(frame(PING, b"p", None));
        bytes.extend([0x80, 1, b'c']);
        let (mut r, mut kept) = (bytes.as_slice(), vec![]);
        assert_eq!(read(&mut r, &mut kept).unwrap(), (PING, b"p".to_vec()));
        assert_eq!(read(&mut r, &mut kept).unwrap(), (TEXT, b"abc".to_vec()));
    }

    #[test]
    fn a_message_too_large_is_refused_before_it_is_read() {
        let mut head = vec![0x81, 127];
        head.extend((FRAME_MAX as u64 + 1).to_be_bytes());
        assert!(read(&mut head.as_slice(), &mut vec![]).is_err());
    }
}
