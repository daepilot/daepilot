//! "Tailscale" in these tests is 127.0.0.1: nothing here listens on a network.

use super::*;
use crate::autostart::System;
use crate::safe::fakes::*;
use std::net::Ipv4Addr;
use std::sync::mpsc::{Receiver, channel};

const ALL: &[Grant] = &[Grant::Run, Grant::Process, Grant::Extension, Grant::Remote];
const HERE: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

struct Scene {
    w: World,
    r: Arc<Remote>,
    ips: Arc<Mutex<Vec<IpAddr>>>,
    came: Receiver<Opens>,
}

impl Drop for Scene {
    fn drop(&mut self) {
        self.r.stop();
    }
}

fn remote(
    w: &World,
    ips: &Arc<Mutex<Vec<IpAddr>>>,
    of_it: fn(IpAddr) -> bool,
) -> (Arc<Remote>, Receiver<Opens>) {
    let (tx, came) = channel();
    let (tx, ips) = (Mutex::new(tx), ips.clone());
    let accept: Accept = Arc::new(move |_, s| tx.lock().unwrap().send(s).unwrap());
    let quick = Duration::from_millis(5);
    let net = Around {
        tailscale: Range {
            find: Box::new(move || ips.lock().unwrap().clone()),
            of_it,
        },
        lan: Range {
            find: Box::new(Vec::new),
            of_it,
        },
        outgoing: Box::new(Vec::new),
        clock: Box::new(SystemTime::now),
        look: quick,
        tick: quick,
        autostart: None,
    };
    (Remote::with(w.ctx(), accept, net), came)
}

impl Scene {
    fn new() -> Scene {
        let w = World::new(Some(true));
        w.out.grant("a", ALL);
        w.out.grant("b", ALL);
        let ips = Arc::new(Mutex::new(vec![HERE]));
        let (r, came) = remote(&w, &ips, |ip| ip.is_loopback());
        r.started();
        Scene { w, r, ips, came }
    }

    fn on() -> Scene {
        let s = Scene::new();
        s.call(&app("a"), "remote.enable", json!({})).unwrap();
        s
    }

    fn call(&self, who: &Caller, method: &str, params: Value) -> Result<Value, ErrorKind> {
        self.r.call(who, method, params).map_err(|e| e.kind)
    }

    fn at(&self) -> Option<SocketAddr> {
        address(&self.r)
    }

    fn code(&self, grants: &[Grant]) -> String {
        self.call(&app("a"), "remote.invite", json!({ "grants": grants }))
            .unwrap()["code"]
            .as_str()
            .unwrap()
            .into()
    }

    fn pair(&self, code: &str) -> Result<Value, ErrorKind> {
        self.r.pair(code, "Phone").map_err(|e| e.kind)
    }

    /// Pairs a phone for app a: (its id, its token).
    fn phone(&self) -> (String, String) {
        let p = self
            .pair(&self.code(&[Grant::Run, Grant::Process]))
            .unwrap();
        (
            p["device"].as_str().unwrap().into(),
            p["token"].as_str().unwrap().into(),
        )
    }

    fn connect(&self, (id, token): &(String, String), conn: u64) -> Caller {
        let Who { app, kind, grants } = self.r.hello(id, token).unwrap();
        self.r.urls(conn);
        let who = Caller {
            conn,
            app,
            kind,
            grants,
        };
        self.r.came(&who);
        who
    }

    /// What those were closed with.
    fn codes(&self) -> Vec<u16> {
        self.w.out.codes.lock().unwrap().clone()
    }

    fn closed(&self) -> Vec<u64> {
        self.w.out.closed.lock().unwrap().clone()
    }
}

fn address(r: &Remote) -> Option<SocketAddr> {
    let status = r.call(&cli(9), "remote.status", json!({})).unwrap();
    let url = status["remote"]["urls"][0].as_str()?;
    Some(
        url.strip_prefix("ws://")
            .unwrap()
            .strip_suffix("/v1/sealed")
            .unwrap()
            .parse()
            .unwrap(),
    )
}

fn app(name: &str) -> Caller {
    caller(1, name, ALL)
}

