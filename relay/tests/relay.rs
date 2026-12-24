//! The relay as its own process: what it promises callers of any kind, and a daemon with a phone through it.

#[path = "../../daemon/tests/common/mod.rs"]
mod common;
mod running;

use common::site::{BINARY, PING, Phone, Site, TEXT, frame};
use common::{Client, kind, wait_for};
use daepilot::server::line::Transport;
use daepilot::server::{Limits, ws};
use daepilot_relay::{Options, serve};
use running::{Daemon, Raw, Running, fetch};
use serde_json::{Value, json};
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

// ---- a daemon and a phone ----

/// Turns the relay on and pairs a phone through it.
fn through(relay: &Running, s: &Site) -> Phone {
    let on = s.enable(json!({ "relay": relay.url(), "lan": false }));
    assert_eq!(
        on["relay"],
        json!({ "url": relay.url(), "connected": true })
    );
    assert_eq!(on["urls"].as_array().unwrap().len(), 1);
    let p = Phone::pair(s, 0);
    assert!(p.url.starts_with(&format!("{}/v1/to/", relay.url())));
    p
}

#[test]
fn pairing_and_working() {
    let relay = Running::new(&["--rate", "1000000000"]);
    let s = Site::new(Limits::default());
    let p = through(&relay, &s);
    let mut c = p.connect().unwrap();
    assert_eq!(c.call("test.echo", json!("안녕")), Ok(json!("안녕")));
    assert_eq!(c.call("remote.status", json!({})), kind("forbidden"));
    // a stranger may do no more than elsewhere
    let mut x = Client::sealed(&p.url, &p.key).unwrap();
    let register = s.home.register_params("two", json!([]));
    assert_eq!(x.call("app.register", register), kind("unauthorized"));

    // the largest message there is, both ways, while another device works
    let empty = json!({ "jsonrpc": "2.0", "id": 100, "method": "test.echo", "params": "" });
    let big = json!("x".repeat(ws::MESSAGE_MAX - empty.to_string().len()));
    let mut ask = empty;
    ask["params"] = big.clone();
    c.send_text(&ask.to_string());
    let mut other = p.connect().unwrap();
    for n in 0..50 {
        assert_eq!(other.call("test.echo", json!(n)), Ok(json!(n)));
    }
    assert_eq!(c.answer(100), Ok(big));

    // removed while it's connected
    let mut app = s.app();
    app.call("device.remove", json!({ "id": p.id })).unwrap();
    assert!(c.ended() && other.ended());
    assert!(p.connect().is_none());
    assert!(s.app().call("daemon.status", json!({})).is_ok());
}

#[test]
fn the_daemon_and_the_relay_come_back() {
    let relay = Running::new(&[]);
    let mut s = Site::new(Limits::default());
    let p = through(&relay, &s);

    let mut c = p.connect().unwrap();
    s.stop();
    assert!(c.ended());
    // the relay knows it's gone
    wait_for("nobody there", || {
        Raw::to(&p.url).unwrap().closed() == Some(4404)
    });
    s.start();
    wait_for("the daemon", || p.connect().is_some());

    let mut c = p.connect().unwrap();
    let at = relay.kill();
    assert!(c.ended());
    wait_for("it to notice", || s.status()["relay"]["connected"] == false);
    // the daemon does the rest of its work meanwhile
    assert_eq!(s.app().call("test.echo", json!(1)), Ok(json!(1)));
    let relay = Running::on(&at, &[]);
    wait_for("the relay", || s.status()["relay"]["connected"] == true);
    assert!(p.connect().is_some());

    // turned off, it lets go
    let mut c = p.connect().unwrap();
    s.app().call("remote.disable", json!({})).unwrap();
    assert!(c.ended());
    wait_for("nobody there", || {
        Raw::to(&p.url).unwrap().closed() == Some(4404)
    });
    drop(relay);
}

#[test]
fn a_token_for_daemons() {
    let relay = Running::new(&["--token", "let me in"]);
    let s = Site::new(Limits::default());
    for wrong in [
        json!({ "relay": relay.url() }),
        json!({ "relayToken": "or not" }),
    ] {
        let on = s.enable(wrong);
        assert_eq!(on["relay"]["connected"], false);
    }
    assert!(s.home.log().contains("it wants another token"));
    let on = s.enable(json!({ "relayToken": "let me in" }));
    assert_eq!(on["relay"]["connected"], true);
    // a device needs none
    assert!(Phone::pair(&s, 0).connect().is_some());
    assert!(!s.home.log().contains("let me in"));
}

