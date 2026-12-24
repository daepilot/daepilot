//! The server in this process, with parts made for the test.

mod common;

use common::{Client, Home, MAX, kind, wait_for};
use daepilot::module::*;
use daepilot::server::{Daemon, Limits, Modules, Options, files, serve};
use daepilot_protocol::{ErrorKind, Failure, Grant};
use serde_json::{Value, json};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Says yes to everything, or waits until nobody waits for it.
#[derive(Default)]
struct Yes {
    asked: Mutex<Vec<String>>,
    silent: AtomicBool,
    /// says no instead
    no: AtomicBool,
}

impl Consent for Yes {
    fn ask(&self, q: &Question, still: &dyn Fn() -> bool) -> bool {
        self.asked
            .lock()
            .unwrap()
            .push(format!("{}: {}", q.app, q.text));
        while self.silent.load(Ordering::SeqCst) {
            if !still() {
                self.asked.lock().unwrap().push("left".into());
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        !self.no.load(Ordering::SeqCst)
    }
}

struct Fake {
    ctx: Ctx,
    busy: AtomicUsize,
    seen: Mutex<Vec<String>>,
    go: AtomicBool,
}

impl Fake {
    fn saw(&self, what: String) {
        self.seen.lock().unwrap().push(what);
    }
    fn has_seen(&self, what: &str) -> bool {
        self.seen.lock().unwrap().iter().any(|s| s == what)
    }
}

impl Module for Fake {
    fn methods(&self) -> &'static [Method] {
        &[
            ("process.start", Some(Grant::Process)),
            ("fake.echo", None),
            ("fake.conn", None),
            ("fake.wait", None),
            ("extension.call", None),
            ("fake.events", None),
            ("fake.back", None),
            ("fake.panic", None),
            ("fake.large", None),
            ("fake.flood", None),
            ("fake.replay", None),
        ]
    }
    fn slow(&self, method: &str) -> bool {
        matches!(
            method,
            "fake.wait" | "extension.call" | "fake.back" | "fake.flood"
        )
    }
    fn call(&self, who: &Caller, method: &str, params: Value) -> Result<Value, Failure> {
        let out = &self.ctx.out;
        match method {
            "process.start" => {
                self.busy.fetch_add(1, Ordering::SeqCst);
                Ok(json!({}))
            }
            "fake.echo" | "fake.replay" => Ok(params),
            "fake.conn" => Ok(json!(who.conn)),
            "fake.wait" | "extension.call" => {
                self.saw("waits".into());
                wait_for("go", || self.go.load(Ordering::SeqCst));
                Ok(json!("waited"))
            }
            "fake.events" => {
                assert!(out.to_conn(who.conn, "one", json!(1)));
                let n = out.to_app(&who.app, Some(Grant::Process), "two", json!(2));
                Ok(json!(n))
            }
            "fake.back" => out.request(who.conn, "ask", params, Duration::from_millis(300)),
            "fake.panic" => panic!("as expected in this test"),
            "fake.large" => Ok(json!("x".repeat(17 * 1024 * 1024))),
            "fake.flood" => {
                let text = "x".repeat(10_000);
                let sent = (0..100_000).take_while(|_| out.to_conn(who.conn, "flood", json!(text)));
                Ok(json!(sent.count()))
            }
            _ => Err(Failure::internal(method)),
        }
    }
    fn answered(&self, who: &Caller, method: &str, result: &Value) {
        self.saw(format!("answered {method}"));
        if method == "fake.replay" {
            // 22 MB, as the output of a process that is opened again
            let text = "x".repeat(88 * 1024);
            for n in 0..result["frames"].as_u64().unwrap() {
                assert!(
                    self.ctx
                        .out
                        .to_conn(who.conn, "output", json!({ "n": n, "text": text }))
                );
            }
        }
    }
    fn came(&self, who: &Caller) {
        self.saw(format!("came {} {:?}", who.app, who.kind));
        self.ctx.out.to_conn(who.conn, "welcome", json!({}));
    }
    fn gone(&self, who: &Caller) {
        self.saw(format!(
            "gone {} {}",
            who.app,
            self.ctx.out.connections(&who.app)
        ));
    }
    fn removed(&self, app: &str) {
        self.saw(format!("removed {app}"));
    }
    fn busy(&self) -> usize {
        self.busy.load(Ordering::SeqCst)
    }
    fn stop(&self) {
        let there = self.ctx.out.connections("ext:x") > 0;
        self.saw(if there { "stop with x" } else { "stop" }.into());
    }
}

/// A device "phone" of the app "one", an extension "x"; the token is always "good".
struct Gates;

impl DeviceGate for Gates {
    fn hello(&self, device: &str, token: &str) -> Option<Who> {
        let grants = vec![Grant::Run, Grant::Process, Grant::Remote];
        (device == "phone" && token == "good").then(|| Who {
            app: "one".into(),
            kind: Kind::Device(device.into()),
            grants,
        })
    }
    fn off(&self) -> bool {
        false
    }
    fn urls(&self, _: u64) -> Vec<String> {
        vec!["ws://there".into()]
    }
    fn pair(&self, code: &str, name: &str) -> Result<Value, Failure> {
        if code != "good" {
            return Err(Failure::new(ErrorKind::NotFound, "the code is unknown"));
        }
        Ok(json!({ "device": "phone", "token": "good", "name": name }))
    }
}

impl ExtensionGate for Gates {
    fn hello(&self, name: &str, token: &str) -> Option<Who> {
        let who = || Who {
            app: format!("ext:{name}"),
            kind: Kind::Extension(name.into()),
            grants: vec![Grant::Run],
        };
        (token == "good").then(who)
    }
}

struct Test {
    daemon: Option<Daemon>,
    fake: Arc<Fake>,
    consent: Arc<Yes>,
    /// connections to it come from the network, as far as the server knows
    network: u16,
    url: String,
    home: Home,
}

fn start(limits: Limits) -> Test {
    let home = Home::new();
    let consent = Arc::new(Yes::default());
    let network = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = network.local_addr().unwrap().port();
    let made = Arc::new(Mutex::new(None));
    let url = Arc::new(Mutex::new(String::new()));
    let (m, u) = (made.clone(), url.clone());
    let modules = Box::new(move |ctx: Ctx, accept: Accept| {
        let fake = Arc::new(Fake {
            ctx,
            busy: AtomicUsize::new(0),
            seen: Mutex::default(),
            go: AtomicBool::new(false),
        });
        *m.lock().unwrap() = Some(fake.clone());
        std::thread::spawn(move || {
            for s in network.incoming().flatten() {
                accept(Way::Private, daepilot::server::plain(s));
            }
        });
        Modules {
            all: vec![fake],
            extensions: Some(Arc::new(Gates)),
            devices: Some(Arc::new(Gates)),
            started: vec![Box::new(move |url| *u.lock().unwrap() = url.into())],
        }
    });
    let daemon = serve(
        &home.0,
        Options {
            consent: consent.clone(),
            modules,
            limits,
        },
    )
    .unwrap();
    let fake = made.lock().unwrap().take().unwrap();
    let url = url.lock().unwrap().clone();
    Test {
        daemon: Some(daemon),
        fake,
        consent,
        network: port,
        url,
        home,
    }
}

impl Drop for Test {
    fn drop(&mut self) {
        // before its home goes
        self.daemon.take();
    }
}

#[test]
fn an_answer_comes_before_the_events_of_its_call() {
    let t = start(Limits::default());
    assert_eq!(t.url, format!("ws://127.0.0.1:{}/v1", t.home.port()));
    let mut c = t.home.app("one", json!(["process"]));
    let mut other = t.home.app("two", json!(["process"]));
    let id = c.send("fake.events", json!({}));
    assert_eq!(c.read().unwrap()["method"], "welcome");
    let answer = c.read().unwrap();
    assert_eq!((&answer["id"], &answer["result"]), (&json!(id), &json!(1)));
    assert_eq!(c.read().unwrap()["method"], "one");
    assert_eq!(c.read().unwrap()["method"], "two");
    // the other app got nothing of it
    assert_eq!(other.call("fake.echo", json!(7)), Ok(json!(7)));
    assert_eq!(other.events.len(), 1);
    assert_eq!(other.event()["method"], "welcome");
}

#[test]
fn what_follows_an_answer_comes_after_it_and_before_the_next() {
    let t = start(Limits::default());
    let mut c = t.home.app("one", json!([]));
    let first = c.send("fake.replay", json!({ "frames": 256 }));
    let second = c.send("fake.echo", json!(1));
    assert_eq!(c.read().unwrap()["method"], "welcome");
    assert_eq!(c.read().unwrap()["id"], first);
    for n in 0..256 {
        assert_eq!(c.read().unwrap()["params"]["n"], n);
    }
    assert_eq!(c.read().unwrap()["id"], second);
    // a notification has it too, a failure doesn't
    c.send_text(r#"{"jsonrpc":"2.0","method":"fake.replay","params":{"frames":1}}"#);
    assert_eq!(c.read().unwrap()["method"], "output");
    assert_eq!(c.call("fake.panic", json!({})), kind("internal"));
    assert!(!t.fake.has_seen("answered fake.panic"));
}

#[test]
fn gone_comes_after_the_last_slow_call() {
    let t = start(Limits::default());
    let mut c = t.home.app("one", json!([]));
    c.send("fake.wait", json!({}));
    c.call("fake.echo", json!(1)).unwrap();
    drop(c);
    let left = || t.home.cli().call("daemon.status", json!({})).unwrap()["connections"] == 1;
    wait_for("the connection to end", left);
    assert!(!t.fake.has_seen("gone one 0"));
    t.fake.go.store(true, Ordering::SeqCst);
    wait_for("gone", || t.fake.has_seen("gone one 0"));
    let seen = t.fake.seen.lock().unwrap().clone();
    let at = |what: &str| seen.iter().position(|s| s == what).unwrap();
    assert!(at("answered fake.wait") < at("gone one 0"));
}

/// Node can't end a socket by itself: it waits for both.
#[test]
fn a_close_is_answered_and_the_socket_closed() {
    use std::io::{Read, Write};
    let t = start(Limits::default());
    let mut c = t.home.app("one", json!([]));
    c.call("fake.echo", json!(1)).unwrap();
    // still working for it
    c.send("fake.wait", json!({}));
    let begun = Instant::now();
    c.socket
        .write_all(&[0x88, 0x82, 0, 0, 0, 0, 0x03, 0xE8])
        .unwrap();
    let mut rest = vec![];
    c.socket.read_to_end(&mut rest).unwrap();
    assert_eq!(rest, [0x88, 2, 0x03, 0xE8]);
    assert!(begun.elapsed() < Duration::from_secs(2));
    t.fake.go.store(true, Ordering::SeqCst);
}

#[test]
fn a_slow_call_does_not_hold_up_the_next_ones() {
    let t = start(Limits::default());
    let mut c = t.home.app("one", json!([]));
    let slow = c.send("fake.wait", json!({}));
    for n in 0..20 {
        assert_eq!(c.call("fake.echo", json!(n)), Ok(json!(n)));
    }
    t.fake.go.store(true, Ordering::SeqCst);
    assert_eq!(c.answer(slow), Ok(json!("waited")));
}

#[test]
fn grants_are_checked() {
    let t = start(Limits::default());
    let mut c = t.home.app("one", json!(["run"]));
    assert_eq!(c.call("process.start", json!({})), kind("forbidden"));
    assert_eq!(t.fake.busy(), 0);
    // the daemon's own token starts nothing: any program of the user can read it
    assert_eq!(
        t.home.cli().call("process.start", json!({})),
        kind("forbidden")
    );
    assert_eq!(t.fake.busy(), 0);
    assert_eq!(
        *t.consent.asked.lock().unwrap(),
        ["one: Allow it to give tasks to your coding agent?"]
    );
}

#[test]
fn nobody_keeps_what_was_taken_away() {
    let t = start(Limits::default());
    let hello = json!({ "protocol": 1, "device": "phone", "token": "good" });
    let mut other = t.home.app("two", json!([]));
    for remove in [false, true] {
        let mut app = t.home.app("one", json!(["run", "process"]));
        let mut phone = Client::to(t.network, "").unwrap();
        phone.call("hello", hello.clone()).unwrap();
        if remove {
            t.home
                .cli()
                .call("app.remove", json!({ "app": "one" }))
                .unwrap();
        } else {
            // the connection that registers stays
            let mut c = t.home.connect();
            let r = c
                .call("app.register", t.home.register_params("one", json!([])))
                .unwrap();
            assert!(c.hello("one", r["token"].as_str().unwrap()).is_ok());
        }
        assert!(app.ended() && phone.ended());
    }
    assert!(other.call("fake.echo", json!(1)).is_ok());
}

/// Under other ids and names, too: it's the same program.
#[test]
fn who_hears_no_again_and_again_is_not_asked_about_for_a_while() {
    let t = start(Limits::default());
    t.consent.no.store(true, Ordering::SeqCst);
    let asks = |app: &str| {
        let mut c = t.home.connect();
        let params = t.home.register_params(app, json!(["process"]));
        c.call("app.register", params).unwrap_err()
    };
    let asked = || t.consent.asked.lock().unwrap().len();
    for (n, app) in ["a", "b", "a", "c", "d"].into_iter().enumerate() {
        assert_eq!(asks(app), "consent_denied");
        assert_eq!(asked(), (n + 1).min(3));
    }
}

#[test]
fn forget_reaches_every_module() {
    let t = start(Limits::default());
    let mut x = t.home.connect();
    x.call(
        "hello",
        json!({ "protocol": 1, "extension": "x", "token": "good" }),
    )
    .unwrap();
    t.fake.ctx.out.forget("ext:x");
    assert!(t.fake.has_seen("removed ext:x"));
    assert!(x.ended());
}

#[test]
fn the_daemon_asks_a_connection() {
    let t = start(Limits::default());
    let mut c = t.home.app("one", json!([]));
    for (reply, want) in [
        (json!({ "result": 5 }), Ok(json!(5))),
        (
            json!({ "error": { "code": -32000, "message": "no", "data": { "kind": "cancelled" } } }),
            kind("cancelled"),
        ),
    ] {
        let id = c.send("fake.back", json!("q"));
        let ask = loop {
            let e = c.event();
            if e["method"] == "ask" {
                break e;
            }
        };
        assert_eq!(ask["params"], "q");
        let mut m = reply;
        m["id"] = ask["id"].clone();
        c.send_text(&m.to_string());
        assert_eq!(c.answer(id), want);
    }
    assert_eq!(c.call("fake.back", json!({})), kind("timeout"));
    assert_eq!(c.event()["method"], "ask");
    // an answer nobody can read is one too
    let id = c.send("fake.back", json!("q"));
    let ask = c.event();
    let deep = format!("{}{}", "[".repeat(500), "]".repeat(500));
    c.send_text(&format!(r#"{{"id":{},"result":{deep}}}"#, ask["id"]));
    assert_eq!(c.answer(id), kind("invalid"));
}

#[test]
fn what_goes_wrong_inside_stays_one_error() {
    let t = start(Limits::default());
    let mut c = t.home.app("one", json!([]));
    assert_eq!(c.call("fake.panic", json!({})), kind("internal"));
    assert_eq!(c.call("fake.large", json!({})), kind("internal"));
    assert_eq!(
        c.call("fake.echo", json!("x".repeat(1 << 20)))
            .unwrap()
            .as_str()
            .unwrap()
            .len(),
        1 << 20
    );
}

#[test]
fn modules_see_who_comes_and_goes() {
    let t = start(Limits::default());
    let mut c = t.home.app("one", json!([]));
    c.call("fake.echo", json!({})).unwrap();
    assert!(t.fake.has_seen("came one App"));
    drop(c);
    wait_for("gone", || t.fake.has_seen("gone one 0"));
    t.home
        .cli()
        .call("app.remove", json!({ "app": "one" }))
        .unwrap();
    assert!(t.fake.has_seen("removed one"));
}

#[test]
fn stop_when_idle_waits_for_work_and_takes_no_new() {
    let mut t = start(Limits::default());
    let mut c = t.home.app("one", json!(["process"]));
    c.call("process.start", json!({})).unwrap();
    let mut cli = t.home.cli();
    assert_eq!(
        cli.call("daemon.stop", json!({ "whenIdle": true })),
        Ok(json!({}))
    );
    assert_eq!(c.call("process.start", json!({})), kind("draining"));
    assert_eq!(
        t.home
            .connect()
            .call("app.register", t.home.register_params("two", json!([]))),
        kind("draining")
    );
    let s = c.call("daemon.status", json!({})).unwrap();
    assert_eq!((&s["draining"], &s["busy"]), (&json!(true), &json!(1)));
    t.fake.busy.store(0, Ordering::SeqCst);
    t.daemon.take().unwrap().wait();
    assert!(t.fake.has_seen("stop"));
    assert!(c.ended());
}

/// What can't be asked for again. A stop when idle that the user asked for does cut it off.
#[test]
fn an_update_waits_for_a_call_at_work() {
    for update in [true, false] {
        let mut t = start(Limits::default());
        let mut c = t.home.app("one", json!([]));
        let call = c.send("extension.call", json!({}));
        wait_for("the call", || t.fake.has_seen("waits"));
        let how = if update { "restart" } else { "whenIdle" };
        t.home
            .cli()
            .call("daemon.stop", json!({ how: true }))
            .unwrap();
        if update {
            // the daemon looks five times a second
            std::thread::sleep(Duration::from_millis(500));
            assert!(c.call("daemon.status", json!({})).is_ok());
            t.fake.go.store(true, Ordering::SeqCst);
            assert_eq!(c.answer(call), Ok(json!("waited")));
        }
        t.daemon.take().unwrap().wait();
        assert!(c.ended());
        t.fake.go.store(true, Ordering::SeqCst);
    }
}

/// An extension is told before it is ended, for an update too. Everybody else goes to the next daemon at once.
#[test]
fn an_extension_is_still_connected_when_the_parts_stop() {
    for how in ["restart", "whenIdle"] {
        let mut t = start(Limits::default());
        let mut x = t.home.connect();
        let hello = json!({ "protocol": 1, "extension": "x", "token": "good" });
        x.call("hello", hello).unwrap();
        let stop = json!({ how: true });
        t.home.cli().call("daemon.stop", stop).unwrap();
        t.daemon.take().unwrap().wait();
        assert!(t.fake.has_seen("stop with x"), "{how}");
        assert!(x.ended());
    }
}

#[test]
fn an_extension_and_a_device() {
    let t = start(Limits::default());
    let mut x = t.home.connect();
    assert_eq!(
        x.call(
            "hello",
            json!({ "protocol": 1, "extension": "x", "token": "bad" })
        ),
        kind("unauthorized")
    );
    let h = x
        .call(
            "hello",
            json!({ "protocol": 1, "extension": "x", "token": "good" }),
        )
        .unwrap();
    assert_eq!(
        (&h["app"], &h["grants"]),
        (&json!("ext:x"), &json!(["run"]))
    );
    assert!(h.get("urls").is_none());

    let device = json!({ "protocol": 1, "device": "phone", "token": "good" });
    let mut c = Client::to(t.network, "").unwrap();
    // its app isn't there
    assert_eq!(c.call("hello", device.clone()), kind("unauthorized"));
    let token = t.home.register("one", json!(["process", "remote"]));
    // over the network: no proof, no app, no command line, no registering, even with the right tokens
    let nonce = json!({ "nonce": daepilot::safe::token() });
    assert_eq!(c.call("daemon.prove", nonce), kind("unauthorized"));
    assert_eq!(c.hello("one", &token), kind("unauthorized"));
    assert_eq!(
        c.call(
            "hello",
            json!({ "protocol": 1, "daemonToken": t.home.token() })
        ),
        kind("unauthorized")
    );
    assert_eq!(
        c.call("app.register", t.home.register_params("two", json!([]))),
        kind("unauthorized")
    );
    assert_eq!(
        c.call("device.pair", json!({ "code": "bad", "name": "p" })),
        kind("unauthorized")
    );
    assert_eq!(
        c.call("device.pair", json!({ "code": "good", "name": "a\nb" })),
        kind("invalid")
    );
    assert!(
        c.call("device.pair", json!({ "code": "good", "name": "p" }))
            .is_ok()
    );
    // no more than its app has, and never `remote`
    let h = c.call("hello", device).unwrap();
    assert_eq!(h["grants"], json!(["process"]));
    // and it hears where the daemon is
    assert_eq!(h["urls"], json!(["ws://there"]));
    // neither has the user's browser
    assert_eq!(c.call("dashboard.open", json!({})), kind("forbidden"));
    assert_eq!(x.call("dashboard.open", json!({})), kind("forbidden"));
    assert!(c.call("fake.echo", json!("x".repeat(100_000))).is_ok());
}

#[test]
fn one_that_waited_for_its_turn_does_not_undo_a_stop() {
    let home = Home::new();
    let begin = || {
        let modules = |_: Ctx, _: Accept| Modules {
            all: vec![],
            extensions: None,
            devices: None,
            started: vec![],
        };
        let options = Options {
            consent: Arc::new(Yes::default()),
            modules: Box::new(modules),
            limits: Limits::default(),
        };
        serve(&home.0, options)
    };
    // the second time the file of the stop before is still there when both are started
    for _ in 0..2 {
        let lock = files::take_lock(&home.0).unwrap();
        std::thread::scope(|s| {
            let second = s.spawn(begin);
            std::thread::sleep(Duration::from_millis(200));
            // the first takes that away, and is stopped
            let _ = std::fs::remove_file(files::stopped_file(&home.0));
            std::fs::write(files::stopped_file(&home.0), "").unwrap();
            drop(lock);
            assert!(second.join().unwrap().is_err());
        });
    }
    // one that is started after it is wanted
    assert!(begin().is_ok());
}

#[test]
fn a_stranger_sends_little() {
    use std::io::Write;
    let t = start(Limits::default());
    // from this computer it may be another user's
    for (port, max) in [(t.network, 32), (t.home.port(), 256)] {
        let mut c = Client::to(port, "").unwrap();
        let begun = Instant::now();
        c.send(
            "device.pair",
            json!({ "code": "x".repeat(100_000), "name": "p" }),
        );
        assert!(c.ended() && begun.elapsed() < Duration::from_secs(5));
        // nor does much wait for one that asks and never reads
        let c = Client::to(port, "").unwrap();
        c.socket.set_write_timeout(Some(MAX)).unwrap();
        let ping = [&[0x89, 0xFD, 0, 0, 0, 0][..], &[0; 125]].concat();
        let pings = ping.repeat(1000);
        assert!((0..200).any(|_| (&c.socket).write_all(&pings).is_err()));
        // too many of them: the next one isn't let in, until one leaves
        wait_for("those to go", || {
            let mut all: Vec<_> = (0..max).map(|_| Client::to(port, "")).collect();
            all.iter().all(Result::is_ok) && Client::to(port, "").is_err() && {
                all.pop();
                wait_for("a free place", || Client::to(port, "").is_ok());
                true
            }
        });
    }
}

#[test]
fn a_connection_that_says_nothing_ends_but_not_while_the_user_is_asked() {
    let t = start(Limits {
        hello: Duration::from_millis(400),
        ..Limits::default()
    });
    t.consent.silent.store(true, Ordering::SeqCst);
    let mut asking = t.home.connect();
    let id = asking.send("app.register", t.home.register_params("one", json!([])));
    wait_for("the question", || {
        !t.consent.asked.lock().unwrap().is_empty()
    });
    let begun = Instant::now();
    let mut quiet = t.home.connect();
    assert!(quiet.ended());
    assert!(begun.elapsed() >= Duration::from_millis(400));
    // the one that is asking twice at once
    assert_eq!(
        asking.call("app.register", t.home.register_params("one", json!([]))),
        kind("exists")
    );
    t.consent.silent.store(false, Ordering::SeqCst);
    assert!(asking.answer(id).is_ok());
}

#[test]
fn a_question_goes_when_its_app_does() {
    let t = start(Limits::default());
    t.consent.silent.store(true, Ordering::SeqCst);
    let mut c = t.home.connect();
    c.send("app.register", t.home.register_params("one", json!([])));
    wait_for("the question", || {
        !t.consent.asked.lock().unwrap().is_empty()
    });
    drop(c);
    wait_for("the question to go", || {
        t.consent.asked.lock().unwrap().contains(&"left".into())
    });
}

/// Copies of an app that start together.
#[test]
fn the_same_question_is_asked_once() {
    let t = start(Limits::default());
    let asked = || t.consent.asked.lock().unwrap().len();
    let silent = |is| t.consent.silent.store(is, Ordering::SeqCst);
    let app = |grants: Value| t.home.register_params("one", grants);
    // the token
    let late = |params| {
        let mut c = t.home.connect();
        let r = c.call("app.register", params).unwrap();
        r["token"].as_str().unwrap().to_string()
    };
    let alone = || {
        let status = t.home.cli().call("daemon.status", json!({}));
        status.unwrap()["connections"] == 1
    };
    let both = |first: Value, second: Value| {
        wait_for("those of before to go", alone);
        silent(true);
        let before = asked();
        let (mut a, mut b) = (t.home.connect(), t.home.connect());
        let first = a.send("app.register", first);
        wait_for("the question", || asked() > before);
        let second = b.send("app.register", second);
        std::thread::sleep(Duration::from_millis(100));
        silent(false);
        let answers = (a.answer(first), b.answer(second));
        (a, b, answers, asked() - before)
    };

    // one yes, one registration, and both are the app
    let (mut a, mut b, (x, y), n) = both(app(json!(["run", "folder"])), app(json!(["run"])));
    assert_eq!((n, &x), (1, &y));
    let token = x.unwrap()["token"].as_str().unwrap().to_string();
    assert!(a.hello("one", &token).is_ok() && b.hello("one", &token).is_ok());
    // one that looked for the token just before the other had saved it
    assert_eq!((late(app(json!(["run"]))), asked()), (token.clone(), 1));
    // that is over with the one who asked, and a no is one for all
    drop(a);
    drop(b);
    wait_for("them to go", alone);
    assert_ne!(late(app(json!(["run"]))), token);
    t.consent.no.store(true, Ordering::SeqCst);
    let (.., answers, n) = both(app(json!([])), app(json!([])));
    assert_eq!(
        (n, answers),
        (1, (kind("consent_denied"), kind("consent_denied")))
    );
    t.consent.no.store(false, Ordering::SeqCst);

    // another name, or more than was asked, is another question
    let mut other = app(json!(["run"]));
    other["name"] = json!("else");
    assert_eq!(both(app(json!(["run"])), other).3, 2);
    assert_eq!(
        both(app(json!(["run"])), app(json!(["run", "folder"]))).3,
        2
    );

    // a yes that was taken back isn't one
    let (_a, _b, (x, _), _) = both(app(json!([])), app(json!([])));
    let mut cli = t.home.cli();
    cli.call("app.remove", json!({ "app": "one" })).unwrap();
    let before = asked();
    assert_ne!(json!(late(app(json!([])))), x.unwrap()["token"]);
    assert_eq!(asked(), before + 1);

    // the first leaves without an answer: the second asks
    silent(true);
    let (mut a, mut b) = (t.home.connect(), t.home.connect());
    let before = asked();
    a.send("app.register", app(json!([])));
    wait_for("the question", || asked() > before);
    let id = b.send("app.register", app(json!([])));
    std::thread::sleep(Duration::from_millis(100));
    drop(a);
    wait_for("its own question", || asked() == before + 3);
    silent(false);
    assert!(b.answer(id).is_ok());
}

#[test]
fn who_does_not_read_is_dropped() {
    let t = start(Limits {
        queue: 1024 * 1024,
        ..Limits::default()
    });
    let mut deaf = t.home.app("deaf", json!([]));
    let mut other = t.home.app("other", json!([]));
    deaf.send("fake.flood", json!({}));
    wait_for("the drop", || {
        assert!(other.call("fake.echo", json!(1)).is_ok());
        t.fake.has_seen("gone deaf 0")
    });
}

#[test]
fn pings_and_a_silent_network() {
    let limits = Limits {
        ping: Duration::from_millis(100),
        silent: Duration::from_millis(600),
        ..Limits::default()
    };
    let t = start(limits);
    t.home.register("one", json!([]));
    let hello = json!({ "protocol": 1, "device": "phone", "token": "good" });
    let mut c = Client::to(t.network, "").unwrap();
    c.call("hello", hello.clone()).unwrap();
    // reading answers the pings
    let begun = Instant::now();
    let mut other = Client::to(t.network, "").unwrap();
    other.call("hello", hello).unwrap();
    std::thread::scope(|s| {
        s.spawn(|| assert!(c.ended()));
        // the other one never reads, so it answers none
        wait_for("the silent one to go", || t.fake.has_seen("gone one 1"));
        assert!(begun.elapsed() >= Duration::from_millis(600));
        assert!(!t.fake.has_seen("gone one 0"));
        t.home
            .cli()
            .call("app.remove", json!({ "app": "one" }))
            .unwrap();
    });
}

/// What tells a program that hangs from one that is quiet.
#[test]
fn unanswered_pings_are_counted_until_it_is_heard() {
    let t = start(Limits {
        ping: Duration::from_millis(200),
        ..Limits::default()
    });
    let mut app = t.home.app("one", json!([]));
    let conn = app.call("fake.conn", json!({})).unwrap().as_u64().unwrap();
    let count = || t.fake.ctx.out.unanswered(conn);
    wait_for("some pings", || count() >= 5);
    // reading answers them
    app.call("fake.echo", json!(1)).unwrap();
    assert!(count() < 5);
}

#[test]
fn a_broken_handshake_leaves_the_daemon_alone() {
    use std::io::{Read, Write};
    let t = start(Limits {
        write: Duration::from_millis(300),
        ..Limits::default()
    });
    let mut s = TcpStream::connect(("127.0.0.1", t.home.port())).unwrap();
    s.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
    let mut got = String::new();
    s.read_to_string(&mut got).unwrap();
    assert!(got.starts_with("HTTP/1.1 404"), "{got}");
    // half of one
    let mut s = TcpStream::connect(("127.0.0.1", t.home.port())).unwrap();
    s.write_all(b"GET /v1").unwrap();
    let _ = s.read(&mut [0; 1]);
    assert!(t.home.cli().call("daemon.status", json!({})).is_ok());
}