#[test]
fn off_until_the_person_says_yes() {
    let s = Scene::new();
    let key = s.r.key().unwrap().public.clone();
    let off = json!({ "remote": { "enabled": false, "urls": [], "key": key, "lan": false, "relay": null } });
    assert_eq!(s.call(&app("a"), "remote.status", json!({})).unwrap(), off);
    assert_eq!(
        s.call(&app("a"), "remote.invite", json!({ "grants": ["run"] })),
        Err(ErrorKind::Unsupported)
    );
    *s.w.person.yes.lock().unwrap() = Some(false);
    assert_eq!(
        s.call(&app("a"), "remote.enable", json!({})),
        Err(ErrorKind::ConsentDenied)
    );
    s.r.lock().refused.clear();
    // the app leaves before the person decides
    *s.w.person.yes.lock().unwrap() = None;
    std::thread::scope(|t| {
        let r = &s.r;
        let asked = t.spawn(|| r.call(&caller(9, "a", ALL), "remote.enable", json!({})));
        until("the question", || s.w.asked() == 2);
        // one question at a time
        assert_eq!(
            s.call(&app("a"), "remote.enable", json!({})),
            Err(ErrorKind::Exists)
        );
        s.w.out.close(9);
        assert_eq!(
            asked.join().unwrap().unwrap_err().kind,
            ErrorKind::ConsentDenied
        );
    });
    assert!(s.at().is_none());

    *s.w.person.yes.lock().unwrap() = Some(true);
    let on = s.call(&app("a"), "remote.enable", json!({})).unwrap();
    assert_eq!(on["remote"]["enabled"], true);
    let at = s.at().unwrap();
    assert!(at.ip() == HERE && (20_000..32_000).contains(&at.port()));
    // on already: nothing to ask
    assert_eq!(s.call(&app("b"), "remote.enable", json!({})).unwrap(), on);
    assert_eq!(s.w.asked(), 3);

    let mine = TcpStream::connect(at).unwrap();
    let theirs = s.came.recv_timeout(Duration::from_secs(20)).unwrap();
    let hello = std::thread::spawn(move || {
        ws::connect(&mine, Duration::from_secs(20), "").unwrap();
        mine.local_addr().unwrap()
    });
    let theirs = theirs(Duration::from_secs(20)).unwrap();
    let from = theirs.direct().unwrap().peer_addr().unwrap();
    assert_eq!(from, hello.join().unwrap());
    assert_eq!(s.call(&app("a"), "remote.disable", json!({})).unwrap(), off);
    // on Unix a program another test starts just then holds the listener too, until it is that program
    until("nobody listens", || TcpStream::connect(at).is_err());
}

#[test]
fn without_a_tailscale_address_there_is_nothing_to_turn_on() {
    let s = Scene::new();
    s.ips.lock().unwrap().clear();
    assert_eq!(
        s.call(&app("a"), "remote.enable", json!({})),
        Err(ErrorKind::Unsupported)
    );
    assert_eq!(s.w.asked(), 0);
    // everywhere, or an address of another network: never, whatever the finder says
    for ip in ["0.0.0.0", "::", "192.168.0.1"] {
        *s.ips.lock().unwrap() = vec![ip.parse().unwrap()];
        assert!(
            s.call(&app("a"), "remote.enable", json!({})).is_err(),
            "{ip}"
        );
        assert!(s.at().is_none());
    }
}

#[test]
fn it_follows_the_address_and_comes_back_after_a_restart() {
    let mut s = Scene::on();
    let at = s.at().unwrap();
    s.ips.lock().unwrap().clear();
    until("no door", || s.at().is_none());
    assert!(TcpStream::connect(at).is_err());
    assert_eq!(
        s.call(&app("a"), "remote.invite", json!({ "grants": ["run"] })),
        Err(ErrorKind::Unsupported)
    );
    s.ips.lock().unwrap().push(HERE);
    until("the same door", || s.at() == Some(at));
    let phone = s.phone();

    s.r.stop();
    assert!(s.r.hello(&phone.0, &phone.1).is_none());
    (s.r, s.came) = remote(&s.w, &s.ips, |ip| ip.is_loopback());
    assert!(s.at().is_none());
    s.r.started();
    until("the same door", || s.at() == Some(at));
    assert_eq!(s.w.asked(), 1);
    assert!(s.r.hello(&phone.0, &phone.1).is_some());
}