// ---- what it promises any caller ----

#[test]
fn only_who_has_the_key_is_that_daemon() {
    let relay = Running::new(&[]);
    let (url, me, other) = (relay.url(), Daemon::new(), Daemon::new());
    let mut line = me.line(&url, me.hello()).ok().unwrap();
    // says to be `me`, without its key
    assert_eq!(other.line(&url, me.hello()).err(), Some(Some(1008)));
    for bad in [
        json!({ "v": 2, "key": me.hello()["key"] }),
        json!({ "v": 1 }),
        json!({ "v": 1, "key": "AAAA" }),
        json!([]),
    ] {
        assert_eq!(me.line(&url, bad).err(), Some(Some(1002)));
    }
    // the right one's line is still there
    let device = me.device(&url);
    let mut mine = fetch(&url, &mut line);
    assert!(device.send(b"hello"));
    assert_eq!(mine.get().unwrap(), b"hello");

    // a later line takes its place; who is connected stays
    let mut later = me.line(&url, me.hello()).ok().unwrap();
    assert_eq!(line.closed(), Some(1000));
    assert!(mine.send(b"still"));
    let mut device = device;
    assert_eq!(device.get().unwrap(), b"still");
    let mut next = me.device(&url);
    let there = fetch(&url, &mut later);
    assert!(there.send(b"x"));
    assert_eq!(next.get().unwrap(), b"x");
    // a daemon that talks out of turn
    later.say("{}");
    assert_eq!(later.closed(), Some(1003));
}

#[test]
fn messages_go_through_as_they_are() {
    let relay = Running::new(&[]);
    let (url, me) = (relay.url(), Daemon::new());
    let mut line = me.line(&url, me.hello()).ok().unwrap();
    let pair = |line: &mut Raw| {
        let device = me.device(&url);
        // sent before the daemon is there
        assert!(device.send(&[0]));
        (device, fetch(&url, line))
    };
    let (mut device, mut daemon) = pair(&mut line);
    assert_eq!(daemon.get(), Some(vec![0]));
    for n in [0, 1, 125, 126, 48_000, 65535] {
        let data: Vec<u8> = (0..n).map(|i| i as u8).collect();
        assert!(device.send(&data) && daemon.send(&data));
        assert_eq!(
            (device.get().as_ref(), daemon.get().as_ref()),
            (Some(&data), Some(&data))
        );
    }
    // a closed end closes the other, with its code
    let close = |to: &Raw, code: u16| {
        let f = common::site::frame(common::site::CLOSE, &code.to_be_bytes(), true);
        to.line.write(&f).unwrap();
    };
    close(&daemon, 1008);
    assert_eq!(device.closed(), Some(1008));
    let (device, mut daemon) = pair(&mut line);
    close(&device, 4000);
    assert_eq!(daemon.closed(), Some(4000));
    let (device, mut daemon) = pair(&mut line);
    device.line.shut();
    assert_eq!(daemon.closed(), Some(1001));
    // larger than Noise has, or text
    let (device, mut daemon) = pair(&mut line);
    device.send(&[0; 65536]);
    assert_eq!(daemon.closed(), Some(1009));
    let (device, mut daemon) = pair(&mut line);
    device.say("x");
    assert_eq!(daemon.closed(), Some(1003));
}

#[test]
fn an_id_works_once() {
    let relay = Running::new(&[]);
    let (url, me) = (relay.url(), Daemon::new());
    let mut line = me.line(&url, me.hello()).ok().unwrap();
    assert_eq!(Daemon::new().device(&url).closed(), Some(4404));
    let nobody = format!("{url}/v1/to/nobody");
    assert_eq!(Raw::to(&nobody).unwrap().closed(), Some(4404));

    let mut device = me.device(&url);
    let id = line.hear().unwrap()["open"].as_str().unwrap().to_string();
    let accept = format!("{url}/v1/accept/{id}");
    let daemon = Raw::to(&accept).unwrap();
    assert!(daemon.send(b"1"));
    assert_eq!(device.get().unwrap(), b"1");
    assert_eq!(Raw::to(&accept).unwrap().closed(), Some(4404));

    // the daemon doesn't take it
    let begun = Instant::now();
    let mut device = me.device(&url);
    let id = line.hear().unwrap()["open"].as_str().unwrap().to_string();
    assert_eq!(device.closed(), Some(4408));
    let took = begun.elapsed();
    assert!(
        took >= Duration::from_secs(9) && took < Duration::from_secs(13),
        "{took:?}"
    );
    let late = Raw::to(&format!("{url}/v1/accept/{id}")).unwrap().closed();
    assert_eq!(late, Some(4404));
}

