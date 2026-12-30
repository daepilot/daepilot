//! How much a relay needs for ten thousand connections that do nothing. By hand, on a computer with nothing else to do:
//! `cargo test --release -p daepilot-relay --test load -- --ignored --nocapture`

#[path = "../../daemon/tests/common/mod.rs"]
mod common;
mod running;

use futures_util::{SinkExt, StreamExt};
use running::{Daemon, Running, fetch};
use std::time::{Duration, Instant};
use tokio::net::{TcpSocket, TcpStream};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};

/// Pairs; each is two connections to the relay.
const PAIRS: usize = 5000;
/// Daemons they are divided among.
const DAEMONS: usize = 50;

type Ws = WebSocketStream<TcpStream>;

/// From one of several addresses of this computer: one alone hasn't ports for all, and other programs need some.
async fn call(at: &str, path: &str, n: usize) -> Ws {
    let socket = TcpSocket::new_v4().unwrap();
    socket
        .bind(format!("127.0.0.{}:0", 2 + n % 8).parse().unwrap())
        .unwrap();
    let tcp = socket.connect(at.parse().unwrap()).await.unwrap();
    let config = WebSocketConfig::default()
        .read_buffer_size(1024)
        .write_buffer_size(0);
    let url = format!("ws://{at}{path}");
    tokio_tungstenite::client_async_with_config(url, tcp, Some(config))
        .await
        .unwrap()
        .0
}

/// Memory a process holds, in KB.
fn memory(pid: u32) -> u64 {
    let out = if cfg!(windows) {
        let ask = format!("(Get-Process -Id {pid}).PrivateMemorySize64 / 1024");
        std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", &ask])
            .output()
    } else {
        std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()
    };
    let out = String::from_utf8(out.unwrap().stdout).unwrap();
    out.trim().parse::<f64>().unwrap() as u64
}

#[test]
#[ignore = "ten thousand connections"]
fn ten_thousand_connections() {
    let many = (3 * PAIRS).to_string();
    let relay = Running::new(&[
        "--share",
        "64",
        "--address",
        &many,
        "--waiting",
        &many,
        "--rate",
        "100000000",
    ]);
    let (url, at) = (relay.url(), relay.at.clone());
    let empty = memory(relay.id());
    let rt = tokio::runtime::Runtime::new().unwrap();
    let begun = Instant::now();
    let mut pairs: Vec<(Ws, Ws)> = vec![];
    let mut lines = vec![];
    for d in 0..DAEMONS {
        let me = Daemon::new();
        // devices of one daemon: 64 at a time are allowed, so it is several
        let mut left = PAIRS / DAEMONS;
        while left > 0 {
            let me = if left == PAIRS / DAEMONS {
                &me
            } else {
                &Daemon::new()
            };
            let mut line = me.line(&url, me.hello()).ok().unwrap();
            for _ in 0..left.min(50) {
                let to = format!("/v1/to/{}", me.host);
                let device = rt.block_on(call(&at, &to, d));
                let id = line.hear().unwrap()["open"].as_str().unwrap().to_string();
                let accept = format!("/v1/accept/{id}");
                pairs.push((device, rt.block_on(call(&at, &accept, d))));
            }
            left -= left.min(50);
            lines.push(line);
        }
    }
    let n = 2 * pairs.len() + lines.len();
    println!("{n} connections in {:?}", begun.elapsed());
    std::thread::sleep(Duration::from_secs(2));
    let idle = memory(relay.id());
    println!(
        "idle: {} KB, {} KB each",
        idle - empty,
        (idle - empty) as f64 / n as f64
    );

    // one large message through each, then nothing again
    let begun = Instant::now();
    rt.block_on(async {
        for (device, daemon) in &mut pairs {
            let data = vec![7u8; 60_000];
            let (sent, got) = tokio::join!(device.send(Message::binary(data)), daemon.next());
            sent.unwrap();
            assert_eq!(got.unwrap().unwrap().len(), 60_000);
        }
    });
    println!("60 KB through each: {:?}", begun.elapsed());
    std::thread::sleep(Duration::from_secs(2));
    let after = memory(relay.id());
    println!(
        "idle again: {} KB, {} KB each",
        after - empty,
        (after - empty) as f64 / n as f64
    );

    // it still answers at once
    let me = Daemon::new();
    let mut line = me.line(&url, me.hello()).ok().unwrap();
    let begun = Instant::now();
    let mut device = me.device(&url);
    let daemon = fetch(&url, &mut line);
    assert!(daemon.send(b"x"));
    assert_eq!(device.get().unwrap(), b"x");
    println!("a new device: {:?}", begun.elapsed());
}