#[test]
fn who_comes_from_another_network_is_hung_up_on() {
    let s = Scene::on();
    // ours to listen on, but nobody calls from there
    let st = std::mem::take(&mut *s.r.lock());
    let (r, came) = remote(&s.w, &s.ips, |_| false);
    let at = st.doors[0].at;
    *r.lock() = st;
    let mine = TcpStream::connect(at).unwrap();
    let turn = r.lock().turn;
    until("it is taken", || {
        assert!(r.knocks(turn).unwrap().is_empty());
        mine.set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        match std::io::Read::read(&mut &mine, &mut [0; 1]) {
            Ok(n) => n == 0,
            Err(e) => e.kind() == Io::ConnectionReset || e.kind() == Io::ConnectionAborted,
        }
    });
    assert!(came.try_recv().is_err());
}

#[test]
fn a_code_works_once() {
    let s = Scene::on();
    let invite = s
        .call(&app("a"), "remote.invite", json!({ "grants": ["run"] }))
        .unwrap();
    let code = invite["code"].as_str().unwrap();
    assert_eq!(URL_SAFE_NO_PAD.decode(code).unwrap().len(), 16);
    let left = invite["expiresAt"].as_u64().unwrap() - safe::now_ms();
    assert!(
        (290_000..=300_000).contains(&left)
            && invite["urls"][0]
                .as_str()
                .unwrap()
                .starts_with("ws://127.0.0.1:")
    );
    // a bad name costs nothing and tells nothing
    for name in ["", " ", "a\u{202e}b", &"x".repeat(61)] {
        assert_eq!(s.r.pair(code, name).unwrap_err().kind, ErrorKind::Invalid);
        assert_eq!(
            s.r.pair("WRONG", name).unwrap_err().kind,
            ErrorKind::Invalid
        );
    }
    let got = s.pair(code).unwrap();
    assert_eq!(
        (&got["app"], &got["grants"]),
        (&json!("a"), &json!(["run"]))
    );
    assert_eq!(s.pair(code), Err(ErrorKind::Unauthorized));
    // only the hash is kept
    let file = std::fs::read_to_string(s.w.home.join("devices.json")).unwrap();
    let token = got["token"].as_str().unwrap();
    assert!(!file.contains(token) && file.contains(&safe::hash(token)));
}

#[test]
fn a_code_holds_five_minutes_and_nobody_can_spoil_it() {
    let s = Scene::on();
    // whoever tries, however often: others can pair
    let mine = s.code(&[Grant::Run]);
    let invite = s.call(&app("b"), "remote.invite", json!({ "grants": ["run"] }));
    let theirs = invite.unwrap()["code"].as_str().unwrap().to_string();
    for wrong in ["", "AAAAAAAAAA", &mine[1..], &mine.to_uppercase()] {
        for _ in 0..50 {
            assert_eq!(s.pair(wrong), Err(ErrorKind::Unauthorized));
        }
    }
    assert_eq!(s.pair(&mine).unwrap()["app"], "a");
    assert_eq!(s.pair(&theirs).unwrap()["app"], "b");
    // a new one takes the place of the last
    let (old, new) = (s.code(&[Grant::Run]), s.code(&[Grant::Run]));
    assert_eq!(s.pair(&old), Err(ErrorKind::Unauthorized));
    s.r.lock().invites[0].until = Instant::now();
    assert_eq!(s.pair(&new), Err(ErrorKind::Unauthorized));
    // turned off: gone too
    let code = s.code(&[Grant::Run]);
    s.call(&app("a"), "remote.disable", json!({})).unwrap();
    assert_eq!(s.pair(&code), Err(ErrorKind::Unauthorized));
}