#[test]
fn it_has_limits() {
    let relay = Running::new(&["--hosts", "2", "--devices", "2", "--address", "9"]);
    let url = relay.url();
    let all: Vec<Daemon> = (0..3).map(|_| Daemon::new()).collect();
    let mut line = all[0].line(&url, all[0].hello()).ok().unwrap();
    let second = all[1].line(&url, all[1].hello()).ok().unwrap();
    assert_eq!(all[2].line(&url, all[2].hello()).err(), Some(Some(4429)));
    // one that is there may come again
    let again = all[1].line(&url, all[1].hello()).ok().unwrap();
    drop(second);

    // devices of one daemon; a place is free again once one leaves
    let mut pairs = vec![];
    for _ in 0..2 {
        let device = all[0].device(&url);
        pairs.push((device, fetch(&url, &mut line)));
    }
    assert_eq!(all[0].device(&url).closed(), Some(4429));
    let (device, mut daemon) = pairs.pop().unwrap();
    device.line.shut();
    daemon.closed();
    drop((device, daemon));
    wait_for("a free place", || {
        let mut device = all[0].device(&url);
        let there = line_or_none(&url, &mut line);
        let ok = there.as_ref().is_some_and(|t| t.send(b"x"));
        ok && device.get().is_some()
    });

    // connections of one address: 2 lines, a pair, and up to 5 more
    let mut more = vec![];
    wait_for("the last place", || {
        let one = Raw::to(&format!("{url}/v1/host"));
        let full = one.is_err();
        more.extend(one);
        full
    });
    assert!(more.len() <= 5, "{}", more.len());
    drop((more, again));
    wait_for("places", || all[2].line(&url, all[2].hello()).is_ok());
}

/// The daemon's end of the device that was just called for, if it was.
fn line_or_none(url: &str, line: &mut Raw) -> Option<Raw> {
    line.line
        .until(Some(Instant::now() + Duration::from_millis(500)));
    let open = line.hear();
    line.line.until(None);
    let id = open?["open"].as_str()?.to_string();
    Raw::to(&format!("{url}/v1/accept/{id}")).ok()
}

#[test]
fn who_waits_too_long_or_in_too_great_a_number() {
    let relay = Running::new(&["--waiting", "20"]);
    let begun = Instant::now();
    // they say nothing: half without a handshake, half after it
    let mut half: Vec<TcpStream> = (0..10)
        .map(|_| TcpStream::connect(&relay.at).unwrap())
        .collect();
    let mut open: Vec<Raw> = (0..10)
        .map(|_| Raw::to(&format!("{}/v1/host", relay.url())).unwrap())
        .collect();
    // the next one is hung up on
    wait_for("too many", || health(&relay).is_none());
    for s in &mut half {
        assert_eq!(s.read(&mut [0; 10]).unwrap_or(0), 0);
    }
    for s in &mut open {
        assert_eq!(s.closed(), Some(1008));
    }
    let took = begun.elapsed();
    assert!(
        took >= Duration::from_secs(9) && took < Duration::from_secs(20),
        "{took:?}"
    );
    wait_for("room again", || health(&relay).is_some());
}

/// Those that say nothing count for their address from the start: one address can't use up what is there for all.
#[test]
fn one_address_holds_only_its_places() {
    let relay = Running::new(&["--waiting", "20", "--address", "5"]);
    let all: Vec<TcpStream> = (0..20)
        .map(|_| TcpStream::connect(&relay.at).unwrap())
        .collect();
    let begun = Instant::now();
    let held = all.iter().filter(|s| {
        s.set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        // hung up on: the end, or an error that isn't "nothing yet"
        let got = (&**s).read(&mut [0; 1]);
        got.is_err_and(|e| matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut))
    });
    assert_eq!(held.count(), 5);
    // not because they waited too long
    assert!(begun.elapsed() < Duration::from_secs(9));
    drop(all);
    wait_for("room again", || health(&relay).is_some());
}

