//! Other devices of the user: letting them in, pairing them, and knowing them again. Three ways in: this computer's
//! Tailscale addresses, always; with `lan`, its private addresses; with `relay`, a relay server the daemon calls.
//! Only over Tailscale's addresses, which it encrypts, may a connection be plain. Every other one is sealed to the
//! daemon's own key (sealed.rs, key.rs), which a device has from the invite.
//!
//! Protects against:
//! - whoever comes from elsewhere: it listens on addresses of those networks only, and hangs up on a caller from
//!   another one, since some systems take packets for an address on any network card
//! - whoever is in between, on a sealed way: they can't read, change, repeat or leave out anything without ending the
//!   connection, nor answer for the daemon. What was recorded can't be read with a key stolen later: each connection
//!   has keys of its own
//! - a device that wasn't invited: a code of 128 random bits that works once, within 5 minutes
//! - a stolen `devices.json`: it holds hashes (but also the relay's token, which lets a daemon use that relay)
//! - a device with more than its app may do now, or after it, its app or remote access is gone
//! - a relay that lies, floods or says nothing: its connections are counted apart, and the worst it does is that
//!   there is no way in through it
//!
//! Doesn't protect against:
//! - whoever has a paired device or its token (remove it here), or sees the link or the QR code before the device used
//!   it
//! - any program of this user: it can read `remote.key` and change `devices.json`. Who has `remote.key` can answer for
//!   the daemon and is told the tokens of the devices that call
//! - Tailscale, or who administers the tailnet: over its addresses the traffic is encrypted by it, not by us
//! - who runs a relay, or watches it, learning the daemon's public key, both sides' addresses, when a device is
//!   connected, how much is sent and when; how long pieces are and how they come tells something of what is done.
//!   Like anybody who knows the daemon's key, they can call it and take the 32 places for who hasn't said hello through
//!   a relay. They can also hold back everything
//! - what a device did before it was removed: with `process` it could start any program and leave it there
//! - somebody in the same private network, who can take the 32 places for who hasn't said hello from there, and sees
//!   that this computer runs daepilot
//!
//! With `lan` it's any private network the computer joins, a café's too. How sure it is that an address is
//! Tailscale's: see tailscale.rs. Grants an app loses are gone for a connected device at its next `hello`.

mod key;
mod lan;
mod question;
mod relay;
pub mod sealed;
mod tailscale;
mod watch;

use crate::autostart;
use crate::module::*;
use crate::safe;
use crate::server::files;
use crate::server::line::{Line, Transport};
use crate::server::ws::{self, Serves};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use daepilot_protocol::{CLOSE_REMOTE_OFF, CLOSE_REMOVED, ErrorKind, Failure, Grant};
use key::Key;
pub use key::decode;
use question::Ways;
use relay::Relay;
pub use relay::Url;
use sealed::Sealed;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::ErrorKind as Io;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime};
use watch::Watch;

const CODE_LIVES: Duration = Duration::from_secs(5 * 60);
/// After a no the person isn't asked again for the same app for this long: it may try over and over.
const LATER: Duration = Duration::from_secs(5 * 60);
/// Connections taken in one go, per address.
const AT_ONCE: usize = 8;

/// How long `remote.enable` waits for the relay, so that its answer says whether it can be reached.
const RELAY_WAIT: Duration = Duration::from_secs(5);

/// How often to look which address it calls from.
const GLANCE: Duration = Duration::from_secs(1);
/// Addresses of one kind.
pub struct Range {
    /// this computer's, to listen on
    pub find: Box<dyn Fn() -> Vec<IpAddr> + Send + Sync>,
    /// whether an address, ours or a caller's, is one
    pub of_it: fn(IpAddr) -> bool,
}

/// What is around the daemon: something else in tests.
pub struct Around {
    pub tailscale: Range,
    pub lan: Range,
    /// the addresses this computer calls from now
    pub outgoing: Box<dyn Fn() -> Vec<IpAddr> + Send + Sync>,
    /// the time of day: it goes on while the computer sleeps
    pub clock: Box<dyn Fn() -> SystemTime + Send + Sync>,
    /// how often to look whether the addresses changed
    pub look: Duration,
    /// how often to look for new connections
    pub tick: Duration,
    /// starting with the computer: whether it does, and turning it on or off. None: it isn't this daemon's to say.
    pub autostart: Option<Autostart>,
}

pub type Autostart = (
    fn() -> std::io::Result<bool>,
    fn(bool) -> std::io::Result<()>,
);