#[test]
fn after_a_no_the_person_has_peace() {
    let s = Scene::new();
    let ask = |who: &str| s.call(&app(who), "remote.enable", json!({}));
    *s.w.person.yes.lock().unwrap() = Some(false);
    assert_eq!(ask("a"), Err(ErrorKind::ConsentDenied));
    *s.w.person.yes.lock().unwrap() = Some(true);
    assert_eq!(ask("a"), Err(ErrorKind::ConsentDenied));
    assert_eq!(s.w.asked(), 1);
    // that no was for this app
    ask("b").unwrap();
    s.call(&app("b"), "remote.disable", json!({})).unwrap();
    assert_eq!(ask("a"), Err(ErrorKind::ConsentDenied));
    // (a computer just started has no time that long ago)
    match Instant::now().checked_sub(LATER) {
        Some(before) => s.r.lock().refused.insert("a".into(), before),
        None => s.r.lock().refused.remove("a"),
    };
    ask("a").unwrap();
    assert_eq!(s.w.asked(), 3);
    // removed: when it is agreed to again it may ask again
    s.call(&app("a"), "remote.disable", json!({})).unwrap();
    *s.w.person.yes.lock().unwrap() = Some(false);
    assert_eq!(ask("a"), Err(ErrorKind::ConsentDenied));
    s.r.removed("a");
    *s.w.person.yes.lock().unwrap() = Some(true);
    ask("a").unwrap();
}

/// `daepilot remote reset`
#[test]
fn starting_over() {
    let s = Scene::on();
    let phone = s.phone();
    let there = s.connect(&phone, 10);
    let (id, token) = phone;
    let key = s.r.key().unwrap().public.clone();
    s.r.stop();
    assert_eq!(reset(&s.w.home, Some(WORKS)).unwrap(), 1);
    // the old daemon's last connection ends only now: it leaves the files alone
    s.r.gone(&there);
    let (r, _came) = remote(&s.w, &s.ips, |ip| ip.is_loopback());
    r.started();
    let status = r.call(&app("a"), "remote.status", json!({})).unwrap()["remote"].take();
    assert_eq!(
        (&status["enabled"], &status["urls"]),
        (&json!(false), &json!([]))
    );
    assert_ne!(status["key"], json!(key));
    assert!(r.hello(&id, &token).is_none());
    r.call(&app("a"), "remote.enable", json!({})).unwrap();
    assert!(r.hello(&id, &token).is_none());
    r.stop();
    // files nobody can read any more
    std::fs::write(s.w.home.join("devices.json"), "{").unwrap();
    std::fs::write(s.w.home.join("remote.key"), "?").unwrap();
    assert_eq!(reset(&s.w.home, Some(WORKS)).unwrap(), 0);
}

#[test]
fn a_device_has_a_part_of_what_its_app_has_now() {
    let s = Scene::on();
    for grants in [json!([]), json!(["everything"])] {
        assert_eq!(
            s.call(&app("a"), "remote.invite", json!({ "grants": grants })),
            Err(ErrorKind::Invalid)
        );
    }
    // never these; not what the app doesn't have; not what this connection doesn't have
    for grants in [
        json!(["extension"]),
        json!(["run", "remote"]),
        json!(["folder"]),
    ] {
        assert_eq!(
            s.call(&app("a"), "remote.invite", json!({ "grants": grants })),
            Err(ErrorKind::Forbidden)
        );
    }
    let less = caller(1, "a", &[Grant::Run, Grant::Remote]);
    assert_eq!(
        s.call(&less, "remote.invite", json!({ "grants": ["process"] })),
        Err(ErrorKind::Forbidden)
    );
    // the command line isn't an app a device could act for
    assert_eq!(
        s.call(&cli(3), "remote.invite", json!({ "grants": ["run"] })),
        Err(ErrorKind::Unsupported)
    );

    let (id, token) = s.phone();
    let who = s.r.hello(&id, &token).unwrap();
    assert_eq!(
        who,
        Who {
            app: "a".into(),
            kind: Kind::Device(id.clone()),
            grants: vec![Grant::Run, Grant::Process]
        }
    );
    assert!(
        s.r.hello(&id, "").is_none()
            && s.r.hello(&id, &safe::hash(&token)).is_none()
            && s.r.hello("", &token).is_none()
    );
    s.w.out.grant("a", &[Grant::Run, Grant::Remote]);
    assert_eq!(s.r.hello(&id, &token).unwrap().grants, [Grant::Run]);
    // the app may no longer let devices in, or is gone
    s.w.out.grant("a", &[Grant::Run]);
    assert!(s.r.hello(&id, &token).is_none());
    s.w.out.apps.lock().unwrap().remove("a");
    assert!(s.r.hello(&id, &token).is_none());
}