fn health(relay: &Running) -> Option<String> {
    let mut s = TcpStream::connect(&relay.at).ok()?;
    s.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n")
        .ok()?;
    let mut got = String::new();
    s.read_to_string(&mut got).ok()?;
    (!got.is_empty()).then_some(got)
}

#[test]
fn health_and_other_paths() {
    let relay = Running::new(&[]);
    let got = health(&relay).unwrap();
    assert!(
        got.starts_with("HTTP/1.1 200 OK") && got.ends_with("\r\n\r\nok\n"),
        "{got}"
    );
    let e = Raw::to(&format!("{}/v1", relay.url())).err().unwrap();
    assert!(e.to_string().contains("404"), "{e}");
    // no end of a head
    let mut s = TcpStream::connect(&relay.at).unwrap();
    let much = [b'a'; 20_000];
    let _ = s.write_all(&much);
    assert_eq!(s.read(&mut [0; 10]).unwrap_or(0), 0);
}

#[test]
fn only_so_much_in_a_second_and_not_for_nobody() {
    let relay = Running::new(&["--rate", "100000", "--idle", "2"]);
    let (url, me) = (relay.url(), Daemon::new());
    let mut line = me.line(&url, me.hello()).ok().unwrap();
    let mut device = me.device(&url);
    let daemon = fetch(&url, &mut line);
    let begun = Instant::now();
    let sends = std::thread::spawn(move || {
        for _ in 0..10 {
            assert!(daemon.send(&[0; 50_000]));
        }
        daemon
    });
    for _ in 0..10 {
        assert_eq!(device.get().unwrap().len(), 50_000);
    }
    // 500 KB, one second's worth at once
    let took = begun.elapsed();
    assert!(took >= Duration::from_millis(3900), "{took:?}");
    let _daemon = sends.join().unwrap();
    let begun = Instant::now();
    assert_eq!(device.closed(), Some(1008));
    assert!(begun.elapsed() >= Duration::from_millis(1500));
    // the daemon's line is no device: it stays
    assert!(me.device(&url).send(b"x") && line.hear().is_some());
}

/// Answering pings costs the relay as much as passing on messages does.
#[test]
fn small_frames_count_too() {
    let relay = Running::new(&["--rate", "20000"]);
    let (url, me) = (relay.url(), Daemon::new());
    let mut line = me.line(&url, me.hello()).ok().unwrap();
    let device = me.device(&url);
    let mut daemon = fetch(&url, &mut line);
    // three seconds' worth, of which one goes at once
    let begun = Instant::now();
    for _ in 0..600 {
        device.line.write(&frame(PING, &[0; 100], true)).unwrap();
    }
    assert!(device.send(b"x") && daemon.get().is_some());
    let took = begun.elapsed();
    assert!(took >= Duration::from_millis(1900), "{took:?}");
    // a daemon's line has no more than a device
    let begun = Instant::now();
    for _ in 0..600 {
        line.line.write(&frame(PING, &[0; 100], true)).unwrap();
    }
    line.from.binary = false;
    for _ in 0..600 {
        while line.from.read().unwrap() != ws::Message::Pong {}
    }
    let took = begun.elapsed();
    assert!(took >= Duration::from_millis(1900), "{took:?}");
}

