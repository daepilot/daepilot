//! Devices over sealed connections: a private network (127.0.0.1 stands for it), somebody in the middle, and a relay
//! that isn't honest. The real relay is in relay/tests.

mod common;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use common::site::{self, BINARY, Call, PING, Phone, Site, TEXT, To, between, honest};
use common::{Client, MAX, kind, wait_for};
use daepilot::server::line::{Line, Transport};
use daepilot::server::{Limits, ws};
use daepilot_protocol::{CLOSE_REMOTE_OFF, CLOSE_REMOVED};
use serde_json::{Value, json};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A daemon with its private addresses open, and a phone paired over them.
fn paired(limits: Limits) -> (Site, Phone) {
    let s = Site::new(limits);
    s.enable(json!({ "lan": true }));
    let p = Phone::pair(&s, 0);
    (s, p)
}

#[test]
fn pairing_and_working() {
    let s = Site::new(Limits::default());
    let on = s.enable(json!({ "lan": true }));
    assert_eq!((&on["lan"], &on["relay"]), (&json!(true), &json!(null)));
    let i = s.invite();
    let url = i["urls"][0].as_str().unwrap();
    assert!(url.starts_with("ws://127.0.0.1:") && url.ends_with("/v1/sealed"));
    assert_eq!((&i["urls"], &i["key"]), (&on["urls"], &on["key"]));
    let link = i["link"].as_str().unwrap();
    let link = link.strip_prefix("daepilot://pair#").unwrap();
    let link: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(link).unwrap()).unwrap();
    assert_eq!(
        link,
        json!({ "v": 1, "code": i["code"], "key": i["key"], "urls": i["urls"] })
    );

    let mut c = Client::sealed(url, i["key"].as_str().unwrap()).unwrap();
    // a stranger from the network may do no more than over a plain way
    let nonce = json!({ "nonce": daepilot::safe::token() });
    assert_eq!(c.call("daemon.prove", nonce), kind("unauthorized"));
    let cli = json!({ "protocol": 1, "daemonToken": s.home.token() });
    assert_eq!(c.call("hello", cli), kind("unauthorized"));
    let register = s.home.register_params("two", json!([]));
    assert_eq!(c.call("app.register", register), kind("unauthorized"));
    assert_eq!(c.call("test.echo", json!(1)), kind("unauthorized"));
    let pair = json!({ "code": i["code"], "name": "Phone" });
    let got = c.call("device.pair", pair.clone()).unwrap();
    assert_eq!(c.call("device.pair", pair), kind("unauthorized"));
    let me = json!({ "protocol": 1, "device": got["device"], "token": got["token"] });
    assert_eq!(c.call("hello", me).unwrap()["grants"], json!(["process"]));
    assert_eq!(c.call("test.echo", json!("안녕")), Ok(json!("안녕")));
    assert_eq!(c.call("remote.status", json!({})), kind("forbidden"));

    // the secrets are nowhere they shouldn't be
    let log = s.home.log();
    for secret in [&i["code"], &got["token"]] {
        assert!(!log.contains(secret.as_str().unwrap()));
    }
    let private = std::fs::read_to_string(s.home.0.join("remote.key")).unwrap();
    assert!(!log.contains(&private) && !on.to_string().contains(&private));

    // removed while it's connected
    let mut app = s.app();
    let list = app.call("device.list", json!({})).unwrap();
    assert_eq!(list["devices"][0]["connected"], true);
    app.call("device.remove", json!({ "id": got["device"] }))
        .unwrap();
    assert!(c.ended());
}

#[test]
fn only_sealed_connections_there() {
    let (s, p) = paired(Limits::default());
    let port = s.status()["urls"][0]
        .as_str()
        .unwrap()
        .rsplit(':')
        .next()
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let e = Client::to(port, "").err().unwrap();
    assert!(e.to_string().contains("404"), "{e}");
    let e = Client::to(port, "Origin: http://a\r\n").err().unwrap();
    assert!(e.to_string().contains("403"), "{e}");
    // and none where the apps are
    let here = p.at(&format!("ws://127.0.0.1:{}/v1/sealed", s.home.port()));
    assert!(here.connect().is_none());
    // a page of any site may, with the key and a token
    let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let line = Line::new(tcp, MAX).unwrap();
    let origin = "Origin: https://phone.example\r\n";
    let rest = ws::upgrade(&line, &line, "x", "/v1/sealed", origin).unwrap();
    line.unread(rest);
    let mut c = Client::over(line, &p.key).unwrap();
    p.hello(&mut c).unwrap();
}