#[test]
fn removing_a_device_or_turning_it_off_hangs_up() {
    let s = Scene::on();
    let (one, two) = (s.phone(), s.phone());
    let first = s.connect(&one, 11);
    s.connect(&one, 12);
    s.connect(&two, 13);
    let list = |who: &Caller| {
        s.call(who, "device.list", json!({})).unwrap()["devices"]
            .as_array()
            .unwrap()
            .clone()
    };
    let mine = list(&app("a"));
    assert!(
        mine.len() == 2
            && mine[0]["connected"] == true
            && mine[0]["name"] == "Phone"
            && mine[0].get("tokenHash").is_none()
    );
    assert!(list(&app("b")).is_empty() && list(&cli(3)).len() == 2);
    // a device looks after none, whatever the server let through
    assert_eq!(
        s.call(&first, "device.list", json!({})),
        Err(ErrorKind::Forbidden)
    );
    assert_eq!(
        s.call(&app("b"), "device.remove", json!({ "id": one.0 })),
        Err(ErrorKind::NotFound)
    );

    s.call(&app("a"), "device.remove", json!({ "id": one.0 }))
        .unwrap();
    let mut closed = s.closed();
    closed.sort();
    assert_eq!(closed, [11, 12]);
    assert!(s.r.hello(&one.0, &one.1).is_none());
    // it said hello just before
    s.r.urls(14);
    s.r.came(&Caller { conn: 14, ..first });
    assert_eq!(s.closed().last(), Some(&14));

    s.call(&app("a"), "remote.disable", json!({})).unwrap();
    assert_eq!(s.closed().last(), Some(&13));
    assert!(s.r.hello(&two.0, &two.1).is_none());
    assert!(s.r.off());
    // paired still, once it is on again
    s.call(&app("a"), "remote.enable", json!({})).unwrap();
    s.connect(&two, 15);
    s.r.removed("a");
    assert_eq!(s.closed().last(), Some(&15));
    let (gone, off) = (CLOSE_REMOVED, CLOSE_REMOTE_OFF);
    assert_eq!(s.codes(), [gone, gone, gone, off, gone]);
    // the app that turned it on is gone, and nobody else uses it
    assert!(s.at().is_none() && list(&cli(3)).is_empty());
}

#[test]
fn it_is_off_once_nobody_is_left_who_uses_it() {
    let s = Scene::on();
    let invite = s.call(&app("b"), "remote.invite", json!({ "grants": ["run"] }));
    s.pair(invite.unwrap()["code"].as_str().unwrap()).unwrap();
    // the app that turned it on goes: another one's phone still needs it
    s.w.out.apps.lock().unwrap().remove("a");
    s.r.removed("a");
    assert!(s.at().is_some());
    s.w.out.apps.lock().unwrap().remove("b");
    s.r.removed("b");
    assert!(s.at().is_none());
}

// ---- its other ways in, and starting with the computer ----

static STARTS: Mutex<bool> = Mutex::new(false);
/// One test at a time says whether the daemon starts with the computer.
static ONE: Mutex<()> = Mutex::new(());

fn starts() -> bool {
    *STARTS.lock().unwrap()
}

/// Off; "Tailscale" is nowhere, 127.0.0.1 is a private address.
fn wide(w: &World, autostart: System) -> Arc<Remote> {
    let quick = Duration::from_millis(5);
    let of_it: fn(IpAddr) -> bool = |ip| ip.is_loopback();
    let around = Around {
        tailscale: Range {
            find: Box::new(Vec::new),
            of_it,
        },
        lan: Range {
            find: Box::new(|| vec![HERE]),
            of_it,
        },
        outgoing: Box::new(Vec::new),
        clock: Box::new(SystemTime::now),
        look: quick,
        tick: quick,
        autostart: Some(autostart),
    };
    w.out.grant("a", ALL);
    let r = Remote::with(w.ctx(), Arc::new(|_, _| {}), around);
    r.started();
    r
}