/// Behind a proxy it's the caller that counts, not the proxy, and not who the caller says to be.
#[test]
fn addresses_behind_a_proxy() {
    let codes = |relay: &Running, from: &[&str]| {
        let all: Vec<Option<u16>> = from
            .iter()
            .map(|from| {
                let tcp = TcpStream::connect(&relay.at).unwrap();
                let line = daepilot::server::line::Line::new(tcp, common::MAX).unwrap();
                let more = format!("X-Forwarded-For: {from}\r\n");
                let path = format!("/v1/to/{}", "A".repeat(43));
                let rest = ws::upgrade(&line, &line, "x", &path, &more).unwrap();
                line.unread(rest);
                let mut from = ws::Reader::new(std::io::BufReader::new(&line), 1000, false);
                while from.read().is_ok_and(|m| m != ws::Message::Close) {}
                from.closed
            })
            .collect();
        all
    };
    // each holds a place only until it's closed: one that stays, first
    let relay = Running::new(&["--address", "1", "--proxy"]);
    let stays = counted(&relay, "9.9.9.9, 1.1.1.1");
    let got = codes(
        &relay,
        &["1.1.1.1", "9.9.9.9", "2.2.2.2, 1.1.1.1", "2001:db8::1"],
    );
    assert_eq!(got, [Some(4429), Some(4404), Some(4429), Some(4404)]);
    drop(stays);
    let stays = counted(&relay, "2001:db8::1");
    // a home's network is a /56
    let got = codes(&relay, &["2001:db8:0:ff::2", "2001:db8:0:100::1"]);
    assert_eq!(got, [Some(4429), Some(4404)]);
    drop(stays);
    // not behind one, nobody is believed
    let relay = Running::new(&["--address", "1"]);
    let _stays = held(&relay, "1.1.1.1");
    let mut s = TcpStream::connect(&relay.at).unwrap();
    let _ = s.write_all(b"GET /healthz HTTP/1.1\r\nX-Forwarded-For: 2.2.2.2\r\n\r\n");
    assert_eq!(s.read(&mut [0; 1]).unwrap_or(0), 0);
}

/// A connection that says nothing for now.
fn held(relay: &Running, from: &str) -> TcpStream {
    let s = TcpStream::connect(&relay.at).unwrap();
    let more = format!("X-Forwarded-For: {from}\r\n");
    s.set_read_timeout(Some(common::MAX)).unwrap();
    ws::upgrade(&s, &s, "x", "/v1/host", &more).unwrap();
    s
}

/// `held`, once the relay has counted it: behind a proxy that is after the handshake, and before it answers a hello.
fn counted(relay: &Running, from: &str) -> TcpStream {
    let mut s = held(relay, from);
    let hello = Daemon::new().hello().to_string();
    s.write_all(&frame(TEXT, hello.as_bytes(), true)).unwrap();
    let mut first = [0];
    s.read_exact(&mut first).unwrap();
    assert_eq!(first, [0x80 | BINARY]);
    s
}

#[test]
fn it_says_goodbye() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let (at, done) = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let stop = async {
            let _ = stopped.await;
        };
        (
            at,
            tokio::spawn(serve(listener, Options::default(), None, stop)),
        )
    });
    let (url, me) = (format!("ws://{at}"), Daemon::new());
    let mut line = me.line(&url, me.hello()).ok().unwrap();
    let mut device = me.device(&url);
    let mut daemon = fetch(&url, &mut line);
    assert!(device.send(b"x") && daemon.get().is_some());
    let mut waits = me.device(&url);
    line.hear().unwrap();
    let begun = Instant::now();
    stop.send(()).unwrap();
    for c in [&mut line, &mut device, &mut daemon, &mut waits] {
        assert_eq!(c.closed(), Some(1001));
    }
    drop((line, device, daemon, waits));
    rt.block_on(done).unwrap();
    assert!(begun.elapsed() < Duration::from_secs(4));
    assert!(TcpStream::connect(at).is_err());
}

/// systemd and Docker end it with SIGTERM, and a shell or systemd starts it with fewer files than it may have.
#[cfg(unix)]
#[test]
fn started_and_ended_as_a_service() {
    let line = r#"ulimit -Sn 64 && exec "$0" --listen 127.0.0.1:0"#;
    let mut sh = std::process::Command::new("/bin/sh");
    let relay = Running::by(sh.args(["-c", line, env!("CARGO_BIN_EXE_daepilot-relay")]));
    let _many: Vec<TcpStream> = (0..100).map(|_| held(&relay, "x")).collect();
    let me = Daemon::new();
    let mut line = me.line(&relay.url(), me.hello()).ok().unwrap();
    let begun = Instant::now();
    assert_eq!(relay.end(), Some(0));
    assert_eq!(line.closed(), Some(1001));
    assert!(begun.elapsed() < Duration::from_secs(8));
}

