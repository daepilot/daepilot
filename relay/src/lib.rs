//! `daepilot-relay`: joins a daemon and its devices when neither can call the other. Both call here; the relay hands
//! binary messages from one to the other as they are. The contract is in docs/protocol.md, "Relay".
//!
//! What it can't do: read or change anything (it's sealed from end to end), or say to be a daemon (a device knows its
//! daemon's key). What it knows while it runs: addresses, daemons' public keys, who is connected to whom, when and how
//! much. It writes none of that down, only counts.
//!
//! Protects itself against: too many connections (in all, from one address, for one daemon, of those that aren't what
//! they'll be yet), large messages, much traffic, connections nobody uses, and who says to be a daemon without having
//! its key. A daemon's `host` isn't a secret: whoever has it can see whether that daemon is connected here, and from
//! one address can take some of the places for its devices. Doesn't protect against many addresses at once: that is for
//! what is in front of it.
//!
//! One task for each connection, not a thread: nearly all of them do nothing nearly all of the time.

#[cfg(test)]
mod fuzz;
mod host;
mod http;
mod pair;
mod ws;

use daepilot_protocol::same;
use std::collections::HashMap;
use std::future::Future;
use std::io::{Error, Result};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, sleep, timeout};
use tokio_rustls::TlsAcceptor;
use ws::Ws;

/// For a handshake, for the daemon to take a device, and for one message to be taken.
const SOON: Duration = Duration::from_secs(10);
/// The largest message of Noise.
const MESSAGE_MAX: usize = 65535;

#[derive(Clone, Debug, PartialEq)]
pub struct Options {
    /// only daemons that know it may use this relay
    pub token: Option<String>,
    /// daemons
    pub hosts: usize,
    /// devices connected to one daemon
    pub devices: usize,
    /// of those, from one address
    pub share: usize,
    /// connections from one address (IPv6: one /56, what a home gets)
    pub address: usize,
    /// connections that aren't a daemon's line or a joined device yet
    pub waiting: usize,
    /// bytes per second between one device and its daemon, both ways together, and from a daemon's line
    pub rate: u64,
    /// a device that sends and gets nothing for this long is hung up on
    pub idle: Duration,
    /// the address is in `X-Forwarded-For`, set by the proxy in front
    pub proxy: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            token: None,
            hosts: 5000,
            devices: 64,
            share: 16,
            address: 256,
            waiting: 1000,
            rate: 4 * 1024 * 1024,
            // both ends give a sign of life every 30 s
            idle: Duration::from_secs(120),
            proxy: false,
        }
    }
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// SHA-256 of a daemon's public key.
type HostId = [u8; 32];
type OpenId = [u8; 16];

/// A daemon's line, as others see it.
struct Host {
    /// tells it which device to fetch. Gone: another line has its place.
    opens: mpsc::Sender<OpenId>,
    /// which line it is
    serial: u64,
}

/// The daemon's end of a device's connection, and its place among those of its address.
type Fetched = (Ws, Place);

#[derive(Default)]
struct State {
    hosts: HashMap<HostId, Host>,
    /// devices of each daemon, connected or waiting. Apart from `hosts`: they stay when the line is made anew.
    devices: HashMap<HostId, Devices>,
    /// how many of them come from one address
    shares: HashMap<(HostId, IpAddr), usize>,
    /// devices waiting for their daemon
    opens: HashMap<OpenId, oneshot::Sender<Fetched>>,
    addresses: HashMap<IpAddr, usize>,
}

#[derive(Default)]
struct Devices {
    n: usize,
    /// says that the daemon has another address: what it had open before is dead
    moved: watch::Sender<()>,
}

struct Relay {
    options: Options,
    tls: Option<TlsAcceptor>,
    state: Mutex<State>,
    stop: watch::Receiver<bool>,
    next: AtomicU64,
    connections: AtomicUsize,
    waiting: AtomicUsize,
    joined: AtomicUsize,
    refused: AtomicUsize,
}

/// Counts something for as long as it's kept.
struct Count {
    relay: Arc<Relay>,
    of: fn(&Relay) -> &AtomicUsize,
}

impl Count {
    fn of(relay: &Arc<Relay>, of: fn(&Relay) -> &AtomicUsize) -> Count {
        of(relay).fetch_add(1, Ordering::SeqCst);
        Count {
            relay: relay.clone(),
            of,
        }
    }
}

impl Drop for Count {
    fn drop(&mut self) {
        (self.of)(&self.relay).fetch_sub(1, Ordering::SeqCst);
    }
}

/// A place among the connections of an address.
struct Place {
    relay: Arc<Relay>,
    ip: IpAddr,
}

impl Place {
    fn of(relay: &Arc<Relay>, ip: IpAddr) -> Option<Place> {
        // whoever has one IPv6 address has at least the 2^64 around it, and mostly 2^72
        let ip = match ip.to_canonical() {
            IpAddr::V6(ip) => IpAddr::V6((ip.to_bits() >> 72 << 72).into()),
            v4 => v4,
        };
        let mut st = relay.lock();
        let n = st.addresses.entry(ip).or_default();
        if *n >= relay.options.address {
            return None;
        }
        *n += 1;
        Some(Place {
            relay: relay.clone(),
            ip,
        })
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        leave(&mut self.relay.lock().addresses, &self.ip);
    }
}

fn leave<K: std::hash::Hash + Eq>(counts: &mut HashMap<K, usize>, key: &K) {
    if let Some(n) = counts.get_mut(key) {
        *n -= 1;
        if *n == 0 {
            counts.remove(key);
        }
    }
}