const WORKS: System = (
    || Ok(starts()),
    |on| {
        *STARTS.lock().unwrap() = on;
        Ok(())
    },
);

fn enable(r: &Remote, how: Value) -> Result<Value, ErrorKind> {
    let on = r.call(&app("a"), "remote.enable", how);
    on.map(|mut v| v["remote"].take()).map_err(|e| e.kind)
}

/// Nobody is there: a port this computer just gave and took back.
fn nowhere() -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    format!("ws://{}", l.local_addr().unwrap())
}

#[test]
fn other_options_are_asked_for_again_and_take_the_place_of_the_old() {
    let w = World::new(Some(true));
    let r = wide(&w, (|| Ok(true), |_| panic!("it starts already")));
    let asked = |n: usize| {
        let all = w.person.asked.lock().unwrap();
        assert_eq!(all.len(), n);
        all.last().cloned()
    };
    // Tailscale alone has no address here
    assert_eq!(enable(&r, json!({})), Err(ErrorKind::Unsupported));
    for bad in [
        json!({ "port": 0 }),
        json!({ "relay": "ws://relay.example.com" }),
        json!({ "relay": 1 }),
        json!({ "relay": "wss://a", "relayToken": "" }),
        json!({ "relay": "wss://a", "relayToken": "a\nb" }),
    ] {
        assert_eq!(enable(&r, bad.clone()), Err(ErrorKind::Invalid), "{bad}");
    }
    asked(0);

    let on = enable(&r, json!({ "lan": true })).unwrap();
    let door = on["urls"][0].as_str().unwrap().to_string();
    assert!(on["lan"] == true && on["relay"].is_null() && door.ends_with("/v1/sealed"));
    let (_, _, detail) = asked(1).unwrap();
    assert!(
        detail.contains("Tailscale network (none now)")
            && detail.contains("private network")
            && detail.contains("127.0.0.1")
            && detail.contains("starts with the computer")
            && detail.contains("without asking you again")
            && !detail.contains("relay")
            && !detail.contains("No longer"),
        "{detail}"
    );
    // the same, or nothing said: nothing to ask
    for same in [json!({}), json!({ "lan": true }), json!({ "relay": null })] {
        assert_eq!(enable(&r, same).unwrap(), on);
    }
    asked(1);

    // a relay besides, which can't be reached
    let relay = nowhere();
    r.lock().conns.insert(7, "phone".into());
    let both = enable(&r, json!({ "relay": relay, "relayToken": "secret" })).unwrap();
    assert_eq!(both["lan"], true);
    assert_eq!(both["relay"], json!({ "url": relay, "connected": false }));
    let host = &r.key().unwrap().host;
    assert_eq!(both["urls"], json!([door, format!("{relay}/v1/to/{host}")]));
    assert!(!both.to_string().contains("secret"));
    let (_, _, detail) = asked(2).unwrap();
    assert!(
        detail.contains(&relay) && !detail.contains("secret"),
        "{detail}"
    );
    // nothing was taken away
    assert!(w.out.closed.lock().unwrap().is_empty());
    assert_eq!(enable(&r, json!({})).unwrap(), both);
    assert_eq!(enable(&r, json!({ "relayToken": "secret" })).unwrap(), both);
    asked(2);

    // no, and all stays
    *w.person.yes.lock().unwrap() = Some(false);
    assert_eq!(
        enable(&r, json!({ "lan": false })),
        Err(ErrorKind::ConsentDenied)
    );
    let (_, _, detail) = asked(3).unwrap();
    let (_, gone) = detail.split_once("No longer:").expect("what goes away");
    let (gone, _) = gone.split_once("If you allow it:").unwrap();
    assert!(
        gone.contains("private network") && !gone.contains("relay"),
        "{gone}"
    );
    r.lock().refused.clear();
    *w.person.yes.lock().unwrap() = Some(true);
    assert_eq!(enable(&r, json!({})).unwrap(), both);
    // a port somebody has: likewise
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    assert_eq!(enable(&r, json!({ "port": port })), Err(ErrorKind::Exists));
    assert_eq!(enable(&r, json!({})).unwrap(), both);
    drop(taken);
    let moved = enable(&r, json!({ "port": port })).unwrap();
    assert_eq!(moved["urls"][0], format!("ws://127.0.0.1:{port}/v1/sealed"));
    // whoever was connected comes back by a way that is still there
    assert_eq!(*w.out.closed.lock().unwrap(), [7]);

    // only the relay: nothing listens, and there is a way in still
    let less = enable(&r, json!({ "lan": false })).unwrap();
    assert_eq!(less["urls"], json!([both["urls"][1]]));
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
    let invite = r.call(&app("a"), "remote.invite", json!({ "grants": ["run"] }));
    assert_eq!(invite.unwrap()["urls"], less["urls"]);
    // without it either there would be none
    assert_eq!(
        enable(&r, json!({ "relay": null })),
        Err(ErrorKind::Unsupported)
    );

    // back after a restart, without a question
    r.stop();
    let n = w.asked();
    let r = wide(&w, WORKS);
    assert_eq!(enable(&r, json!({})).unwrap(), less);
    assert_eq!(r.lock().saved.relay().unwrap().token.unwrap(), "secret");
    asked(n);
    // off: nothing of it is left for the next time
    r.call(&app("a"), "remote.disable", json!({})).unwrap();
    let file = std::fs::read_to_string(w.home.join("devices.json")).unwrap();
    assert!(!file.contains("secret") && !file.contains(&relay));
    assert_eq!(enable(&r, json!({})), Err(ErrorKind::Unsupported));
    r.stop();
}