/// Even when the relay mixes them up.
#[test]
fn a_device_reaches_only_its_own_daemon() {
    let relay = Running::new(&[]);
    let (a, b) = (Site::new(Limits::default()), Site::new(Limits::default()));
    let (p, q) = (through(&relay, &a), through(&relay, &b));
    assert_ne!(p.url, q.url);
    // the way to one with the key of the other
    let mixed = p.at(&q.url);
    assert!(Client::sealed(&mixed.url, &mixed.key).is_err());
    let mut c = p.connect().unwrap();
    c.call("test.echo", Value::Null).unwrap();
    assert_eq!(
        (
            a.calls.load(Ordering::SeqCst),
            b.calls.load(Ordering::SeqCst)
        ),
        (1, 0)
    );
}

/// Who has a computer's id can't take all the places for its devices from one address.
#[test]
fn one_address_gets_some_of_a_computers_places() {
    let connect = |relay: &Running, me: &Daemon, from: &str| {
        let tcp = TcpStream::connect(&relay.at).unwrap();
        let line =
            std::sync::Arc::new(daepilot::server::line::Line::new(tcp, common::MAX).unwrap());
        let more = match from {
            "" => String::new(),
            from => format!("X-Forwarded-For: {from}\r\n"),
        };
        let path = format!("/v1/to/{}", me.host);
        let rest = ws::upgrade(&*line, &*line, "x", &path, &more).unwrap();
        line.unread(rest);
        let reads = daepilot::server::line::Reads(line.clone());
        let mut from = ws::Reader::new(std::io::BufReader::new(reads), 1000, false);
        from.binary = true;
        Raw { line, from }
    };
    let relay = Running::new(&["--proxy", "--share", "2", "--devices", "4"]);
    let (url, me, other) = (relay.url(), Daemon::new(), Daemon::new());
    let mut line = me.line(&url, me.hello()).ok().unwrap();
    let mut line2 = other.line(&url, other.hello()).ok().unwrap();
    let mut pairs = vec![];
    for _ in 0..2 {
        let device = connect(&relay, &me, "1.1.1.1");
        pairs.push((device, fetch(&url, &mut line)));
    }
    assert_eq!(connect(&relay, &me, "1.1.1.1").closed(), Some(4429));
    // somewhere else, or to another computer
    let device = connect(&relay, &me, "2.2.2.2");
    let there = fetch(&url, &mut line);
    let _elsewhere = connect(&relay, &other, "1.1.1.1");
    let _there = fetch(&url, &mut line2);
    // the place is given back
    let (gone, mut end) = pairs.pop().unwrap();
    gone.line.shut();
    end.closed();
    drop((gone, end));
    wait_for("a place", || {
        let _one = connect(&relay, &me, "1.1.1.1");
        line_or_none(&url, &mut line).is_some()
    });
    drop((pairs, device, there));

    // a proxy that doesn't say who calls: all have the same address, which says nothing
    let me = Daemon::new();
    let mut line = me.line(&url, me.hello()).ok().unwrap();
    let mut all = vec![];
    for _ in 0..4 {
        let device = connect(&relay, &me, "");
        all.push((device, fetch(&url, &mut line)));
    }
    assert_eq!(connect(&relay, &me, "").closed(), Some(4429));
}

/// The computer is in another network: its devices are told, instead of waiting for a dead connection.
#[test]
fn the_daemon_calls_from_another_address() {
    let relay = Running::new(&[]);
    let s = Site::new(Limits::default());
    let p = through(&relay, &s);
    let mut c = p.connect().unwrap();
    let renewed = |n: usize| s.home.log().matches("the relay is connected").count() == n;
    assert!(renewed(1));
    // asleep for a while: a new line, and who is still connected stays
    s.slept.fetch_add(60, Ordering::SeqCst);
    wait_for("a new line", || renewed(2));
    assert_eq!(c.call("test.echo", json!(1)), Ok(json!(1)));

    let begun = Instant::now();
    *s.outgoing.lock().unwrap() = vec!["10.9.9.9".parse().unwrap()];
    assert!(c.ended());
    assert!(
        begun.elapsed() < Duration::from_secs(10),
        "{:?}",
        begun.elapsed()
    );
    wait_for("the way in", || p.connect().is_some());
    // told once: the next line leaves the devices alone
    let mut c = p.connect().unwrap();
    s.slept.fetch_add(60, Ordering::SeqCst);
    wait_for("a new line", || renewed(4));
    assert_eq!(c.call("test.echo", json!(1)), Ok(json!(1)));
}
