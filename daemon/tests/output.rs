//! A process that writes faster than a client reads, through the real server.

mod common;

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use common::{Client, Home};
use daepilot::module::{Consent, Question};
use daepilot::server::{Daemon, Limits, Options, serve};
use serde_json::{Value, json};
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

const CHILD: &str = "DAEPILOT_TEST_FLOOD";
const LEAVES: &str = "DAEPILOT_TEST_LEAVES";
const LINES: usize = 3_000_000; // 9 bytes each: many times what may wait for a connection here

struct Yes;
impl Consent for Yes {
    fn ask(&self, _: &Question, _: &dyn Fn() -> bool) -> bool {
        true
    }
}

fn start() -> (Daemon, Home) {
    start_with(Duration::from_secs(2))
}

/// `write`: how long a connection may read nothing.
fn start_with(write: Duration) -> (Daemon, Home) {
    let home = Home::new();
    let limits = Limits {
        write,
        queue: 8 * 1024 * 1024,
        ..Limits::default()
    };
    let options = Options {
        consent: Arc::new(Yes),
        modules: Box::new(daepilot::wiring::modules),
        limits,
    };
    (serve(&home.0, options).unwrap(), home)
}

/// Not a test: what the started process runs.
#[test]
fn flood() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let mut out = std::io::BufWriter::with_capacity(1 << 16, std::io::stdout());
    (0..LINES).for_each(|i| out.write_all(format!("{i:08}\n").as_bytes()).unwrap());
    out.flush().unwrap();
    std::process::exit(7);
}

fn start_flood(c: &mut Client) {
    let exe = std::env::current_exe().unwrap();
    let command = json!([exe, "--exact", "flood", "--nocapture"]);
    let params = json!({ "name": "flood", "command": command, "env": { CHILD: "1" } });
    c.call("process.start", params).unwrap();
}

/// Reads to the exit, without keeping it all: how many of the lines came, every one in its place.
fn read_flood(c: &mut Client, mut each: impl FnMut(&mut Client, &Value)) -> usize {
    let (mut next, mut rest, mut line) = (None::<u64>, vec![], 0);
    loop {
        let e = c.event();
        each(c, &e);
        if e["method"] == "process.exit" {
            assert_eq!(e["params"]["code"], 7);
            return line;
        }
        if e["method"] != "process.output" || e["params"]["stream"] != 0 {
            continue;
        }
        let at = e["params"]["at"].as_u64().unwrap();
        let data = B64.decode(e["params"]["b64"].as_str().unwrap()).unwrap();
        assert_eq!(*next.get_or_insert(at), at, "a gap");
        next = Some(at + data.len() as u64);
        rest.extend(data);
        let whole = rest.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        for l in rest[..whole].split(|b| *b == b'\n') {
            if l == format!("{line:08}").as_bytes() {
                line += 1;
            }
        }
        rest.drain(..whole);
    }
}

#[test]
fn a_flood_arrives_whole_and_the_connection_goes_on() {
    let (_daemon, home) = start();
    let mut c = home.app("one", json!(["process"]));
    start_flood(&mut c);
    // busy with something else: far more than may wait for it is written meanwhile
    std::thread::sleep(Duration::from_millis(1500));
    let (mut answers, mut asked) = (0, c.send("daemon.status", json!({})));
    let lines = read_flood(&mut c, |c, e| {
        if e["id"] == asked {
            assert!(e["result"].is_object());
            answers += 1;
            asked = c.send("daemon.status", json!({}));
        }
    });
    assert_eq!(lines, LINES);
    assert!(answers > 2, "{answers}");
}