#[test]
fn messages_of_every_size() {
    let (s, p) = paired(Limits::default());
    let mut c = p.connect().unwrap();
    // around the size of one part, and the largest there is
    let empty = json!({ "jsonrpc": "2.0", "id": 100, "method": "test.echo", "params": "" });
    for size in [65517, 65518, 65519, 131036, 131037, ws::MESSAGE_MAX] {
        let x = json!("x".repeat(size - empty.to_string().len()));
        let mut ask = empty.clone();
        ask["params"] = x.clone();
        assert_eq!(ask.to_string().len(), size);
        c.send_text(&ask.to_string());
        assert_eq!(c.answer(100), Ok(x), "{size}");
    }
    let calls = s.calls.load(Ordering::SeqCst);
    let mut ask = empty.clone();
    ask["params"] = json!("x".repeat(ws::MESSAGE_MAX + 1 - empty.to_string().len()));
    let too_much = ask.to_string();
    let all = ws::client_text(&too_much);
    // it may hang up before all of it is sent
    let _ = c.sealed.as_ref().unwrap().write(&all);
    assert!(c.ended());
    assert_eq!(s.calls.load(Ordering::SeqCst), calls);

    // before hello, 64 KB
    let mut c = Client::sealed(&p.url, &p.key).unwrap();
    let much = json!({ "code": "x".repeat(65 * 1024), "name": "p" });
    c.send("device.pair", much);
    assert!(c.ended());
}

#[test]
fn who_is_in_between_changes_nothing() {
    let (s, p) = paired(Limits::default());
    let through = p.at(&between(&p.url, honest()));
    let mut c = through.connect().unwrap();
    assert_eq!(c.call("test.echo", json!(1)), Ok(json!(1)));

    type Trick = fn(&Mutex<Vec<u8>>, Vec<u8>) -> Vec<(u8, Vec<u8>)>;
    // (what is done with the third message, whether the one after it is what shows it)
    let tricks: [(&str, Trick); 8] = [
        ("one bit", |_, mut b| {
            b[0] ^= 1;
            vec![(BINARY, b)]
        }),
        ("the last bit", |_, mut b| {
            *b.last_mut().unwrap() ^= 0x80;
            vec![(BINARY, b)]
        }),
        ("cut short", |_, mut b| {
            b.pop();
            vec![(BINARY, b)]
        }),
        ("empty", |_, _| vec![(BINARY, vec![])]),
        ("as text", |_, b| {
            vec![(TEXT, b.iter().map(|b| b % 128).collect())]
        }),
        ("the one before again", |old, b| {
            vec![(BINARY, old.lock().unwrap().clone()), (BINARY, b)]
        }),
        ("something of its own", |_, _| vec![(BINARY, vec![1; 40])]),
        ("too long", |_, b| {
            vec![(BINARY, [b, vec![0; 65536]].concat())]
        }),
    ];
    for (what, trick) in tricks {
        for way in [To::Daemon, To::Device] {
            let old = Mutex::new(vec![]);
            let url = between(
                &p.url,
                Arc::new(move |to, n, b| {
                    if to == way && n == 2 {
                        return trick(&old, b);
                    }
                    if to == way {
                        *old.lock().unwrap() = b.clone();
                    }
                    vec![(BINARY, b)]
                }),
            );
            // 0: the handshake; 1: hello; 2: this call
            let mut c = p.at(&url).connect().unwrap();
            let calls = s.calls.load(Ordering::SeqCst);
            assert_eq!(
                c.call("test.echo", json!("secret")),
                kind("ended"),
                "{what} {way:?}"
            );
            let more = s.calls.load(Ordering::SeqCst) - calls;
            assert_eq!(more, usize::from(way == To::Device), "{what} {way:?}");
        }
    }

    // left out: the next one doesn't fit. A second call shows it.
    let url = between(
        &p.url,
        Arc::new(|to, n, b| {
            if to == To::Daemon && n == 2 {
                vec![]
            } else {
                vec![(BINARY, b)]
            }
        }),
    );
    let mut c = p.at(&url).connect().unwrap();
    let calls = s.calls.load(Ordering::SeqCst);
    c.send("test.echo", json!(1));
    assert_eq!(c.call("test.echo", json!(2)), kind("ended"));
    assert_eq!(s.calls.load(Ordering::SeqCst), calls);
    assert!(p.connect().is_some());
}