#[test]
fn it_starts_with_the_computer_while_it_is_on() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let w = World::new(Some(true));
    let r = wide(&w, WORKS);
    let off = |r: &Remote| r.call(&app("a"), "remote.disable", json!({})).unwrap();
    // no: nothing changes
    *w.person.yes.lock().unwrap() = Some(false);
    enable(&r, json!({ "lan": true })).unwrap_err();
    assert!(!starts());
    r.lock().refused.clear();
    *w.person.yes.lock().unwrap() = Some(true);
    enable(&r, json!({ "lan": true })).unwrap();
    assert!(starts());
    // still known after a restart
    r.stop();
    let mut r = wide(&w, WORKS);
    off(&r);
    assert!(!starts());
    // the app that wanted it is gone
    enable(&r, json!({ "lan": true })).unwrap();
    assert!(starts());
    r.removed("a");
    assert!(!starts());
    // the user's own wish isn't touched
    WORKS.1(true).unwrap();
    enable(&r, json!({ "lan": true })).unwrap();
    off(&r);
    assert!(starts());
    WORKS.1(false).unwrap();
    // an extension needs it still
    let other = Part::new("extensions", &w.home, Some(WORKS));
    enable(&r, json!({ "lan": true })).unwrap();
    other.wants().unwrap();
    off(&r);
    assert!(starts());
    other.leaves().unwrap();
    assert!(!starts());
    // starting over leaves nothing that starts, but what the user wanted
    for (mine, after) in [(false, false), (true, true)] {
        WORKS.1(mine).unwrap();
        enable(&r, json!({ "lan": true })).unwrap();
        r.stop();
        reset(&w.home, Some(WORKS)).unwrap();
        assert_eq!(starts(), after);
        r = wide(&w, WORKS);
    }
    WORKS.1(false).unwrap();
    // an earlier daemon had turned it on, and kept that with the devices
    enable(&r, json!({ "lan": true })).unwrap();
    r.stop();
    crate::autostart::forget(&w.home);
    let file = w.home.join("devices.json");
    let mut saved: Value = safe::read(&file).unwrap();
    saved["autostart"] = json!(true);
    safe::write(&file, &saved).unwrap();
    let r = wide(&w, WORKS);
    assert!(starts());
    off(&r);
    assert!(!starts());
    r.stop();
    // it can't: remote is on all the same
    let unable: System = (|| Ok(false), |_| Err(Io::Unsupported.into()));
    let r = wide(&w, unable);
    assert_eq!(enable(&r, json!({ "lan": true })).unwrap()["enabled"], true);
    assert_eq!(off(&r)["remote"]["enabled"], false);
}

