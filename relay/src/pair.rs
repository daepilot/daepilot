//! A device: its daemon is told to fetch it, then what one sends goes to the other.

use crate::ws::{CLOSE, Frame, From, PING, PONG, TEXT, To, Ws};
use crate::{Count, HostId, OpenId, Relay, SOON, leave};
use std::io::ErrorKind;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Mutex as Turns, oneshot};
use tokio::time::{Instant, sleep_until, timeout};

/// A place among a daemon's devices.
struct Seat {
    relay: Arc<Relay>,
    host: HostId,
}

impl Drop for Seat {
    fn drop(&mut self) {
        leave(&mut self.relay.lock().devices, &self.host);
    }
}

/// A device waiting for its daemon: forgotten when it stops waiting.
struct Open {
    relay: Arc<Relay>,
    id: OpenId,
}

impl Drop for Open {
    fn drop(&mut self) {
        self.relay.lock().opens.remove(&self.id);
    }
}

/// The daemon's end. Err: the code to close with.
async fn fetch(relay: &Arc<Relay>, host: HostId) -> Result<(crate::Fetched, Seat), u16> {
    let (tx, fetched) = oneshot::channel();
    let mut id = OpenId::default();
    getrandom::fill(&mut id).map_err(|_| 1011u16)?;
    let (_open, seat) = {
        let mut st = relay.lock();
        let line = st.hosts.get(&host).ok_or(4404u16)?.opens.clone();
        let n = st.devices.entry(host).or_default();
        if *n >= relay.options.devices {
            return Err(4429);
        }
        *n += 1;
        st.opens.insert(id, tx);
        drop(st);
        let relay = relay.clone();
        let (open, seat) = (
            Open {
                relay: relay.clone(),
                id,
            },
            Seat { relay, host },
        );
        // it has more to hear of than it takes
        line.try_send(id).map_err(|_| 4408u16)?;
        (open, seat)
    };
    match timeout(SOON, fetched).await {
        Ok(Ok(daemon)) => Ok((daemon, seat)),
        _ => Err(4408),
    }
}

pub async fn serve(relay: Arc<Relay>, mut ws: Ws, host: HostId, waiting: Count) {
    let fetched = tokio::select! {
        f = Box::pin(fetch(&relay, host)) => f,
        () = relay.stopping() => Err(1001),
    };
    drop(waiting);
    let ((mut daemon, _place), _seat) = match fetched {
        Ok(f) => f,
        Err(code) => {
            relay.refused.fetch_add(1, Ordering::SeqCst);
            return ws.close(code).await;
        }
    };
    let _joined = Count::of(&relay, |r| &r.joined);
    let flow = Flow::new(relay.options.rate);
    let code = {
        // what comes from one goes to the other, but the answer to its pings goes back
        let (to_device, to_daemon) = (Turns::new(&mut ws.to), Turns::new(&mut daemon.to));
        tokio::select! {
            code = pump(&mut ws.from, &to_daemon, &to_device, &flow) => code,
            code = pump(&mut daemon.from, &to_device, &to_daemon, &flow) => code,
            () = flow.idle(relay.options.idle) => 1008,
            () = relay.stopping() => 1001,
        }
    };
    tokio::join!(ws.close(code), daemon.close(code));
}

/// After a pause, as much as goes through in this time goes at once.
const BURST: Duration = Duration::from_secs(1);
/// What a frame costs besides its data.
const FRAME_COST: usize = 8;

/// How much goes through and when.
pub struct Flow {
    rate: u64,
    /// what went through is paid for up to this time
    paid: Mutex<Instant>,
    last: Mutex<Instant>,
}

impl Flow {
    pub fn new(rate: u64) -> Flow {
        let now = Instant::now();
        Flow {
            rate: rate.max(1),
            paid: Mutex::new(now - BURST),
            last: Mutex::new(now),
        }
    }

    /// Waits until this frame may be dealt with, whatever it is: a ping that is answered costs as much as a message.
    pub async fn pay(&self, frame: &Frame) {
        let n = frame.data.len() + FRAME_COST;
        let until = {
            let mut paid = self.paid.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            *paid = (*paid).max(now - BURST) + Duration::from_secs_f64(n as f64 / self.rate as f64);
            *paid
        };
        sleep_until(until).await;
    }

    fn moved(&self) {
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    async fn idle(&self, max: Duration) {
        loop {
            let last = *self.last.lock().unwrap_or_else(|e| e.into_inner());
            if last.elapsed() >= max {
                return;
            }
            sleep_until(last + max).await;
        }
    }
}

/// One way, until it ends. The code to close both with.
async fn pump(from: &mut From, to: &Turns<&mut To>, back: &Turns<&mut To>, flow: &Flow) -> u16 {
    loop {
        let frame = match from.next().await {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::FileTooLarge => return 1009,
            Err(e) if e.kind() == ErrorKind::InvalidData => return 1002,
            Err(_) => return 1001,
        };
        if frame.opcode == CLOSE {
            return frame.code();
        }
        flow.pay(&frame).await;
        let sent = match frame.opcode {
            TEXT => return 1003,
            PONG => continue,
            PING => back.lock().await.say(PONG, &frame.data).await,
            _ => {
                flow.moved();
                to.lock().await.send(&frame).await
            }
        };
        if sent.is_err() {
            return 1001;
        }
    }
}
