//! Other devices of the user: listening for them on this computer's Tailscale addresses, pairing them, and knowing
//! them again.
//!
//! Protects against: anyone not on the user's tailnet (it listens on Tailscale's addresses only, and hangs up on
//! whoever comes from another one, since some systems take packets for an address on any network card); a device that
//! wasn't invited (a code of 49 random bits, 5 tries for everyone together, 5 minutes); a stolen `devices.json` (it
//! holds hashes); a device with more than its app may do now, or after it, its app or remote access is gone.
//! Doesn't protect against: whoever has a paired device or its token (remove it here); Tailscale or who administers
//! the tailnet (the traffic is encrypted by it, not by us); somebody on the tailnet using up the 5 tries so that a
//! code must be made again; any program of this user, which can change `devices.json`. How sure it is that an address
//! is Tailscale's: see tailscale.rs. Grants an app loses are gone for a connected device at its next `hello`.

mod tailscale;

use crate::module::*;
use crate::safe;
use daepilot_protocol::{ErrorKind, Failure, Grant};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::ErrorKind as Io;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

/// Without I L O U 0 1: nobody has to ask which one it is.
const LETTERS: &[u8] = b"ABCDEFGHJKMNPQRSTVWXYZ23456789";
const CODE: usize = 10;
const CODE_LIVES: Duration = Duration::from_secs(5 * 60);
const TRIES: usize = 5;
/// Connections taken in one go, per address.
const AT_ONCE: usize = 8;

/// The network as seen from here: another one in tests.
struct Net {
    /// this computer's addresses to listen on
    find: Box<dyn Fn() -> Vec<IpAddr> + Send + Sync>,
    /// whether an address, ours or a caller's, is of that network
    of_it: fn(IpAddr) -> bool,
    /// how often to look whether the addresses changed
    look: Duration,
    /// how often to look for new connections
    tick: Duration,
}

/// `devices.json`.
#[derive(Default, Serialize, Deserialize)]
struct Saved {
    enabled: bool,
    /// the app that turned it on
    by: String,
    port: u16,
    devices: Vec<Device>,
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
    /// wrong codes since it was made, whoever sent them
    wrong: usize,
}

#[derive(Default)]
struct State {
    saved: Saved,
    doors: Vec<(SocketAddr, TcpListener)>,
    /// one per app
    invites: Vec<Invite>,
    /// a device's open connections
    conns: HashMap<u64, String>,
    /// apps waiting for the person's answer
    asking: HashSet<String>,
    /// counts how often it was turned on or off: a thread of an earlier turn ends
    turn: u64,
    stopped: bool,
}

impl State {
    fn view(&self) -> Value {
        let urls: Vec<String> = self
            .doors
            .iter()
            .map(|(at, _)| format!("ws://{at}/v1"))
            .collect();
        json!({ "enabled": self.saved.enabled, "urls": urls })
    }

    /// Closes the doors and forgets the codes. The connections left to close.
    fn shut(&mut self) -> Vec<u64> {
        self.turn += 1;
        self.doors.clear();
        self.invites.clear();
        self.conns.drain().map(|(conn, _)| conn).collect()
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
    net: Net,
    state: Mutex<State>,
}

fn refused() -> Failure {
    Failure::new(ErrorKind::Unauthorized, "refused")
}

fn unsupported(message: &str) -> Failure {
    Failure::new(ErrorKind::Unsupported, message)
}

const NO_ADDRESS: &str = "this computer has no Tailscale address";

impl Remote {
    /// `accept` must return at once: it is called on the thread that listens.
    pub fn new(ctx: Ctx, accept: Accept) -> Arc<Remote> {
        let net = Net {
            find: Box::new(tailscale::addresses),
            of_it: tailscale::in_range,
            look: Duration::from_secs(5),
            tick: Duration::from_millis(100),
        };
        Remote::with(ctx, accept, net)
    }