/// What was recorded of one connection opens nothing in another.
#[test]
fn a_recording_is_worth_nothing() {
    let (s, p) = paired(Limits::default());
    let tape = Arc::new(Mutex::new(vec![]));
    let t = tape.clone();
    let url = between(
        &p.url,
        Arc::new(move |to, _, b| {
            if to == To::Daemon {
                t.lock().unwrap().push(b.clone());
            }
            vec![(BINARY, b)]
        }),
    );
    let mut c = p.at(&url).connect().unwrap();
    c.call("test.echo", json!(1)).unwrap();
    let calls = s.calls.load(Ordering::SeqCst);

    let (at, path) = common::split(&p.url);
    let line = daepilot::remote::Url::parse(&at)
        .unwrap()
        .dial(&path, MAX)
        .unwrap();
    for b in tape.lock().unwrap().iter() {
        let _ = line.write(&site::frame(BINARY, b, true));
    }
    let mut from = ws::Reader::new(std::io::BufReader::new(&line), 1 << 20, false);
    from.binary = true;
    // the handshake is answered, with new keys: the rest doesn't open
    assert!(matches!(from.read(), Ok(ws::Message::Binary(b)) if b.len() == 48));
    // but for the daemon's word that it hangs up, which only who has the keys can read
    assert!(matches!(from.read(), Ok(ws::Message::Binary(b)) if b.len() == 1 + 2 + 16));
    assert!(!matches!(from.read(), Ok(ws::Message::Binary(_))));
    assert_eq!(s.calls.load(Ordering::SeqCst), calls);
}

#[test]
fn another_key_gets_nowhere() {
    let (s, p) = paired(Limits::default());
    let other = Site::new(Limits::default());
    let theirs = other.enable(json!({ "lan": true }))["key"].clone();
    assert_ne!(theirs, p.key);
    // a daemon that isn't the one: the device tells it nothing
    assert!(Client::sealed(&p.url, theirs.as_str().unwrap()).is_err());
    // what isn't a handshake at all
    let (at, path) = common::split(&p.url);
    for first in [vec![], vec![0; 48], vec![1; 47], vec![0; 60_000]] {
        let url = daepilot::remote::Url::parse(&at).unwrap();
        let line = url.dial(&path, MAX).unwrap();
        let _ = line.write(&site::frame(BINARY, &first, true));
        let mut from = ws::Reader::new(std::io::BufReader::new(&line), 1 << 20, false);
        from.binary = true;
        assert!(!matches!(from.read(), Ok(ws::Message::Binary(_))));
    }
    assert!(p.connect().is_some());
    drop(s);
}