impl Relay {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns when the relay stops.
    async fn stopping(&self) {
        // the other half gone is a stop too
        let _ = self.stop.clone().wait_for(|stop| *stop).await;
    }
}

/// With this certificate and key, in PEM.
pub fn tls(cert: &Path, key: &Path) -> Result<TlsAcceptor> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let bad = |p: &Path, e: rustls::pki_types::pem::Error| {
        Error::other(format!("{} can't be read: {e}", p.display()))
    };
    let certs = CertificateDer::pem_file_iter(cert)
        .and_then(|all| all.collect::<std::result::Result<Vec<_>, _>>())
        .map_err(|e| bad(cert, e))?;
    let key = PrivateKeyDer::from_pem_file(key).map_err(|e| bad(key, e))?;
    // deprecated for want of post-quantum keys; what goes through is sealed already, and the other one needs more to
    // build
    #[allow(deprecated)]
    let ring = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(ring)
        .with_safe_default_protocol_versions()
        .and_then(|c| c.with_no_client_auth().with_single_cert(certs, key))
        .map_err(Error::other)?;
    Ok(Arc::new(config).into())
}

/// Serves until `stop`, then tells everyone and returns.
pub async fn serve(
    listener: TcpListener,
    options: Options,
    tls: Option<TlsAcceptor>,
    stop: impl Future<Output = ()>,
) {
    let (stopped, watch) = watch::channel(false);
    let relay = Arc::new(Relay {
        options,
        tls,
        state: Mutex::default(),
        stop: watch,
        next: AtomicU64::new(0),
        connections: AtomicUsize::new(0),
        waiting: AtomicUsize::new(0),
        joined: AtomicUsize::new(0),
        refused: AtomicUsize::new(0),
    });
    let r = relay.clone();
    let accept = async move {
        loop {
            match listener.accept().await {
                Ok((tcp, from)) => {
                    let count = Count::of(&r, |r| &r.connections);
                    let r = r.clone();
                    tokio::spawn(async move {
                        connection(r, tcp, from).await;
                        drop(count);
                    });
                }
                // out of handles: they come back
                Err(_) => sleep(Duration::from_millis(50)).await,
            }
        }
    };
    tokio::select! {
        () = accept => {}
        () = say(&relay) => {}
        () = stop => {}
    }
    let _ = stopped.send(true);
    let until = Instant::now() + Duration::from_secs(5);
    while relay.connections.load(Ordering::SeqCst) > 0 && Instant::now() < until {
        sleep(Duration::from_millis(10)).await;
    }
}

/// A line of its log. `println!` would end the relay when whoever reads it has gone.
pub fn tell(line: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stdout(), "{line}");
}

/// Numbers, once a minute when they changed. No address, no id.
async fn say(relay: &Relay) {
    let mut said = String::new();
    loop {
        sleep(Duration::from_secs(60)).await;
        let now = format!(
            "daemons {}, devices {}, connections {}, refused so far {}",
            relay.lock().hosts.len(),
            relay.joined.load(Ordering::SeqCst),
            relay.connections.load(Ordering::SeqCst),
            relay.refused.load(Ordering::SeqCst),
        );
        if now != said {
            tell(&now);
            said = now;
        }
    }
}

async fn connection(relay: Arc<Relay>, tcp: TcpStream, from: SocketAddr) {
    let refused = || relay.refused.fetch_add(1, Ordering::SeqCst);
    let waiting = Count::of(&relay, |r| &r.waiting);
    if relay.waiting.load(Ordering::SeqCst) > relay.options.waiting {
        // not a word: that would cost what there is too little of
        refused();
        return;
    }
    // before a word is said, or one address could take all of `waiting`. Behind a proxy it's known only after that
    let place = (!relay.options.proxy).then(|| Place::of(&relay, from.ip()));
    if matches!(place, Some(None)) {
        refused();
        return;
    }
    let _ = tcp.set_nodelay(true);
    // apart, so that what the handshake needs is gone after it
    let opened = Box::pin(timeout(SOON, open(&relay, tcp)));
    let Ok(Ok(Some((ws, path, forwarded)))) = opened.await else {
        return;
    };
    let caller = || Place::of(&relay, forwarded.unwrap_or(from.ip()));
    let Some(place) = place.flatten().or_else(caller) else {
        refused();
        return ws.close(4429).await;
    };
    match path {
        http::Path::Host => host::serve(relay, ws, waiting).await,
        http::Path::Accept(id) => {
            let device = relay.lock().opens.remove(&id);
            match device {
                // from here on it's the device's task that has it
                Some(device) => drop(device.send((ws, place))),
                None => ws.close(4404).await,
            }
            return;
        }
        http::Path::To(host) => {
            // a proxy that doesn't say who calls: they are all the same to us
            let known = !relay.options.proxy || forwarded.is_some();
            pair::serve(relay, ws, host, known.then_some(place.ip), waiting).await
        }
    }
    drop(place);
}

/// TLS and the WebSocket's handshake. None: it was a question that is answered.
async fn open(relay: &Relay, tcp: TcpStream) -> Result<Option<(Ws, http::Path, Option<IpAddr>)>> {
    let mut stream: Box<dyn Stream> = match &relay.tls {
        Some(tls) => Box::new(tls.accept(tcp).await?),
        None => Box::new(tcp),
    };
    let Some(asked) = http::handshake(&mut stream).await? else {
        return Ok(None);
    };
    let ws = Ws::new(stream, asked.rest);
    Ok(Some((ws, asked.path, asked.forwarded)))
}

fn knows(options: &Options, token: Option<&str>) -> bool {
    match &options.token {
        Some(t) => same(token.unwrap_or(""), t),
        None => true,
    }
}
