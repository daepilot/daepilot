//! A daemon's line: it shows that it has its key, then hears of the devices that call.

use crate::pair::Flow;
use crate::ws::{BINARY, CLOSE, PING, PONG, TEXT, To, Ws};
use crate::{Count, Host, HostId, OpenId, Relay, SOON, State, knows};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{Instant, interval, timeout};

const PINGS: Duration = Duration::from_secs(30);
const SILENT: Duration = Duration::from_secs(90);
/// Devices it may still have to hear of.
const OPENS: usize = 64;

#[derive(Deserialize)]
struct Hello {
    v: u32,
    key: String,
    token: Option<String>,
    /// it calls from another address than before
    #[serde(default)]
    moved: bool,
}

/// Which daemon it is, and whether it moved. Err: the code to close with.
async fn greet(relay: &Relay, ws: &mut Ws) -> Result<(HostId, bool), u16> {
    let text = ws.from.message(TEXT).await.ok_or(1002u16)?;
    let hello: Hello = serde_json::from_slice(&text).map_err(|_| 1002u16)?;
    if hello.v != 1 {
        return Err(1002);
    }
    if !knows(&relay.options, hello.token.as_deref()) {
        return Err(4401);
    }
    let key = URL_SAFE_NO_PAD.decode(&hello.key).map_err(|_| 1002u16)?;
    if key.len() != 32 {
        return Err(1002);
    }
    let host = Sha256::digest(&key).into();
    if full(relay, &relay.lock(), &host) {
        return Err(4429);
    }
    prove(ws, &key).await.ok_or(1008u16)?;
    Ok((host, hello.moved))
}

/// Has it answer a handshake only who has the private half of `key` can.
async fn prove(ws: &mut Ws, key: &[u8]) -> Option<()> {
    let mut h = snow::Builder::new("Noise_NK_25519_ChaChaPoly_SHA256".parse().ok()?)
        .prologue(b"daepilot-relay-v1")
        .and_then(|b| b.remote_public_key(key))
        .and_then(snow::Builder::build_initiator)
        .ok()?;
    let mut first = vec![0; 48];
    let n = h.write_message(&[], &mut first).ok()?;
    first.truncate(n);
    ws.to.say(BINARY, &first).await.ok()?;
    let second = ws.from.message(BINARY).await?;
    let mut payload = vec![0; second.len()];
    let n = h.read_message(&second, &mut payload).ok()?;
    (n == 0 && h.is_handshake_finished()).then_some(())
}

fn full(relay: &Relay, st: &State, host: &HostId) -> bool {
    st.hosts.len() >= relay.options.hosts && !st.hosts.contains_key(host)
}

/// Its place, which an earlier line of it loses: that one ends. False: others have come since.
fn take(relay: &Relay, host: HostId, line: Host) -> bool {
    let mut st = relay.lock();
    let room = !full(relay, &st, &host);
    if room {
        st.hosts.insert(host, line);
    }
    room
}

pub async fn serve(relay: Arc<Relay>, mut ws: Ws, waiting: Count) {
    let greeted = Box::pin(timeout(SOON, greet(&relay, &mut ws))).await;
    let (host, moved) = match greeted.unwrap_or(Err(1008)) {
        Ok(it) => it,
        Err(code) => {
            relay.refused.fetch_add(1, Ordering::SeqCst);
            return ws.close(code).await;
        }
    };
    let (tx, opens) = mpsc::channel(OPENS);
    let serial = relay.next.fetch_add(1, Ordering::SeqCst);
    if !take(&relay, host, Host { opens: tx, serial }) {
        relay.refused.fetch_add(1, Ordering::SeqCst);
        return ws.close(4429).await;
    }
    if moved && let Some(d) = relay.lock().devices.get(&host) {
        // they would find out by themselves after 90 s
        d.moved.send_replace(());
    }
    let code = talk(&relay, &mut ws, opens, waiting).await;
    {
        let mut st = relay.lock();
        if st.hosts.get(&host).is_some_and(|h| h.serial == serial) {
            st.hosts.remove(&host);
        }
    }
    ws.close(code).await;
}

/// Until it ends. The code to close with.
async fn talk(
    relay: &Relay,
    ws: &mut Ws,
    mut opens: mpsc::Receiver<OpenId>,
    waiting: Count,
) -> u16 {
    let Ws { from, to } = ws;
    // one that doesn't read is gone
    async fn say(to: &mut To, opcode: u8, data: &[u8]) -> bool {
        matches!(timeout(SOON, to.say(opcode, data)).await, Ok(Ok(())))
    }
    if !say(to, TEXT, br#"{"ready":true}"#).await {
        return 1008;
    }
    drop(waiting);
    let mut ping = interval(PINGS);
    ping.reset();
    let mut heard = Instant::now();
    let flow = Flow::new(relay.options.rate);
    loop {
        // kept until it's there: a frame can't be given up halfway
        let next = from.next();
        tokio::pin!(next);
        let got = loop {
            tokio::select! {
                got = &mut next => break got,
                open = opens.recv() => {
                    let Some(id) = open else { return 1000 };
                    let open = format!(r#"{{"open":"{}"}}"#, URL_SAFE_NO_PAD.encode(id));
                    if !say(to, TEXT, open.as_bytes()).await {
                        return 1008;
                    }
                }
                _ = ping.tick() => {
                    if heard.elapsed() > SILENT || !say(to, PING, &[]).await {
                        return 1008;
                    }
                }
                () = relay.stopping() => return 1001,
            }
        };
        if let Ok(f) = &got {
            flow.pay(f).await;
        }
        match got {
            Ok(f) if f.opcode == PING => {
                if !say(to, PONG, &f.data).await {
                    return 1008;
                }
            }
            Ok(f) if f.opcode == PONG => {}
            Ok(f) if f.opcode == CLOSE => return 1000,
            // it has nothing more to say
            Ok(_) => return 1003,
            Err(_) => return 1000,
        }
        heard = Instant::now();
    }
}