    fn with(ctx: Ctx, accept: Accept, net: Net) -> Arc<Remote> {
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
            state,
        })
    }

    /// The daemon answers: listens again if it did before.
    pub fn started(&self) {
        let st = self.lock();
        if st.saved.enabled {
            self.follow(st.turn);
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn save(&self, st: &State) -> Result<(), Failure> {
        safe::write(&self.ctx.home.join("devices.json"), &st.saved)
    }

    fn close(&self, conns: Vec<u64>) {
        conns.into_iter().for_each(|c| self.ctx.out.close(c));
    }

    /// Keeps listening, wherever the addresses go, for as long as it is `turn`.
    fn follow(&self, turn: u64) {
        let me = self.me.clone();
        std::thread::spawn(move || {
            let mut looked: Option<Instant> = None;
            while let Some(r) = me.upgrade() {
                if looked.is_none_or(|at| at.elapsed() >= r.net.look) {
                    r.move_to(turn, (r.net.find)());
                    looked = Some(Instant::now());
                }
                let Some(new) = r.knocks(turn) else { return };
                new.into_iter().for_each(|s| (r.accept)(s));
                let tick = r.net.tick;
                drop(r);
                std::thread::sleep(tick);
            }
        });
    }

    fn move_to(&self, turn: u64, ips: Vec<IpAddr>) {
        let mut st = self.lock();
        if st.turn != turn {
            return;
        }
        st.doors.retain(|(at, _)| ips.contains(&at.ip()));
        for ip in ips {
            if !st.doors.iter().any(|(at, _)| at.ip() == ip)
                && let Ok(door) = self.open(ip, st.saved.port)
            {
                st.doors.push(door);
            }
        }
    }

    /// The only place that listens.
    fn open(&self, ip: IpAddr, port: u16) -> std::io::Result<(SocketAddr, TcpListener)> {
        if ip.is_unspecified() || !(self.net.of_it)(ip) {
            return Err(Io::AddrNotAvailable.into());
        }
        let listener = TcpListener::bind((ip, port))?;
        listener.set_nonblocking(true)?;
        Ok((listener.local_addr()?, listener))
    }

    /// Who came since the last time. None: another turn, stop.
    fn knocks(&self, turn: u64) -> Option<Vec<TcpStream>> {
        let mut st = self.lock();
        if st.turn != turn {
            return None;
        }
        let mut new = vec![];
        st.doors.retain(|(_, listener)| {
            for _ in 0..AT_ONCE {
                match listener.accept() {
                    // from elsewhere: hung up on by letting go of it
                    Ok((s, from))
                        if (self.net.of_it)(from.ip()) && s.set_nonblocking(false).is_ok() =>
                    {
                        new.push(s)
                    }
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

    fn enable(&self, who: &Caller, port: Option<u16>) -> Result<Value, Failure> {
        if port == Some(0) {
            return Err(Failure::invalid("port is 1 to 65535"));
        }
        let on = |st: &State| match port {
            _ if !st.saved.enabled => Ok(None),
            Some(p) if p != st.saved.port => Err(Failure::new(
                ErrorKind::Exists,
                "it is on already, on another port",
            )),
            _ => Ok(Some(json!({ "remote": st.view() }))),
        };
        if let Some(already) = on(&self.lock())? {
            return Ok(already);
        }
        let ips = (self.net.find)();
        if ips.is_empty() {
            return Err(unsupported(NO_ADDRESS));
        }
        let (text, listens) = if self.ctx.consent.korean() {
            (
                "Tailscale로 이어진 다른 기기에서 daepilot에 접속하도록 허락할까요? 기기가 들어오려면 이 컴퓨터에서 만든 코드가 있어야 해요.",
                "접속 주소",
            )
        } else {
            (
                "It wants to open daepilot to your other devices over Tailscale. A device still needs a code from this computer to get in.",
                "Listens on",
            )
        };
        let q = Question {
            app: self
                .ctx
                .out
                .app(&who.app)
                .map_or_else(|| "daepilot".into(), |(name, _)| name),
            text: text.into(),
            detail: format!(
                "{listens}: {}",
                ips.iter()
                    .map(IpAddr::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        if !self.lock().asking.insert(who.app.clone()) {
            return Err(Failure::new(ErrorKind::Exists, "already asking"));
        }
        let still = || !self.lock().stopped && self.ctx.out.is_open(who.conn);
        let yes = self.ctx.consent.ask(&q, &still) && still();
        self.lock().asking.remove(&who.app);
        if !yes {
            return Err(Failure::new(ErrorKind::ConsentDenied, "the user said no"));
        }

        let ips = (self.net.find)();
        let mut st = self.lock();
        // two asked at the same time
        if let Some(already) = on(&st)? {
            return Ok(already);
        }
        // a port of our own that stays the same: below those the system gives to outgoing connections
        let ports = match port {
            Some(p) => vec![p],
            None => (0..20)
                .map(|_| 20_000 + u16::from_le_bytes(safe::random()) % 12_000)
                .collect(),
        };
        let mut trouble = None;
        for port in ports {
            for ip in &ips {
                match self.open(*ip, port) {
                    Ok(door) => st.doors.push(door),
                    Err(e) => trouble = Some(e),
                }
            }
            if !st.doors.is_empty() {
                st.saved.port = port;
                break;
            }
        }
        if st.doors.is_empty() {
            return Err(match trouble {
                None => unsupported(NO_ADDRESS),
                Some(e) if e.kind() == Io::AddrInUse => {
                    Failure::new(ErrorKind::Exists, "the port is taken")
                }
                Some(e) => Failure::internal(format!("it can't listen: {e}")),
            });
        }
        (st.saved.enabled, st.saved.by) = (true, who.app.clone());
        if let Err(e) = self.save(&st) {
            st.saved.enabled = false;
            st.shut();
            return Err(e);
        }
        st.turn += 1;
        self.follow(st.turn);
        Ok(json!({ "remote": st.view() }))
    }

    fn disable(&self) -> Result<Value, Failure> {
        let (conns, saved, view) = {
            let mut st = self.lock();
            st.saved.enabled = false;
            (st.shut(), self.save(&st), st.view())
        };
        self.close(conns);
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
        let mut st = self.lock();
        if !st.saved.enabled {
            return Err(unsupported("remote is off"));
        }
        if st.doors.is_empty() {
            return Err(unsupported(NO_ADDRESS));
        }
        let code = new_code();
        st.invites.retain(|i| i.app != who.app);
        st.invites.push(Invite {
            code: code.clone(),
            app: who.app.clone(),
            grants,
            until: Instant::now() + CODE_LIVES,
            wrong: 0,
        });
        let expires = safe::now_ms() + CODE_LIVES.as_millis() as u64;
        Ok(json!({ "code": code, "expiresAt": expires, "urls": st.view()["urls"] }))
    }

    /// The invite `code` is for, used up. A wrong one counts against them all.
    fn redeem(&self, code: &str) -> Option<Invite> {
        let mut st = self.lock();
        st.invites.retain(|i| i.until > Instant::now());
        // each is looked at, so the time doesn't tell which one it was
        let hits: Vec<usize> = (0..st.invites.len())
            .filter(|n| safe::same(&st.invites[*n].code, code))
            .collect();
        if let Some(n) = hits.first() {
            return Some(st.invites.remove(*n));
        }
        st.invites.iter_mut().for_each(|i| i.wrong += 1);
        st.invites.retain(|i| i.wrong < TRIES);
        None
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
        self.close(conns);
        saved.map(|()| json!({}))
    }
}

fn new_code() -> String {
    let mut code = String::new();
    while code.len() < CODE {
        // a byte past the last whole round would make the first letters likelier
        let fair = 256 - 256 % LETTERS.len();
        let bytes = safe::random::<32>();
        let good = bytes.iter().map(|b| *b as usize).filter(|b| *b < fair);
        code.extend(
            good.take(CODE - code.len())
                .map(|b| LETTERS[b % LETTERS.len()] as char),
        );
    }
    code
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

    fn pair(&self, code: &str, name: &str) -> Result<Value, Failure> {
        let name = name.trim();
        if !(1..=60).contains(&name.chars().count()) || safe::visible(name) != name {
            // says nothing about the code: it wasn't looked at
            return Err(Failure::invalid("name is 1 to 60 characters"));
        }
        let code: String = code
            .chars()
            .filter(|c| !matches!(c, ' ' | '-'))
            .map(|c| c.to_ascii_uppercase())
            .collect();
        let invite = self.redeem(&code).ok_or_else(refused)?;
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

#[derive(Deserialize)]
struct Enable {
    #[serde(default)]
    port: Option<u16>,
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
                self.enable(who, p.port)
            }
            "remote.disable" => self.disable(),
            "remote.status" => Ok(json!({ "remote": self.lock().view() })),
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
                    json!({ "id": d.id, "name": d.name, "grants": d.grants, "pairedAt": d.paired_at, "seenAt": d.seen_at, "connected": connected })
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
        {
            let mut st = self.lock();
            let on = st.saved.enabled && !st.stopped;
            if let Some(d) = st.saved.devices.iter_mut().find(|d| on && d.id == *id) {
                d.seen_at = safe::now_ms();
                st.conns.insert(who.conn, id.clone());
                let _ = self.save(&st);
                return;
            }
        }
        // removed, or turned off, since its hello
        self.ctx.out.close(who.conn);
    }

    fn gone(&self, who: &Caller) {
        let mut st = self.lock();
        if let Some(id) = st.conns.remove(&who.conn)
            && let Some(d) = st.saved.devices.iter_mut().find(|d| d.id == id)
        {
            d.seen_at = safe::now_ms();
            let _ = self.save(&st);
        }
    }

    fn removed(&self, app: &str) {
        let conns = {
            let mut st = self.lock();
            st.invites.retain(|i| i.app != app);
            st.saved.devices.retain(|d| d.app != app);
            let mut conns = st.orphans();
            // nobody is left who wanted it open
            if st.saved.enabled && st.saved.by == app && st.saved.devices.is_empty() {
                st.saved.enabled = false;
                conns.extend(st.shut());
            }
            let _ = self.save(&st);
            conns
        };
        self.close(conns);
    }

    fn stop(&self) {
        let mut st = self.lock();
        st.stopped = true;
        st.shut();
    }
}

#[cfg(test)]
mod tests;
