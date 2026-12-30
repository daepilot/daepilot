//! Nonsense for what reads bytes of strangers: `cargo test --release -p daepilot-relay --lib -- --ignored`. For so many
//! seconds each: `FUZZ_SECONDS`.

use crate::http::handshake;
use crate::ws::{CLOSE, PING, PONG, Ws};
use crate::{MESSAGE_MAX, Stream};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

/// Numbers that look random, the same ones in every run.
struct Dice(u64);

impl Dice {
    fn to(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n.max(1) as u64) as usize
    }

    /// Changes, doubles, drops and adds bytes here and there.
    fn meddle(&mut self, mut b: Vec<u8>) -> Vec<u8> {
        for _ in 0..self.to(6) {
            let (at, n) = (self.to(b.len() + 1), self.to(9));
            let end = (at + n).min(b.len());
            match self.to(5) {
                0 => b.truncate(at),
                1 => drop(b.drain(at..end)),
                2 => {
                    let part = b[at..end].to_vec();
                    b.splice(at..at, part).for_each(drop);
                }
                3 if at < b.len() => b[at] = [0, 1, 125, 126, 127, 128, 254, 255][self.to(8)],
                _ if at < b.len() => b[at] ^= 1 << self.to(8),
                _ => {}
            }
        }
        b
    }
}

fn rounds(what: &str, mut f: impl AsyncFnMut(&mut Dice)) {
    let seconds = std::env::var("FUZZ_SECONDS").ok();
    let max = Duration::from_secs(seconds.and_then(|s| s.parse().ok()).unwrap_or(20));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (mut dice, begun, mut n) = (Dice(0x9E37_79B9_7F4A_7C15), Instant::now(), 0u64);
    while begun.elapsed() < max {
        rt.block_on(f(&mut dice));
        n += 1;
    }
    println!("{what}: {n} rounds");
}

#[test]
#[ignore = "takes a while"]
fn frames() {
    rounds("frames", async |d| {
        let mut bytes = vec![];
        for _ in 0..d.to(5) {
            bytes.push([0, 0x80, 0x01, 0x81, 0x02, 0x82, 0x88, 0x89, 0x8A][d.to(9)]);
            let n = [0, 1, 125, 126, 300, 40_000, 65_535][d.to(7)];
            if n < 126 {
                bytes.push(0x80 | n as u8);
            } else {
                bytes.extend([0xFE, (n >> 8) as u8, n as u8]);
            }
            bytes.extend([1, 2, 3, 4]);
            bytes.resize(bytes.len() + n, 7);
        }
        let (here, there) = duplex(16);
        drop(there);
        let mut ws = Ws::new(Box::new(here), d.meddle(bytes));
        let mut all = 0;
        while let Ok(f) = ws.from.next().await {
            assert_ne!(f.code(), 1005);
            if matches!(f.opcode, CLOSE | PING | PONG) {
                assert!(f.last && f.data.len() <= 125);
                continue;
            }
            all += f.data.len();
            assert!(all <= MESSAGE_MAX);
            if f.last {
                all = 0;
            }
        }
    });
}

#[test]
#[ignore = "takes a while"]
fn heads() {
    rounds("heads", async |d| {
        let id = "A".repeat(43);
        let path = ["/v1/host", "/v1/to/", "/v1/accept/", "/healthz"][d.to(4)];
        let head = format!(
            "GET {path}{id} HTTP/1.1\r\nX-Forwarded-For: 1.1.1.1, 2.2.2.2\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: k\r\n\r\nrest"
        );
        let (here, mut there) = duplex(1 << 16);
        there.write_all(&d.meddle(head.into())).await.unwrap();
        there.shutdown().await.unwrap();
        let mut here: Box<dyn Stream> = Box::new(here);
        let went = handshake(&mut here).await;
        drop(here);
        let mut said = String::new();
        there.read_to_string(&mut said).await.unwrap();
        let up = matches!(went, Ok(Some(_)));
        assert_eq!(up, said.starts_with("HTTP/1.1 101 "));
        assert!(said.is_empty() || said.matches("\r\n\r\n").count() == 1);
    });
}