#[test]
fn signs_of_life() {
    let limits = Limits {
        ping: Duration::from_millis(50),
        silent: Duration::from_millis(500),
        ..Limits::default()
    };
    let (_s, p) = paired(limits);
    // one that gives them stays, though it says nothing else
    let mut c = p.connect().unwrap();
    let (sealed, stop) = (c.sealed.clone().unwrap(), Arc::new(AtomicBool::new(false)));
    let (alive, done) = (sealed.clone(), stop.clone());
    let gives = std::thread::spawn(move || {
        while !done.load(Ordering::SeqCst) {
            alive.write(&ws::ping()).unwrap();
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let begun = Instant::now();
    std::thread::sleep(limits.silent * 3);
    assert_eq!(c.call("test.echo", json!(1)), Ok(json!(1)));
    stop.store(true, Ordering::SeqCst);
    gives.join().unwrap();
    // then it falls silent
    assert!(c.ended() && begun.elapsed() >= limits.silent * 4);

    // somebody in between who keeps back what the device sends can't say for it that it lives
    let holds = Arc::new(AtomicBool::new(false));
    let h = holds.clone();
    let url = between(
        &p.url,
        Arc::new(move |to, _, b| {
            if to == To::Daemon && h.load(Ordering::SeqCst) {
                return vec![(PING, vec![]), (PING, vec![])];
            }
            vec![(BINARY, b)]
        }),
    );
    let mut c = p.at(&url).connect().unwrap();
    holds.store(true, Ordering::SeqCst);
    let sealed = c.sealed.clone().unwrap();
    std::thread::spawn(move || {
        while sealed.write(&ws::ping()).is_ok() {
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    assert!(c.ended());
}

#[test]
fn who_does_not_read_is_dropped() {
    let (s, p) = paired(Limits {
        queue: 1024 * 1024,
        write: Duration::from_secs(1),
        ..Limits::default()
    });
    let mut deaf = p.connect().unwrap();
    let mut other = p.connect().unwrap();
    // returns once the daemon has given up on it
    deaf.send("test.flood", json!({}));
    let list = |s: &Site| s.app().call("daemon.status", json!({})).unwrap()["connections"].clone();
    wait_for("the drop", || {
        assert!(other.call("test.echo", json!(1)).is_ok());
        list(&s) == 2
    });
}

/// Somebody in the café takes all the places there are for who hasn't said hello.
#[test]
fn strangers_nearby_do_not_keep_out_the_tailnet() {
    let s = Site::new(Limits::default());
    *s.tailnet.lock().unwrap() = vec!["127.0.0.1".parse().unwrap()];
    *s.ips.lock().unwrap() = vec!["::1".parse().unwrap()];
    s.enable(json!({ "lan": true }));
    let p = Phone::pair(&s, 0);
    let near = s.status()["urls"][1].as_str().unwrap().to_string();
    let near = near.strip_prefix("ws://").unwrap().split('/').next();
    let near: std::net::SocketAddr = near.unwrap().parse().unwrap();
    let _held: Vec<Client> = (0..32)
        .map(|_| {
            let line = Line::new(TcpStream::connect(near).unwrap(), MAX).unwrap();
            line.unread(ws::upgrade(&line, &line, "x", "/v1/sealed", "").unwrap());
            Client::over(line, &p.key).unwrap()
        })
        .collect();
    let mut late = TcpStream::connect(near).unwrap();
    assert_eq!(std::io::Read::read(&mut late, &mut [0]).unwrap_or(0), 0);
    assert!(p.connect().is_some());
}

/// The user allowed the app again, and this time not that devices connect.
#[test]
fn a_device_of_an_app_that_may_have_none_stays_outside() {
    let (s, p) = paired(Limits::default());
    let mut c = p.connect().unwrap();
    s.home.register("one", json!(["process"]));
    assert!(c.ended() && p.connect().is_none());
    s.home.register("one", json!(["process", "remote"]));
    assert!(p.connect().is_some());
}

/// A connection that hasn't said hello when its way in is taken away.
#[test]
fn a_way_taken_away_is_gone_for_who_is_halfway_too() {
    let (s, p) = paired(Limits::default());
    let mut sealed = Client::sealed(&p.url, &p.key).unwrap();
    let (at, path) = common::split(&p.url);
    let open = daepilot::remote::Url::parse(&at).unwrap();
    let open = open.dial(&path, MAX).unwrap();
    // the same address, another way: only the other one is left
    *s.tailnet.lock().unwrap() = vec!["::1".parse().unwrap()];
    s.enable(json!({ "lan": false }));
    assert_eq!(p.hello(&mut sealed), kind("ended"));
    assert!(Client::over(open, &p.key).is_err());
}

/// The log goes back only so far: who isn't let in can't push out of it what the user may want to read.
#[test]
fn a_stranger_does_not_fill_the_log() {
    let (s, p) = paired(Limits::default());
    let mut c = Client::sealed(&p.url, &p.key).unwrap();
    let before = s.home.log().len();
    for n in 0..200 {
        let client = json!({ "name": "\u{200b}".repeat(100), "version": "" });
        let me = json!({ "protocol": 1, "device": "x", "token": "x", "client": client });
        assert_eq!(c.call("hello", me), kind("unauthorized"));
        // these take a second each
        if n % 80 == 0 {
            let pair = json!({ "code": "x", "name": "Phone" });
            assert_eq!(c.call("device.pair", pair), kind("unauthorized"));
        }
    }
    let log = s.home.log();
    let more = &log[before..];
    assert!(more.contains("not a paired device"), "{more}");
    assert!(more.len() < 4000, "{}", more.len());
}

#[test]
fn a_restart_changes_nothing_for_a_device() {
    let (mut s, p) = paired(Limits::default());
    let before = s.status();
    let mut c = p.connect().unwrap();
    s.stop();
    assert!(c.ended() && p.connect().is_none());
    s.start();
    wait_for("the way in", || p.connect().is_some());
    assert_eq!(s.status(), before);
    // off: closed, but still paired
    let mut c = p.connect().unwrap();
    s.app().call("remote.disable", json!({})).unwrap();
    assert!(c.ended() && p.connect().is_none());
    s.enable(json!({ "lan": true }));
    let p = p.at(s.status()["urls"][0].as_str().unwrap());
    assert!(p.connect().is_some());
}

/// However long the daemon's parts need for it.
#[test]
fn a_device_is_told_that_the_user_stopped_the_daemon() {
    let (mut s, p) = paired(Limits::default());
    s.stops.store(1000, Ordering::SeqCst);
    let c = p.connect().unwrap();
    let mut late = Client::sealed(&p.url, &p.key).unwrap();
    s.home.cli().call("daemon.stop", json!({})).unwrap();
    let stops = s.stops.clone();
    std::thread::scope(|scope| {
        scope.spawn(|| s.stop());
        wait_for("the slow part", || stops.load(Ordering::SeqCst) == 0);
        // one that comes meanwhile: its pairing is as good as before
        assert_eq!(p.hello(&mut late), kind("draining"));
    });
    assert_eq!(common::goodbye(c), daepilot_protocol::CLOSE_STOPPED);
}

/// So that it can tell what comes back from what doesn't.
#[test]
fn a_device_is_told_why_it_is_let_go() {
    let (s, p) = paired(Limits::default());
    let c = p.connect().unwrap();
    s.app().call("remote.disable", json!({})).unwrap();
    assert_eq!(common::goodbye(c), CLOSE_REMOTE_OFF);

    let on = s.enable(json!({ "lan": true }));
    let p = p.at(on["urls"][0].as_str().unwrap());
    let c = p.connect().unwrap();
    // the way in is another one: it comes back
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    s.enable(json!({ "port": port }));
    assert_eq!(common::goodbye(c), 1000);

    let p = p.at(s.status()["urls"][0].as_str().unwrap());
    let (c, other) = (p.connect().unwrap(), Phone::pair(&s, 0));
    let other = other.connect().unwrap();
    let mut app = s.app();
    app.call("device.remove", json!({ "id": p.id })).unwrap();
    assert_eq!(common::goodbye(c), CLOSE_REMOVED);
    // the whole app, which turns remote access off too
    s.home
        .cli()
        .call("app.remove", json!({ "app": "one" }))
        .unwrap();
    assert_eq!(common::goodbye(other), CLOSE_REMOVED);
}

/// A relay could have a device forget its pairing, or learn that it was removed.
#[test]
fn why_is_only_for_the_device() {
    let (s, p) = paired(Limits::default());
    const CLOSE: u8 = 8;
    let lie = between(
        &p.url,
        Arc::new(|to, n, b| {
            if to == To::Device && n == 2 {
                return vec![(CLOSE, CLOSE_REMOVED.to_be_bytes().into())];
            }
            vec![(BINARY, b)]
        }),
    );
    let mut c = p.at(&lie).connect().unwrap();
    assert_eq!(c.call("test.echo", json!(1)), kind("ended"));
    assert_eq!(c.why(), None);

    let c = p.connect().unwrap();
    // (what goes over the wire, past the client's own reading)
    let mut raw = c.socket.try_clone().unwrap();
    s.app()
        .call("device.remove", json!({ "id": p.id }))
        .unwrap();
    let mut got = vec![];
    let _ = std::io::Read::read_to_end(&mut raw, &mut got);
    let [.., 0x88, 2, a, b] = got[..] else {
        panic!("no close frame: {got:?}");
    };
    assert_eq!(u16::from_be_bytes([a, b]), 1000);
    drop(c);
}

// ---- a relay that isn't honest ----

/// Turns the relay on besides the private addresses, and waits until `is`.
fn with_relay(limits: Limits, f: impl Fn(Call) + Send + Sync + 'static) -> (Site, Phone) {
    let (s, p) = paired(limits);
    let url = site::relay(f);
    let on = s.enable(json!({ "relay": url, "relayToken": "let me in" }));
    assert_eq!(
        (&on["relay"]["url"], &on["lan"]),
        (&json!(url), &json!(true))
    );
    (s, p.at(on["urls"][0].as_str().unwrap()))
}

/// The daemon answers here and lets devices in over the other way.
fn fine(s: &Site, p: &Phone) {
    let begun = Instant::now();
    let mut c = p.connect().expect("in over the other way");
    assert_eq!(c.call("test.echo", json!(1)), Ok(json!(1)));
    assert!(s.app().call("daemon.status", json!({})).is_ok());
    assert!(begun.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_relay_that_floods() {
    // connections it asked for and then says nothing on
    let held = Arc::new(Mutex::new(vec![]));
    let (h, most) = (held.clone(), Arc::new(AtomicUsize::new(0)));
    let m = most.clone();
    let (s, p) = with_relay(Limits::default(), move |mut c| {
        if c.path != "/v1/host" {
            h.lock().unwrap().push(c);
            m.fetch_max(h.lock().unwrap().len(), Ordering::SeqCst);
            return;
        }
        c.greet();
        for junk in ["{", "[]", "null", r#"{"open":7}"#, r#"{"open":"../host"}"#] {
            c.send(TEXT, junk.as_bytes());
        }
        let mut n = 0;
        while c.send(TEXT, format!(r#"{{"open":"id{n}"}}"#).as_bytes()) {
            n += 1;
        }
    });
    wait_for("many", || most.load(Ordering::SeqCst) >= 32);
    fine(&s, &p);
    assert!(most.load(Ordering::SeqCst) <= 32);
    let paths: Vec<String> = held
        .lock()
        .unwrap()
        .iter()
        .map(|c| c.path.clone())
        .collect();
    assert!(
        paths.iter().all(|p| p.starts_with("/v1/accept/id")),
        "{paths:?}"
    );
    assert_eq!(s.status()["relay"]["connected"], true);
}

#[test]
fn a_relay_that_says_nothing_or_nonsense() {
    let calls = Arc::new(AtomicUsize::new(0));
    let n = calls.clone();
    let (s, p) = with_relay(Limits::default(), move |mut c| {
        assert_eq!(c.path, "/v1/host");
        match n.fetch_add(1, Ordering::SeqCst) {
            0 => {
                // ready, without having it show its key
                c.send(TEXT, br#"{"ready":true}"#);
            }
            1 => {
                c.greet();
                c.send(TEXT, &[b' '; 5000]);
            }
            2 => {
                let hello = c.greet();
                assert_eq!(hello["token"], "let me in");
                // the daemon sends nothing it isn't asked for
                let _ = c.from.read();
            }
            _ => {}
        }
        // hangs up when this goes
        c.line.shut();
    });
    // 1 + 2 s between the calls
    wait_for("the third call", || calls.load(Ordering::SeqCst) == 3);
    wait_for("ready", || s.status()["relay"]["connected"] == true);
    fine(&s, &p);
    let log = s.home.log();
    assert!(
        log.contains("it isn't a relay") && !log.contains("let me in"),
        "{log}"
    );
    // turned off, it lets go at once
    s.app().call("remote.disable", json!({})).unwrap();
    assert_eq!(s.status()["relay"], json!(null));
}

/// It opens connections, but there is no device at the other end that has the key.
#[test]
fn a_relay_that_plays_the_device() {
    let (tx, rx) = std::sync::mpsc::channel();
    let tx = Mutex::new(tx);
    let (s, p) = with_relay(Limits::default(), move |mut c| {
        if c.path == "/v1/host" {
            c.greet();
            c.send(TEXT, br#"{"open":"one"}"#);
            let _ = c.from.read();
            return;
        }
        // not sealed at all
        c.send(TEXT, br#"{"jsonrpc":"2.0","id":1,"method":"hello"}"#);
        tx.lock().unwrap().send(c.from.read().is_err()).unwrap();
    });
    assert_eq!(rx.recv_timeout(MAX), Ok(true));
    fine(&s, &p);
}

/// Paired in one network, it finds the daemon in the next one.
#[test]
fn a_device_hears_where_the_daemon_is_now() {
    let (s, p) = paired(Limits::default());
    let first = s.status()["urls"].clone();
    let mut c = Client::sealed(&p.url, &p.key).unwrap();
    assert_eq!(p.hello(&mut c).unwrap()["urls"], first);
    // an app asks for the status
    let mut app = s.app();

    // another address besides, then only that one
    let (old, new) = (s.ips.lock().unwrap()[0], "::1".parse().unwrap());
    let at = |n: usize| {
        let urls = s.status()["urls"].clone();
        (urls.as_array().unwrap().len() == n).then_some(urls)
    };
    for ips in [vec![old, new], vec![new]] {
        *s.ips.lock().unwrap() = ips.clone();
        wait_for("the new addresses", || at(ips.len()).is_some());
        let changed = c.event();
        assert_eq!(changed["method"], "remote.changed");
        assert_eq!(changed["params"], json!({ "urls": at(ips.len()) }));
    }
    assert!(
        at(1).unwrap()[0]
            .as_str()
            .unwrap()
            .starts_with("ws://[::1]:")
    );
    // nowhere: that isn't worth knowing. And back: nothing new
    for n in [0, 1] {
        *s.ips.lock().unwrap() = vec![new; n];
        wait_for("the address", || at(n).is_some());
    }

    // a relay besides: it hears of it and stays connected. One that can't be reached counts too: it may come back
    let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = format!("ws://{}", gone.local_addr().unwrap());
    drop(gone);
    let on = s.enable(json!({ "relay": relay }));
    assert_eq!(on["urls"].as_array().unwrap().len(), 2);
    assert_eq!(c.event()["params"], json!({ "urls": on["urls"] }));
    assert_eq!(c.call("test.echo", json!(1)), Ok(json!(1)));

    // taken away: it hears that before it's hung up on
    let off = s.enable(json!({ "relay": null }));
    assert_eq!(c.event()["params"], json!({ "urls": off["urls"] }));
    assert!(c.ended());
    // no app is told: nothing came before the answer to this
    app.call("test.echo", json!(1)).unwrap();
    assert!(app.events.is_empty());
}

/// The network is back: the relay is called at once, however long the wait had become.
#[test]
fn back_in_a_network_it_calls_the_relay_at_once() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let (tx, calls) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // hung up on, each of them
        while listener.accept().is_ok() && tx.send(Instant::now()).is_ok() {}
    });
    let s = Site::new(Limits::default());
    let next = || calls.recv_timeout(MAX).unwrap();
    s.enable(json!({ "relay": url }));
    // after 1, 2 and 4 s; the next one would be 8 s later
    let mut last = next();
    for _ in 0..3 {
        last = next();
    }
    let mine = std::mem::take(&mut *s.outgoing.lock().unwrap());
    std::thread::sleep(Duration::from_millis(100));
    *s.outgoing.lock().unwrap() = mine;
    let again = next();
    assert!(again - last < Duration::from_secs(4), "{:?}", again - last);
    // and the waits start small again
    let after = next() - again;
    assert!(after < Duration::from_secs(4), "{after:?}");
    // the computer slept
    let last = next();
    s.slept.fetch_add(3600, Ordering::SeqCst);
    assert!(next() - last < Duration::from_secs(3));
}

#[test]
fn a_refused_pairing_takes_a_while() {
    let (s, p) = paired(Limits::default());
    let mut c = Client::sealed(&p.url, &p.key).unwrap();
    let begun = Instant::now();
    for _ in 0..2 {
        let wrong = json!({ "code": "AAAAAAAAAAAAAAAAAAAAAA", "name": "x" });
        assert_eq!(c.call("device.pair", wrong), kind("unauthorized"));
    }
    assert!(begun.elapsed() >= Duration::from_secs(2));
    // others aren't held up, and the right code still counts
    Phone::pair(&s, 0);
}