#[test]
fn who_does_not_read_is_dropped_and_the_other_goes_on() {
    let (_daemon, home) = start();
    let token = home.register("one", json!(["process"]));
    let connect = || {
        let mut c = home.connect();
        c.hello("one", &token).unwrap();
        c
    };
    let (mut deaf, mut other) = (connect(), connect());
    start_flood(&mut deaf);
    let open: Value = json!({ "name": "flood", "from": [0, 0] });
    other.call("process.open", open).unwrap();
    let (mut last, mut longest) = (Instant::now(), Duration::ZERO);
    let lines = read_flood(&mut other, |_, _| {
        longest = longest.max(last.elapsed());
        last = Instant::now();
    });
    assert_eq!(lines, LINES);
    assert!(longest < Duration::from_secs(5), "{longest:?}");
    // it may read nothing for 2 s, and the other can have it all before that
    let until = Instant::now() + Duration::from_secs(20);
    while other.call("daemon.status", json!({})).unwrap()["connections"] != 1 {
        assert!(Instant::now() < until, "it is still connected");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn who_reads_slowly_misses_some_and_the_other_gets_it_all() {
    let (_daemon, home) = start_with(Duration::from_secs(600));
    let token = home.register("one", json!(["process"]));
    let connect = || {
        let mut c = home.connect();
        c.hello("one", &token).unwrap();
        c
    };
    let (mut slow, mut other) = (connect(), connect());
    start_flood(&mut slow);
    let open: Value = json!({ "name": "flood", "from": [0, 0] });
    other.call("process.open", open).unwrap();
    // the slow one reads nothing until the other has its exit
    assert_eq!(read_flood(&mut other, |_, _| {}), LINES);
    let (mut next, mut jumps, mut last) = (0, 0, vec![]);
    loop {
        let e = slow.event();
        if e["method"] == "process.exit" {
            assert_eq!(e["params"]["code"], 7);
            break;
        }
        if e["method"] != "process.output" || e["params"]["stream"] != 0 {
            continue;
        }
        let at = e["params"]["at"].as_u64().unwrap();
        assert!(at >= next, "an overlap");
        jumps += usize::from(at > next);
        last = B64.decode(e["params"]["b64"].as_str().unwrap()).unwrap();
        next = at + last.len() as u64;
    }
    assert_eq!(jumps, 1);
    assert!(last.ends_with(format!("{:08}\n", LINES - 1).as_bytes()));
}

const EVENTS: usize = 600; // 64 KB each: many times what may wait for a connection here

/// Not a test: what the installed extension runs.
#[test]
fn events() {
    let Ok(url) = std::env::var("DAEPILOT_URL") else {
        return;
    };
    let port = url.split(&[':', '/'][..]).nth(4).unwrap().parse().unwrap();
    let mut c = Client::to(port, "").unwrap();
    let token = std::env::var("DAEPILOT_TOKEN").unwrap();
    let hello = json!({ "protocol": 1, "extension": "x", "token": token });
    c.call("hello", hello).unwrap();
    let fill = "x".repeat(64 * 1024);
    for i in 0..EVENTS {
        let params = json!({ "event": "e", "params": { "i": i, "fill": fill } });
        c.call("extension.emit", params).unwrap();
    }
    // until the daemon ends it
    std::thread::sleep(Duration::from_secs(60));
}

#[test]
fn an_extension_that_emits_fast_loses_nothing() {
    let (daemon, home) = start();
    let mut c = home.app("one", json!(["extension"]));
    let dir = home.0.join("source");
    std::fs::create_dir_all(&dir).unwrap();
    let exe = std::env::current_exe().unwrap();
    let m = json!({ "name": "x", "version": "1", "command": [exe, "--exact", "events", "--nocapture"] });
    std::fs::write(dir.join("daepilot.json"), m.to_string()).unwrap();
    c.call("extension.install", json!({ "path": dir })).unwrap();
    c.call("extension.start", json!({ "name": "x" })).unwrap();
    // busy with something else, for less than the daemon gives it
    std::thread::sleep(Duration::from_millis(1500));
    let mut next = 0;
    while next < EVENTS {
        let e = c.event();
        if e["method"] == "extension.event" {
            assert_eq!(e["params"]["params"]["i"], next);
            next += 1;
        }
    }
    // the extension runs in the home, which can't go before it
    drop(daemon);
}

/// Not a test: ends soon and leaves something behind.
#[test]
fn leaves() {
    let Ok(what) = std::env::var(LEAVES) else {
        return;
    };
    if what == "first" {
        let mut left = std::process::Command::new(std::env::current_exe().unwrap());
        left.args(["--exact", "leaves"]).env(LEAVES, "left");
        left.spawn().unwrap();
        std::thread::sleep(Duration::from_millis(500));
        std::process::exit(0);
    }
    std::thread::sleep(Duration::from_secs(20));
}

/// Nothing counts as running any more, but whoever stopped it doesn't know yet.
#[test]
fn an_update_waits_until_a_stop_is_answered() {
    let (daemon, home) = start();
    let mut c = home.app("one", json!(["process"]));
    let exe = std::env::current_exe().unwrap();
    let command = json!([exe, "--exact", "leaves", "--nocapture"]);
    let params = json!({ "name": "a", "command": command, "env": { LEAVES: "first" } });
    c.call("process.start", params).unwrap();
    let mut cli = home.cli();
    cli.call("daemon.stop", json!({ "restart": true })).unwrap();
    // (what is left holds its output open: it counts for 2 s more)
    let stop = json!({ "name": "a", "waitMs": 4000 });
    let stopped = c.call("process.stop", stop).unwrap();
    assert_eq!(stopped["process"]["treeGone"], true);
    daemon.wait();
}