#[test]
fn a_file_of_an_earlier_version_still_counts() {
    let s = Scene::new();
    let token = safe::token();
    let old = json!({
        "enabled": true, "by": "a", "port": 23456,
        "devices": [{ "id": "p", "name": "Phone", "app": "a", "grants": ["run"], "tokenHash": safe::hash(&token), "pairedAt": 1, "seenAt": 1 }]
    });
    std::fs::write(s.w.home.join("devices.json"), old.to_string()).unwrap();
    let (r, _came) = remote(&s.w, &s.ips, |ip| ip.is_loopback());
    assert!(r.hello("p", &token).is_some());
    let status = r.call(&app("a"), "remote.status", json!({})).unwrap();
    assert_eq!(
        (&status["remote"]["enabled"], &status["remote"]["lan"]),
        (&json!(true), &json!(false))
    );
}

#[test]
fn the_question_in_korean() {
    let w = World::new(Some(true));
    struct Korean;
    impl Consent for Korean {
        fn ask(&self, _: &Question, _: &dyn Fn() -> bool) -> bool {
            false
        }
        fn korean(&self) -> bool {
            true
        }
    }
    let mut ctx = w.ctx();
    ctx.consent = Arc::new(Korean);
    let r = Remote::new(ctx, Arc::new(|_, _| {}));
    let ways = |lan, relay: &str| Ways {
        lan,
        relay: Url::parse(relay),
    };
    let had = ways(false, "wss://old.example.com");
    let will = ways(true, "wss://r.example.com");
    let q = r.question(&app("a"), &[(HERE, false)], &had, &will);
    assert!(q.text.contains("허락할까요?"));
    for part in [
        "(지금은 없음)",
        "(127.0.0.1)",
        "(wss://r.example.com)",
        "없어지는 길:\n- 중계 서버를 거쳐서 (wss://old.example.com)\n",
        "다시 묻지 않고",
        "모든 앱에",
    ] {
        assert!(q.detail.contains(part), "{}", q.detail);
    }
    // not this daemon's to say: nothing about starting
    assert!(!q.detail.contains("컴퓨터를 켜면"));
    // a dialog leaves out the middle of a long one
    assert!(
        q.detail.lines().count() <= 20 && q.detail.len() < 1500,
        "{}",
        q.detail.len()
    );
}

#[test]
fn tailscales_addresses_take_both_kinds() {
    let s = Scene::on();
    let max = Duration::from_secs(20);
    for path in ["/v1", "/v1/sealed"] {
        let mine = Line::new(TcpStream::connect(s.at().unwrap()).unwrap(), max).unwrap();
        let theirs = s.came.recv_timeout(max).unwrap();
        let theirs = std::thread::spawn(move || theirs(max).map(|_| ()));
        let rest = ws::upgrade(&mine, &mine, "x", path, "").unwrap();
        mine.unread(rest);
        if path == "/v1/sealed" {
            let key = decode(&s.r.key().unwrap().public).unwrap();
            assert!(Sealed::ask(mine, &key).is_ok());
        }
        assert!(theirs.join().unwrap().is_ok(), "{path}");
    }
}

/// Its way in was taken away after the server let it in, before this part heard of it.
#[test]
fn who_came_in_just_before_a_way_was_taken_away() {
    let s = Scene::on();
    let phone = s.phone();
    let Who { app, kind, grants } = s.r.hello(&phone.0, &phone.1).unwrap();
    let conn = 21;
    assert_eq!(s.r.urls(conn).len(), 1);
    s.r.lock().cut(&|_| {});
    s.r.came(&Caller {
        conn,
        app,
        kind,
        grants,
    });
    assert_eq!((s.closed(), s.codes()), (vec![21], vec![1000]));
}