/// `devices.json`.
#[derive(Default, Serialize, Deserialize)]
struct Saved {
    enabled: bool,
    /// the app that turned it on
    by: String,
    port: u16,
    /// its private addresses too
    #[serde(default)]
    lan: bool,
    #[serde(default)]
    relay: Option<String>,
    #[serde(default, rename = "relayToken")]
    relay_token: Option<String>,
    /// it starts with the computer because remote was turned on
    #[serde(default)]
    autostart: bool,
    devices: Vec<Device>,
}

impl Saved {
    /// None: there is none, or what is written there isn't one.
    fn relay(&self) -> Option<Relay> {
        let url = Url::parse(self.relay.as_deref()?)?;
        let token = self.relay_token.clone();
        Some(Relay { url, token })
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Device {
    id: String,
    name: String,
    app: String,
    /// what it was invited with; what it gets is this and what its app still has
    grants: Vec<Grant>,
    token_hash: String,
    paired_at: u64,
    seen_at: u64,
}

struct Invite {
    code: String,
    app: String,
    grants: Vec<Grant>,
    until: Instant,
}

struct Door {
    at: SocketAddr,
    /// else it's one of the private addresses
    tailscale: bool,
    listener: TcpListener,
}

/// Who came, whether to one of Tailscale's addresses, and `State::over`.
type Knock = (TcpStream, bool, Arc<AtomicBool>);

#[derive(Default)]
struct State {
    saved: Saved,
    doors: Vec<Door>,
    /// to the relay, and whether that has said it's ready
    line: Option<(Arc<Line>, bool)>,
    /// the last turn in which it couldn't be reached
    missed: u64,
    /// counts how often a line from before was given up: the computer slept, or is in another network
    moves: u64,
    /// it calls from another address, and the relay hasn't heard that yet
    moved: bool,
    /// one per app
    invites: Vec<Invite>,
    /// true once a way in is taken away, for every connection let in before, however far it is
    over: Arc<AtomicBool>,
    /// a device's open connections
    conns: HashMap<u64, String>,
    /// the `urls` each connection was last told, from its `hello` on
    told: HashMap<u64, Vec<String>>,
    /// apps waiting for the person's answer
    asking: HashSet<String>,
    /// apps the person said no to, and when
    refused: HashMap<String, Instant>,
    /// counts how often it was turned on or off: a thread of an earlier turn ends
    turn: u64,
    stopped: bool,
}

impl State {
    /// Where a device finds the daemon, best first.
    fn urls(&self, key: Option<&Key>) -> Vec<String> {
        let doors = |tailscale| {
            let some = self.doors.iter().filter(move |d| d.tailscale == tailscale);
            some.map(|d| format!("ws://{}/v1/sealed", d.at))
        };
        let relay = self.saved.relay().filter(|_| self.saved.enabled).zip(key);
        doors(true)
            .chain(doors(false))
            .chain(relay.map(|(r, key)| format!("{}/v1/to/{}", r.url, key.host)))
            .collect()
    }

    /// Another turn. Who is connected stays, through a relay too.
    fn turn_over(&mut self) {
        self.turn += 1;
        if let Some((line, _)) = self.line.take() {
            line.shut();
        }
    }

    /// The line to the relay is most likely dead, though nobody said so: a new one, at once. `moved`: from another
    /// address, so the devices' connections are dead too.
    fn call_again(&mut self, moved: bool) {
        self.moves += 1;
        self.moved |= moved;
        if let Some((line, _)) = &self.line {
            line.shut();
        }
    }

    /// Hangs up on everyone and forgets the codes. `end` closes a connection.
    fn cut(&mut self, end: &dyn Fn(u64)) {
        self.turn_over();
        self.invites.clear();
        // one that is between its `hello` and `came` is closed there
        self.told.clear();
        self.conns.drain().for_each(|(conn, _)| end(conn));
        // only now: a line that ends by itself says nothing
        std::mem::take(&mut self.over).store(true, Ordering::SeqCst);
    }

    /// Off. Whether the daemon starts with the computer only for this.
    fn off(&mut self, end: &dyn Fn(u64)) -> bool {
        self.saved.enabled = false;
        self.saved.lan = false;
        (self.saved.relay, self.saved.relay_token) = (None, None);
        self.doors.clear();
        self.cut(end);
        std::mem::take(&mut self.saved.autostart)
    }

    /// The connections of the devices that aren't there any more.
    fn orphans(&mut self) -> Vec<u64> {
        let State { conns, saved, .. } = self;
        let gone = conns.extract_if(|_, device| !saved.devices.iter().any(|d| d.id == *device));
        gone.map(|(conn, _)| conn).collect()
    }
}

pub struct Remote {
    ctx: Ctx,
    me: Weak<Remote>,
    accept: Accept,
    net: Around,
    key: OnceLock<Arc<Key>>,
    state: Mutex<State>,
}

fn refused() -> Failure {
    Failure::new(ErrorKind::Unauthorized, "refused")
}

fn unsupported(message: &str) -> Failure {
    Failure::new(ErrorKind::Unsupported, message)
}

const NO_ADDRESS: &str = "this computer has no address for it now";

impl Remote {
    /// `accept` must return at once: it is called on the thread that listens.
    pub fn new(ctx: Ctx, accept: Accept) -> Arc<Remote> {
        let around = Around {
            tailscale: Range {
                find: Box::new(tailscale::addresses),
                of_it: tailscale::in_range,
            },
            lan: Range {
                find: Box::new(lan::addresses),
                of_it: lan::in_range,
            },
            outgoing: Box::new(lan::outgoing),
            clock: Box::new(SystemTime::now),
            look: Duration::from_secs(5),
            tick: Duration::from_millis(100),
            autostart: autostart::known().then_some((autostart::is_on, autostart::set)),
        };
        Remote::with(ctx, accept, around)
    }

    #[doc(hidden)]
    pub fn with(ctx: Ctx, accept: Accept, net: Around) -> Arc<Remote> {
        // unreadable: off, and nobody paired
        let saved = safe::read(&ctx.home.join("devices.json")).unwrap_or_default();
        let state = Mutex::new(State {
            saved,
            ..State::default()
        });
        Arc::new_cyclic(|me| Remote {
            ctx,
            me: me.clone(),
            accept,
            net,
            key: OnceLock::new(),
            state,
        })
    }

    /// The daemon answers: listens again if it did before.
    pub fn started(&self) {
        let st = self.lock();
        if st.saved.enabled {
            self.begin(&st);
        }
    }

    /// Made when it's first needed.
    fn key(&self) -> std::io::Result<Arc<Key>> {
        if let Some(k) = self.key.get() {
            return Ok(k.clone());
        }
        // one at a time: two would write two
        static ONE: Mutex<()> = Mutex::new(());
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        if self.key.get().is_none() {
            let k = Key::load(&self.ctx.home).inspect_err(|e| {
                files::log(&self.ctx.home, &format!("remote.key can't be read: {e}"))
            })?;
            let _ = self.key.set(Arc::new(k));
        }
        self.key.get().cloned().ok_or(Io::NotFound.into())
    }

    fn view(&self, st: &State) -> Value {
        let key = self.key().ok();
        let on = st.saved.enabled;
        let relay = st.saved.relay().filter(|_| on);
        let connected = st.line.as_ref().is_some_and(|(_, ready)| *ready);
        json!({
            "enabled": on,
            "urls": st.urls(key.as_deref()),
            "key": key.as_ref().map(|k| &k.public),
            "lan": on && st.saved.lan,
            "relay": relay.map(|r| json!({ "url": r.url.to_string(), "connected": connected })),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn save(&self, st: &State) -> Result<(), Failure> {
        safe::write(&self.ctx.home.join("devices.json"), &st.saved)
    }

    /// Closes a connection because remote access was turned off.
    fn end_off(&self) -> impl Fn(u64) {
        |c| self.ctx.out.close_with(c, CLOSE_REMOTE_OFF)
    }

    fn close_removed(&self, conns: Vec<u64>) {
        for c in conns {
            self.ctx.out.close_with(c, CLOSE_REMOVED);
        }
    }

    /// Lets devices in as `saved` says, for as long as it is this turn.
    fn begin(&self, st: &State) {
        self.follow(st.turn);
        if let Some(r) = st.saved.relay() {
            relay::keep(self.me.clone(), st.turn, r);
        }
    }

    /// This computer's addresses that may be listened on, and whether each is Tailscale's.
    fn find(&self, lan: bool) -> Vec<(IpAddr, bool)> {
        let of = |r: &Range, tailscale| {
            let ips = (r.find)().into_iter();
            ips.map(move |ip| (ip, tailscale)).collect::<Vec<_>>()
        };
        let mut all = of(&self.net.tailscale, true);
        if lan {
            all.extend(of(&self.net.lan, false));
        }
        all
    }

    /// Keeps listening, wherever the addresses go, for as long as it is `turn`.
    fn follow(&self, turn: u64) {
        let me = self.me.clone();
        let mut watch = Watch::new((self.net.clock)(), (self.net.outgoing)());
        std::thread::spawn(move || {
            let (mut looked, mut glanced): (Option<Instant>, _) = (None, Instant::now());
            while let Some(r) = me.upgrade() {
                let mut news = watch.slept((r.net.clock)()).then_some(false);
                // cheap, and tells of most changes before the longer look does
                if glanced.elapsed() >= r.net.look.min(GLANCE) {
                    glanced = Instant::now();
                    news = watch.calls_from((r.net.outgoing)()).or(news);
                }
                if let Some(moved) = news {
                    r.with_turn(turn, |st| st.call_again(moved));
                    looked = None;
                }
                if looked.is_none_or(|at| at.elapsed() >= r.net.look) {
                    let lan = r.lock().saved.lan;
                    r.move_to(turn, r.find(lan));
                    looked = Some(Instant::now());
                }
                let Some(new) = r.knocks(turn) else { return };
                for (socket, tailscale, over) in new {
                    r.let_in(socket, tailscale, over);
                }
                let tick = r.net.tick;
                drop(r);
                std::thread::sleep(tick);
            }
        });
    }

    fn let_in(&self, socket: TcpStream, tailscale: bool, over: Arc<AtomicBool>) {
        let Ok(key) = self.key() else { return };
        let (way, serves) = if tailscale {
            (Way::Tailscale, Serves::Both)
        } else {
            (Way::Private, Serves::Sealed)
        };
        (self.accept)(
            way,
            Box::new(move |max| {
                let line = Line::new(socket, max)?.with(over);
                let (sealed, rest) = ws::accept(&line, serves)?;
                line.unread(rest);
                if sealed {
                    return Ok(Box::new(Sealed::answer(line, &key, false)?));
                }
                line.until(None);
                Ok(Box::new(line) as Box<dyn Transport>)
            }),
        );
    }

    fn move_to(&self, turn: u64, ips: Vec<(IpAddr, bool)>) {
        let mut st = self.lock();
        if st.turn != turn {
            return;
        }
        st.doors.retain(|d| ips.contains(&(d.at.ip(), d.tailscale)));
        for (ip, tailscale) in &ips {
            if !st.doors.iter().any(|d| d.at.ip() == *ip)
                && let Ok(door) = self.open(*ip, *tailscale, st.saved.port)
            {
                st.doors.push(door);
            }
        }
        // best first, as they were found
        let nth = |d: &Door| ips.iter().position(|(ip, _)| *ip == d.at.ip());
        st.doors.sort_by_key(nth);
        self.tell(&mut st);
    }

    /// Tells the devices that are connected where the daemon is now, if that isn't what they know. Nowhere: that would
    /// only make them forget where it was, and it may be there again soon.
    fn tell(&self, st: &mut State) {
        let urls = st.urls(self.key().ok().as_deref());
        if urls.is_empty() {
            return;
        }
        let State { conns, told, .. } = st;
        for (conn, told) in told.iter_mut().filter(|(c, _)| conns.contains_key(c)) {
            if *told != urls {
                let now = json!({ "urls": urls });
                self.ctx.out.to_conn(*conn, "remote.changed", now);
                told.clone_from(&urls);
            }
        }
    }

    fn of_it(&self, tailscale: bool) -> fn(IpAddr) -> bool {
        if tailscale {
            self.net.tailscale.of_it
        } else {
            self.net.lan.of_it
        }
    }

    /// The only place that listens.
    fn open(&self, ip: IpAddr, tailscale: bool, port: u16) -> std::io::Result<Door> {
        if ip.is_unspecified() || !self.of_it(tailscale)(ip) {
            return Err(Io::AddrNotAvailable.into());
        }
        let listener = TcpListener::bind((ip, port))?;
        listener.set_nonblocking(true)?;
        Ok(Door {
            at: listener.local_addr()?,
            tailscale,
            listener,
        })
    }

    /// Who came since the last time, and whether to one of Tailscale's addresses. None: another turn, stop.
    fn knocks(&self, turn: u64) -> Option<Vec<Knock>> {
        let mut st = self.lock();
        if st.turn != turn {
            return None;
        }
        let (mut new, over) = (vec![], st.over.clone());
        st.doors.retain(|d| {
            for _ in 0..AT_ONCE {
                match d.listener.accept() {
                    Ok((s, from)) if self.of_it(d.tailscale)(from.ip()) => {
                        new.push((s, d.tailscale, over.clone()))
                    }
                    // from elsewhere: hung up on by letting go of it
                    Ok(_) => {}
                    Err(e) if e.kind() == Io::WouldBlock => break,
                    // that one connection's trouble
                    Err(e)
                        if matches!(
                            e.kind(),
                            Io::Interrupted | Io::ConnectionAborted | Io::ConnectionReset
                        ) => {}
                    // the listener's: opened anew at the next look
                    Err(_) => return false,
                }
            }
            true
        });
        Some(new)
    }

    fn enable(&self, who: &Caller, p: Enable) -> Result<Value, Failure> {
        if p.port == Some(0) {
            return Err(Failure::invalid("port is 1 to 65535"));
        }
        let what = "relay is wss:// and a name, with a port if it isn't 443";
        let url = match &p.relay {
            Some(Some(url)) => Some(Url::parse(url).ok_or_else(|| Failure::invalid(what))?),
            _ => None,
        };
        let token = p.relay_token.as_deref();
        if token.is_some_and(|t| !(1..=200).contains(&t.len()) || safe::visible(t) != t) {
            return Err(Failure::invalid("relayToken is 1 to 200 characters"));
        }
        // what isn't said stays as it is
        let (lan, relay, had) = {
            let st = self.lock();
            let relay = match p.relay {
                None => st.saved.relay().map(|r| Relay {
                    token: p.relay_token.or(r.token),
                    ..r
                }),
                Some(_) => url.map(|url| Relay {
                    url,
                    token: p.relay_token,
                }),
            };
            let had = Ways {
                lan: st.saved.lan,
                relay: st.saved.relay().map(|r| r.url),
            };
            (p.lan.unwrap_or(st.saved.lan), relay, had)
        };
        let already = |st: &State| {
            (st.saved.enabled
                && st.saved.lan == lan
                && st.saved.relay() == relay
                && p.port.is_none_or(|p| p == st.saved.port))
            .then(|| json!({ "remote": self.view(st) }))
        };
        if let Some(already) = already(&self.lock()) {
            return Ok(already);
        }
        self.key()
            .map_err(|e| Failure::internal(format!("no key: {e}")))?;
        let ips = self.find(lan);
        if ips.is_empty() && relay.is_none() {
            return Err(unsupported(NO_ADDRESS));
        }
        let will = Ways {
            lan,
            relay: relay.as_ref().map(|r| r.url.clone()),
        };
        let q = self.question(who, &ips, &had, &will);
        {
            let mut st = self.lock();
            if st
                .refused
                .get(&who.app)
                .is_some_and(|at| at.elapsed() < LATER)
            {
                return Err(self.ctx.consent.denied());
            }
            if !st.asking.insert(who.app.clone()) {
                return Err(Failure::new(ErrorKind::Exists, "already asking"));
            }
        }
        let still = || !self.lock().stopped && self.ctx.out.is_open(who.conn);
        let yes = self.ctx.consent.ask(&q, &still);
        // else nobody said no
        let there = still();
        {
            let mut st = self.lock();
            st.asking.remove(&who.app);
            if !yes && there && self.ctx.consent.cannot().is_none() {
                st.refused.insert(who.app.clone(), Instant::now());
            }
        }
        if !(yes && there) {
            return Err(self.ctx.consent.denied());
        }

        let ips = self.find(lan);
        let mut st = self.lock();
        // two asked at the same time
        if let Some(already) = already(&st) {
            return Ok(already);
        }
        let (port, had_lan) = (st.saved.port, st.saved.lan);
        self.reopen(&mut st, &ips, p.port)?;
        (st.saved.enabled, st.saved.by) = (true, who.app.clone());
        st.saved.lan = lan;
        let url = relay.as_ref().map(|r| r.url.to_string());
        let had_relay = std::mem::replace(&mut st.saved.relay, url);
        st.saved.relay_token = relay.as_ref().and_then(|r| r.token.clone());
        let saved = self.save(&st);
        let ours = match &saved {
            Ok(()) => {
                self.tell(&mut st);
                let gone = port != st.saved.port
                    || had_lan && !lan
                    || had_relay.is_some() && had_relay != st.saved.relay;
                // who came in by a way that is no more has to go, and the others come back
                if gone {
                    st.cut(&|c| self.ctx.out.close(c));
                }
                st.turn_over();
                self.begin(&st);
                false
            }
            Err(_) => st.off(&self.end_off()),
        };
        let turn = st.turn;
        drop(st);
        self.stay_off(ours);
        saved?;
        self.start_with_computer(turn);
        if relay.is_some() {
            let until = Instant::now() + RELAY_WAIT;
            let waits = |st: &State| {
                let ready = st.line.as_ref().is_some_and(|l| l.1);
                st.turn == turn && st.missed != turn && !ready
            };
            while Instant::now() < until && waits(&self.lock()) {
                std::thread::sleep(self.net.tick);
            }
        }
        Ok(json!({ "remote": self.view(&self.lock()) }))
    }

    /// Listens on `ips`. What it listens on already stays as it is when that fails, and is used again when it's the
    /// same.
    fn reopen(
        &self,
        st: &mut State,
        ips: &[(IpAddr, bool)],
        port: Option<u16>,
    ) -> Result<(), Failure> {
        // a port of our own that stays the same: below those the system gives to outgoing connections
        let ports = match port {
            Some(p) => vec![p],
            None if st.saved.enabled => vec![st.saved.port],
            None => (0..20)
                .map(|_| 20_000 + u16::from_le_bytes(safe::random()) % 12_000)
                .collect(),
        };
        let mut old = std::mem::take(&mut st.doors);
        let mut trouble = None;
        for port in ports {
            for (ip, tailscale) in ips {
                let same = |d: &Door| d.at == (*ip, port).into() && d.tailscale == *tailscale;
                let door = match old.iter().position(same) {
                    Some(n) => Ok(old.swap_remove(n)),
                    None => self.open(*ip, *tailscale, port),
                };
                match door {
                    Ok(door) => st.doors.push(door),
                    Err(e) => trouble = Some(e),
                }
            }
            // only through the relay: the port is for addresses that come later
            if !st.doors.is_empty() || ips.is_empty() {
                st.saved.port = port;
                return Ok(());
            }
        }
        st.doors = old;
        Err(match trouble {
            Some(e) if e.kind() == Io::AddrInUse => {
                Failure::new(ErrorKind::Exists, "the port is taken")
            }
            Some(e) => Failure::internal(format!("it can't listen: {e}")),
            None => unsupported(NO_ADDRESS),
        })
    }

    /// A phone finds the daemon after the computer was off, too. Remembers whether it was turned on for this.
    fn start_with_computer(&self, turn: u64) {
        let Some((is_on, set)) = self.net.autostart else {
            return;
        };
        if is_on().unwrap_or(false) {
            return;
        }
        if let Err(e) = set(true) {
            return files::log(
                &self.ctx.home,
                &format!("remote is on, but it doesn't start with the computer: {e}"),
            );
        }
        let mut st = self.lock();
        if st.turn == turn {
            st.saved.autostart = true;
            let _ = self.save(&st);
        } else if !st.saved.enabled {
            // turned off meanwhile
            drop(st);
            self.stay_off(true);
        }
    }

    /// Undoes `start_with_computer`, if it was that.
    fn stay_off(&self, ours: bool) {
        if let Some((_, set)) = self.net.autostart.filter(|_| ours)
            && let Err(e) = set(false)
        {
            let why = format!("it still starts with the computer: {e}");
            files::log(&self.ctx.home, &why);
        }
    }

    fn disable(&self) -> Result<Value, Failure> {
        let (ours, saved, view) = {
            let mut st = self.lock();
            let ours = st.off(&self.end_off());
            (ours, self.save(&st), self.view(&st))
        };
        self.stay_off(ours);
        saved.map(|()| json!({ "remote": view }))
    }

    /// What a device invited by `app` with `grants` may do now. None: nothing at all.
    fn part(&self, app: &str, grants: &[Grant]) -> Option<Vec<Grant>> {
        let (_, has) = self.ctx.out.app(app)?;
        let mine = |g: &&Grant| has.contains(g) && !matches!(g, Grant::Extension | Grant::Remote);
        has.contains(&Grant::Remote)
            .then(|| grants.iter().filter(mine).copied().collect())
    }

    fn invite(&self, who: &Caller, mut grants: Vec<Grant>) -> Result<Value, Failure> {
        grants.sort();
        grants.dedup();
        if grants.is_empty() {
            return Err(Failure::invalid("grants is what the device may do"));
        }
        let part = self
            .part(&who.app, &grants)
            .ok_or_else(|| unsupported("only a registered app invites devices"))?;
        if part != grants || !grants.iter().all(|g| who.can(*g)) {
            return Err(Failure::new(
                ErrorKind::Forbidden,
                "a device gets a part of the app's grants, never extension or remote",
            ));
        }
        let key = self
            .key()
            .map_err(|e| Failure::internal(format!("no key: {e}")))?;
        let mut st = self.lock();
        if !st.saved.enabled {
            return Err(unsupported("remote is off"));
        }
        let urls = st.urls(Some(&key));
        if urls.is_empty() {
            return Err(unsupported(NO_ADDRESS));
        }
        let code = URL_SAFE_NO_PAD.encode(safe::random::<16>());
        st.invites.retain(|i| i.app != who.app);
        st.invites.push(Invite {
            code: code.clone(),
            app: who.app.clone(),
            grants,
            until: Instant::now() + CODE_LIVES,
        });
        let expires = safe::now_ms() + CODE_LIVES.as_millis() as u64;
        // in one piece, for a QR code
        let all = json!({ "v": 1, "code": code, "key": key.public, "urls": urls });
        let link = URL_SAFE_NO_PAD.encode(all.to_string());
        let link = format!("daepilot://pair#{link}");
        Ok(
            json!({ "code": code, "expiresAt": expires, "urls": urls, "key": key.public, "link": link }),
        )
    }

    /// The invite `code` is for, used up. Wrong ones change nothing: nobody finds 128 random bits by trying, and who
    /// tries must not be able to keep others from pairing.
    fn redeem(&self, code: &str) -> Option<Invite> {
        let mut st = self.lock();
        st.invites.retain(|i| i.until > Instant::now());
        // each is looked at, so the time doesn't tell which one it was
        let hits: Vec<usize> = (0..st.invites.len())
            .filter(|n| safe::same(&st.invites[*n].code, code))
            .collect();
        hits.first().map(|n| st.invites.remove(*n))
    }

    fn remove(&self, who: &Caller, id: &str) -> Result<Value, Failure> {
        let (conns, saved) = {
            let mut st = self.lock();
            let n = st
                .saved
                .devices
                .iter()
                .position(|d| d.id == id && (who.kind == Kind::Cli || d.app == who.app));
            st.saved
                .devices
                .remove(n.ok_or_else(|| Failure::new(ErrorKind::NotFound, "no such device"))?);
            (st.orphans(), self.save(&st))
        };
        self.close_removed(conns);
        saved.map(|()| json!({}))
    }
}

impl DeviceGate for Remote {
    fn hello(&self, device: &str, token: &str) -> Option<Who> {
        let hash = safe::hash(token);
        let d = {
            let st = self.lock();
            let d = st
                .saved
                .devices
                .iter()
                .find(|d| d.id == device)
                .filter(|d| safe::same(&d.token_hash, &hash));
            d.filter(|_| st.saved.enabled && !st.stopped)?.clone()
        };
        let grants = self.part(&d.app, &d.grants)?;
        Some(Who {
            app: d.app,
            kind: Kind::Device(d.id),
            grants,
        })
    }

    fn off(&self) -> bool {
        let st = self.lock();
        !st.saved.enabled || st.stopped
    }

    fn urls(&self, conn: u64) -> Vec<String> {
        let mut st = self.lock();
        let urls = st.urls(self.key().ok().as_deref());
        st.told.insert(conn, urls.clone());
        urls
    }

    fn pair(&self, code: &str, name: &str) -> Result<Value, Failure> {
        let name = name.trim();
        if !(1..=60).contains(&name.chars().count()) || safe::visible(name) != name {
            // says nothing about the code: it wasn't looked at
            return Err(Failure::invalid("name is 1 to 60 characters"));
        }
        let invite = self.redeem(code).ok_or_else(refused)?;
        let grants = self.part(&invite.app, &invite.grants).ok_or_else(refused)?;
        let (id, token, now) = (safe::id(), safe::token(), safe::now_ms());
        let device = Device {
            id: id.clone(),
            name: name.into(),
            app: invite.app.clone(),
            grants: invite.grants,
            token_hash: safe::hash(&token),
            paired_at: now,
            seen_at: now,
        };
        {
            let mut st = self.lock();
            if !st.saved.enabled || st.stopped {
                return Err(refused());
            }
            st.saved.devices.push(device);
            if let Err(e) = self.save(&st) {
                st.saved.devices.pop();
                return Err(e);
            }
        }
        // the app was removed in between: `removed` didn't know this one yet
        if self.part(&invite.app, &[]).is_none() {
            let mut st = self.lock();
            st.saved.devices.retain(|d| d.id != id);
            let _ = self.save(&st);
            return Err(refused());
        }
        Ok(json!({ "device": id, "token": token, "app": invite.app, "grants": grants }))
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Enable {
    port: Option<u16>,
    lan: Option<bool>,
    /// Some(None): said to be null, there shall be none
    #[serde(deserialize_with = "said")]
    relay: Option<Option<String>>,
    relay_token: Option<String>,
}

/// For `daepilot remote reset`, while no daemon runs in `home`: remote access is off, no device is paired, and there is
/// a new key, so what is known of the old one is worth nothing. How many devices there were. `start`: turns starting with
/// the computer on or off.
pub fn reset(home: &Path, start: fn(bool) -> std::io::Result<()>) -> Result<usize, Failure> {
    let file = home.join("devices.json");
    let old: Saved = safe::read(&file).unwrap_or_default();
    safe::write(&file, &Saved::default())?;
    let io = |e: std::io::Error| Failure::internal(format!("remote.key: {e}"));
    match std::fs::remove_file(home.join("remote.key")) {
        Err(e) if e.kind() != Io::NotFound => return Err(io(e)),
        _ => {}
    }
    Key::load(home).map_err(io)?;
    if old.autostart
        && let Err(e) = start(false)
    {
        files::log(home, &format!("it still starts with the computer: {e}"));
    }
    Ok(old.devices.len())
}

fn said<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
    Option::deserialize(d).map(Some)
}

#[derive(Deserialize)]
struct Grants {
    grants: Vec<Grant>,
}

#[derive(Deserialize)]
struct Id {
    id: String,
}

impl Module for Remote {
    fn methods(&self) -> &'static [Method] {
        const R: Option<Grant> = Some(Grant::Remote);
        &[
            ("remote.enable", R),
            ("remote.disable", R),
            ("remote.status", R),
            ("remote.invite", R),
            ("device.list", R),
            ("device.remove", R),
        ]
    }

    fn slow(&self, method: &str) -> bool {
        method == "remote.enable"
    }

    fn call(&self, who: &Caller, method: &str, params: Value) -> Result<Value, Failure> {
        if !matches!(who.kind, Kind::App | Kind::Cli) {
            return Err(Failure::new(
                ErrorKind::Forbidden,
                "only an app looks after devices",
            ));
        }
        match method {
            "remote.enable" => {
                let p: Enable = serde_json::from_value(params).map_err(Failure::invalid)?;
                self.enable(who, p)
            }
            "remote.disable" => self.disable(),
            "remote.status" => Ok(json!({ "remote": self.view(&self.lock()) })),
            "remote.invite" => {
                let p: Grants = serde_json::from_value(params).map_err(Failure::invalid)?;
                self.invite(who, p.grants)
            }
            "device.list" => {
                let st = self.lock();
                let mine = st
                    .saved
                    .devices
                    .iter()
                    .filter(|d| who.kind == Kind::Cli || d.app == who.app);
                let view = |d: &Device| {
                    let connected = st.conns.values().any(|id| *id == d.id);
                    json!({ "id": d.id, "app": d.app, "name": d.name, "grants": d.grants, "pairedAt": d.paired_at, "seenAt": d.seen_at, "connected": connected })
                };
                Ok(json!({ "devices": mine.map(view).collect::<Vec<_>>() }))
            }
            "device.remove" => {
                let p: Id = serde_json::from_value(params).map_err(Failure::invalid)?;
                self.remove(who, &p.id)
            }
            _ => Err(Failure::new(ErrorKind::UnknownMethod, method)),
        }
    }

    fn came(&self, who: &Caller) {
        let Kind::Device(id) = &who.kind else { return };
        let code = {
            let mut st = self.lock();
            let on = st.saved.enabled && !st.stopped && st.told.contains_key(&who.conn);
            if let Some(d) = st.saved.devices.iter_mut().find(|d| on && d.id == *id) {
                d.seen_at = safe::now_ms();
                st.conns.insert(who.conn, id.clone());
                let _ = self.save(&st);
                self.tell(&mut st);
                return;
            }
            // since its hello
            match st.saved.devices.iter().any(|d| d.id == *id) {
                false => CLOSE_REMOVED,
                true if !st.saved.enabled => CLOSE_REMOTE_OFF,
                // its way in was taken away
                true => 1000,
            }
        };
        self.ctx.out.close_with(who.conn, code);
    }

    fn gone(&self, who: &Caller) {
        let mut st = self.lock();
        st.told.remove(&who.conn);
        if let Some(id) = st.conns.remove(&who.conn)
            && let Some(d) = st.saved.devices.iter_mut().find(|d| d.id == id)
        {
            d.seen_at = safe::now_ms();
            let _ = self.save(&st);
        }
    }

    fn removed(&self, app: &str) {
        let (conns, ours) = {
            let mut st = self.lock();
            st.invites.retain(|i| i.app != app);
            st.refused.remove(app);
            st.saved.devices.retain(|d| d.app != app);
            let conns = st.orphans();
            let mut ours = false;
            // nobody is left who wanted it open: the app that turned it on may have gone before the last device did
            let by = &st.saved.by;
            let gone = by == app || !by.is_empty() && self.ctx.out.app(by).is_none();
            if st.saved.enabled && gone && st.saved.devices.is_empty() {
                ours = st.off(&self.end_off());
            }
            let _ = self.save(&st);
            (conns, ours)
        };
        self.close_removed(conns);
        self.stay_off(ours);
    }

    fn stop(&self) {
        let mut st = self.lock();
        st.stopped = true;
        // nobody new
        st.doors.clear();
        st.turn_over();
        // who is connected stays until the server says why it ends, but nothing is written for them any more
        st.conns.clear();
    }
}

#[cfg(test)]
mod tests;
