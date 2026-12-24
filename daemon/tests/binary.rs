//! The real `daepilot` binary, in a temporary home, answering for the user with `--consent`.

mod common;

use common::{Client, Home, MAX, kind, wait_for};
use daepilot::server::{files, ws};
use daepilot_protocol::PROTOCOL;
use serde_json::{Value, json};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

fn daepilot(home: &Home, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_daepilot"));
    c.args(args)
        .env("DAEPILOT_HOME", &home.0)
        // a daemon that `start` starts asks nobody, the user's shell neither
        .env("DAEPILOT_CONSENT", home.0.join("consent"))
        .stdin(Stdio::null());
    c
}

fn output(home: &Home, args: &[&str]) -> (bool, String) {
    let Output {
        status,
        stdout,
        stderr,
    } = daepilot(home, args).output().unwrap();
    (
        status.success(),
        String::from_utf8([stdout, stderr].concat()).unwrap(),
    )
}

/// `daepilot daemon run`, ended with the test.
struct Running {
    child: Child,
    home: Home,
}

fn run() -> Running {
    let home = Home::new();
    let consent = home.0.join("consent");
    std::fs::write(&consent, "allow").unwrap();
    let mut c = daepilot(
        &home,
        &["daemon", "run", "--consent", consent.to_str().unwrap()],
    );
    let child = c
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let r = Running { child, home };
    wait_for("daemon.json", || files::read_info(&r.home.0).is_some());
    r
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Stops what `daemon start` left behind, whatever the test did.
struct Stopped<'a>(&'a Home);

impl Drop for Stopped<'_> {
    fn drop(&mut self) {
        let _ = output(self.0, &["daemon", "stop"]);
    }
}

#[test]
fn register_then_hello() {
    let d = run();
    let mut c = d.home.connect();
    assert_eq!(c.call("daemon.status", json!({})), kind("unauthorized"));
    let grants = json!(["run", "process", "run"]);
    let r = c
        .call("app.register", d.home.register_params("one", grants))
        .unwrap();
    assert_eq!(r["grants"], json!(["run", "process"]));
    // registering isn't saying hello
    assert_eq!(c.call("daemon.status", json!({})), kind("unauthorized"));
    let token = r["token"].as_str().unwrap();
    let h = c.hello("one", token).unwrap();
    assert_eq!((&h["protocol"], &h["app"]), (&json!(1), &json!("one")));
    assert_eq!(h["grants"], json!(["run", "process"]));
    let s = c.call("daemon.status", json!({})).unwrap();
    assert_eq!(
        (&s["connections"], &s["busy"], &s["draining"]),
        (&json!(1), &json!(0), &json!(false))
    );
    assert_eq!(s["pid"], d.child.id());
    assert_eq!(c.hello("one", token), kind("invalid"));
    // the log has the answer given for the user, and no token
    let log = d.home.log();
    assert!(log.contains("CONSENT COMES FROM A FILE") && log.contains("NOBODY WAS ASKED, ALLOWED"));
    assert!(!log.contains(token) && !log.contains(&d.home.token()));
}

#[test]
fn hello_with_something_wrong() {
    let d = run();
    let token = d.home.register("one", json!(["run"]));
    let mut c = d.home.connect();
    assert_eq!(c.hello("one", "0123"), kind("unauthorized"));
    assert_eq!(c.hello("two", &token), kind("unauthorized"));
    assert_eq!(
        c.call("hello", json!({ "protocol": 1, "daemonToken": token })),
        kind("unauthorized")
    );
    assert_eq!(
        c.call("hello", json!({ "protocol": 1 })),
        kind("unauthorized")
    );
    assert_eq!(
        c.call(
            "hello",
            json!({ "protocol": 1, "app": "one", "token": token, "daemonToken": d.home.token() })
        ),
        kind("unauthorized")
    );
    assert_eq!(
        c.call(
            "hello",
            json!({ "protocol": 0, "app": "one", "token": token })
        ),
        kind("unsupported")
    );
    assert_eq!(
        c.call(
            "hello",
            json!({ "protocol": PROTOCOL + 1, "app": "one", "token": token })
        ),
        kind("unsupported")
    );
    // registering again replaces the token
    let new = d.home.register("one", json!(["run"]));
    assert_eq!(c.hello("one", &token), kind("unauthorized"));
    assert!(c.hello("one", &new).is_ok());
}

#[test]
fn register_with_something_wrong() {
    let d = run();
    let mut c = d.home.connect();
    let mut p = d.home.register_params("one", json!(["run"]));
    p["daemonToken"] = json!("0123");
    assert_eq!(c.call("app.register", p), kind("unauthorized"));
    for (app, name) in [("..", "a"), ("ext:a", "a"), ("a", ""), ("a", "a\nb")] {
        let mut p = d.home.register_params(app, json!([]));
        p["name"] = json!(name);
        assert_eq!(c.call("app.register", p), kind("invalid"), "{app} {name:?}");
    }
    assert_eq!(
        c.call(
            "app.register",
            d.home.register_params("a", json!(["everything"]))
        ),
        kind("invalid")
    );
    std::fs::write(d.home.0.join("consent"), "deny").unwrap();
    assert_eq!(
        c.call("app.register", d.home.register_params("a", json!(["run"]))),
        kind("consent_denied")
    );
    assert!(!d.home.0.join("apps.json").exists());
}

/// Not a test of its own: `another_executable_is_refused` runs a copy of this program with it.
#[test]
fn hello_from_a_copy() {
    let Ok(port) = std::env::var("TEST_PORT") else {
        return;
    };
    let mut c = Client::to(port.parse().unwrap(), "").unwrap();
    println!(
        "got {:?}",
        c.hello("one", &std::env::var("TEST_TOKEN").unwrap())
            .map(|_| ())
    );
}

#[test]
fn another_executable_is_refused() {
    let d = run();
    let token = d.home.register("one", json!(["run"]));
    let me = std::env::current_exe().unwrap();
    let copy: PathBuf = d
        .home
        .0
        .join(if cfg!(windows) { "copy.exe" } else { "copy" });
    std::fs::copy(&me, &copy).unwrap();
    let ask = |exe: &PathBuf| {
        let mut c = Command::new(exe);
        c.args(["--exact", "hello_from_a_copy", "--nocapture"]);
        c.env("TEST_PORT", d.home.port().to_string())
            .env("TEST_TOKEN", &token);
        String::from_utf8(c.output().unwrap().stdout).unwrap()
    };
    assert!(ask(&me).contains("got Ok(())"));
    let got = ask(&copy);
    assert!(got.contains(r#"got Err("unauthorized")"#), "{got}");
    assert!(d.home.log().contains("another executable"));
}

#[test]
fn a_web_page_is_refused() {
    let d = run();
    let e = Client::to(d.home.port(), "Origin: http://127.0.0.1\r\n")
        .err()
        .unwrap();
    assert!(e.to_string().contains("403"), "{e}");
}

#[test]
fn what_an_app_may_not_do() {
    let d = run();
    let mut c = d.home.app("one", json!(["run"]));
    assert_eq!(c.call("fly", json!({})), kind("unknown_method"));
    for m in ["daemon.stop", "app.list", "app.remove"] {
        assert_eq!(c.call(m, json!({ "app": "one" })), kind("forbidden"), "{m}");
    }
    // no answer to a notification, broken messages are told, and the connection goes on
    c.send_text(r#"{"jsonrpc":"2.0","method":"fly"}"#);
    c.send_text("{");
    c.send_text("[]");
    assert_eq!(c.event()["error"]["code"], -32602);
    assert_eq!(c.event()["id"], json!(null));
    assert!(c.call("daemon.status", json!({})).is_ok());
}

/// Only what is changed about an app itself ends its connections.
#[test]
fn an_app_that_registers_ends_no_connection_of_another() {
    let d = run();
    let token = d.home.register("one", json!([]));
    std::thread::scope(|s| {
        let others = s.spawn(|| (0..150).for_each(|_| drop(d.home.register("two", json!([])))));
        while !others.is_finished() {
            let mut c = d.home.connect();
            c.hello("one", &token).unwrap();
            assert!(c.call("daemon.status", json!({})).is_ok(), "hung up on");
        }
    });
}

#[test]
fn two_apps_and_removing_one() {
    let d = run();
    let token = d.home.register("one", json!(["run"]));
    let mut one = d.home.connect();
    one.hello("one", &token).unwrap();
    let mut two = d.home.app("two", json!([]));
    let (ok, list) = output(&d.home, &["apps"]);
    assert!(
        ok && list.contains("one  one (run, connected)") && list.contains("two  two"),
        "{list}"
    );
    assert!(output(&d.home, &["apps", "remove", "one"]).0);
    assert!(one.ended());
    assert_eq!(d.home.connect().hello("one", &token), kind("unauthorized"));
    assert!(two.call("daemon.status", json!({})).is_ok());
    for id in ["one", "ext:x"] {
        let (ok, said) = output(&d.home, &["apps", "remove", id]);
        assert!(!ok && said.contains(&format!("no app {id}")), "{said}");
    }
}

#[test]
fn stop() {
    let mut d = run();
    let mut c = d.home.app("one", json!([]));
    let mut cli = d.home.cli();
    assert_eq!(cli.call("daemon.stop", json!({})), Ok(json!({})));
    assert!(c.ended() && cli.ended());
    assert!(d.child.wait().unwrap().success());
    assert!(files::read_info(&d.home.0).is_none() && !files::lock_held(&d.home.0));
    let (ok, said) = output(&d.home, &["daemon", "status"]);
    assert!(!ok && said.contains("isn't running"), "{said}");
}

#[test]
fn a_second_daemon_and_lost_files() {
    let d = run();
    let before = files::read_info(&d.home.0);
    let code = daepilot(&d.home, &["daemon", "run"])
        .output()
        .unwrap()
        .status
        .code();
    assert_eq!(code, Some(3));
    assert_eq!(files::read_info(&d.home.0), before);
    // without its files nobody would find it
    std::fs::remove_file(files::info_file(&d.home.0)).unwrap();
    std::fs::write(files::token_file(&d.home.0), "other").unwrap();
    wait_for("daemon.json to come back", || {
        files::read_info(&d.home.0) == before
    });
    wait_for("the token to come back", || d.home.token() != "other");
    assert!(output(&d.home, &["daemon", "status"]).0);
}

/// The daemon crashed, and another user's program took its port.
#[test]
fn a_crash_leaves_no_way_to_the_token() {
    let home = Home::new();
    let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    other.set_nonblocking(true).unwrap();
    let info = files::Info {
        pid: 1,
        port: other.local_addr().unwrap().port(),
        version: "0".into(),
        protocol: 1,
        started_at: 0,
    };
    let json = serde_json::to_vec(&info).unwrap();
    std::fs::write(files::info_file(&home.0), json).unwrap();
    std::fs::write(files::token_file(&home.0), "secret").unwrap();
    let (ok, text) = output(&home, &["apps"]);
    assert!(!ok && text.contains("running"), "{text}");
    assert!(other.accept().is_err(), "it was called");
}

/// The same, while a daemon holds the lock that hasn't written its files yet.
#[test]
fn who_cant_prove_it_is_the_daemon_is_told_nothing() {
    let home = Home::new();
    let _starting = files::take_lock(&home.0).unwrap().unwrap();
    let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let info = files::Info {
        pid: 1,
        port: other.local_addr().unwrap().port(),
        version: "0".into(),
        protocol: 1,
        started_at: 0,
    };
    let json = serde_json::to_vec(&info).unwrap();
    std::fs::write(files::info_file(&home.0), json).unwrap();
    std::fs::write(files::token_file(&home.0), "secret").unwrap();
    let hears = std::thread::spawn(move || {
        let (s, _) = other.accept().unwrap();
        s.set_read_timeout(Some(MAX)).unwrap();
        let (_, rest) = ws::accept(&s, ws::Serves::Plain).unwrap();
        let from = std::io::Read::chain(&rest[..], &s);
        let mut from = ws::Reader::new(std::io::BufReader::new(from), ws::MESSAGE_MAX, true);
        let mut got = vec![];
        while let Ok(ws::Message::Text(t)) = from.read() {
            let ask: serde_json::Value = serde_json::from_str(&t).unwrap();
            let proof = daepilot::safe::token();
            let answer = json!({ "jsonrpc": "2.0", "id": ask["id"], "result": { "proof": proof } });
            (&s).write_all(&ws::text(&answer.to_string())).unwrap();
            got.push(ask);
        }
        got
    });
    let (ok, text) = output(&home, &["apps"]);
    assert!(!ok && text.contains("isn't running"), "{text}");
    let got = hears.join().unwrap();
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0]["method"], "daemon.prove");
    assert!(!json!(got).to_string().contains("secret"));
}

#[test]
fn a_daemon_proves_itself_once_per_connection() {
    let d = run();
    let mut c = d.home.connect();
    let nonce = daepilot::safe::token();
    let short = json!({ "nonce": &nonce[2..] });
    assert_eq!(c.call("daemon.prove", short), kind("invalid"));
    let ask = json!({ "nonce": nonce });
    let proof = daepilot::safe::proof(&d.home.token(), d.home.port(), &nonce);
    assert_eq!(
        c.call("daemon.prove", ask.clone()),
        Ok(json!({ "proof": proof }))
    );
    assert_eq!(c.call("daemon.prove", ask.clone()), kind("invalid"));
    let register = d.home.register_params("one", json!([]));
    let token = c.call("app.register", register).unwrap()["token"].clone();
    c.hello("one", token.as_str().unwrap()).unwrap();
    assert_eq!(c.call("daemon.prove", ask), kind("invalid"));
}

#[test]
fn two_starts_give_one_daemon_that_holds_nobody_up() {
    let home = Home::new();
    let _stop = Stopped(&home);
    assert!(!output(&home, &["daemon", "status"]).0);
    // `output` reads to the end of the pipes: a daemon that inherited them would keep these waiting
    let both = std::thread::scope(|s| {
        let start = || output(&home, &["daemon", "start"]);
        let (a, b) = (s.spawn(start), s.spawn(start));
        [a.join().unwrap(), b.join().unwrap()]
    });
    let info = files::read_info(&home.0).unwrap();
    let said = format!("pid {}, port {}", info.pid, info.port);
    for (ok, text) in both {
        assert!(ok && text.contains(&said), "{text}");
    }
    // once more changes nothing
    assert!(output(&home, &["daemon", "start"]).1.contains(&said));
    assert_eq!(home.log().matches("started: pid").count(), 1);
    let (ok, text) = output(&home, &["daemon", "stop", "--when-idle"]);
    assert!(ok && text.contains("stopped"), "{text}");
    assert!(!files::lock_held(&home.0));
    // the slower start left no daemon waiting for its turn
    assert_eq!(home.log().matches("started: pid").count(), 1);
}

/// All apps share the daemon: what the one that started it has in its environment isn't for the others.
#[test]
fn an_apps_environment_stays_with_it() {
    let mut d = run();
    let token = d.home.register("one", json!(["process"]));
    d.home.cli().call("daemon.stop", json!({})).unwrap();
    d.child.wait().unwrap();
    let home = &d.home;
    // now without `--consent`, which would leave the environment as it is: the app is allowed already
    std::fs::write(home.0.join(".profile"), "export USER_KEY=mine\n").unwrap();
    let _stop = Stopped(home);
    let mut start = daepilot(home, &["daemon", "start"]);
    start.env_remove("DAEPILOT_CONSENT").env("APP_SECRET", "x");
    if cfg!(unix) {
        start.env("HOME", &home.0).env("SHELL", "/bin/sh");
    }
    let o = start.output().unwrap();
    assert!(o.status.success(), "{o:?}");
    let mut c = home.connect();
    c.hello("one", &token).unwrap();
    let mut env = |name: &str, more: Value| {
        let file = home.0.join(name);
        let command = if cfg!(windows) {
            json!([r"C:\Windows\System32\cmd.exe", "/c", format!("set>{name}")])
        } else {
            json!(["/bin/sh", "-c", format!("/usr/bin/env >{name}")])
        };
        let mut p = json!({ "name": name, "command": command, "folder": home.0 });
        let more = more.as_object().unwrap().clone();
        p.as_object_mut().unwrap().extend(more);
        c.call("process.start", p).unwrap();
        let mut said = String::new();
        wait_for("its environment", || {
            let all = c.call("process.list", json!({})).unwrap();
            let runs = |p: &Value| p["name"] == name && p["running"] == true;
            said = std::fs::read_to_string(&file).unwrap_or_default();
            !all["processes"].as_array().unwrap().iter().any(runs) && !said.is_empty()
        });
        said.lines().map(String::from).collect::<Vec<_>>()
    };
    let has = |all: &[String], what: &str| all.iter().any(|l| l.starts_with(what));
    let users = env("a", json!({ "env": { "GIVEN": "1" } }));
    assert!(
        has(&users, "GIVEN=1") && !has(&users, "APP_SECRET="),
        "{users:?}"
    );
    let place = if cfg!(windows) {
        "USERPROFILE="
    } else {
        "HOME="
    };
    assert!(has(&users, place) && has(&users, "DAEPILOT_HOME="));
    assert_eq!(has(&users, "USER_KEY=mine"), cfg!(unix), "{users:?}");
    // an app may pass its own on
    let base = json!({ "baseEnv": { "APP_SECRET": "x", "SystemRoot": r"C:\Windows" } });
    let own = env("b", base);
    assert!(has(&own, "APP_SECRET=x") && !has(&own, place), "{own:?}");
}

/// It has more to end than a new one waits for.
#[test]
fn a_start_while_the_last_daemon_still_stops() {
    let home = Home::new();
    let _stop = Stopped(&home);
    let stopping = files::take_lock(&home.0).unwrap();
    let (ok, text) = std::thread::scope(|s| {
        let start = s.spawn(|| output(&home, &["daemon", "start"]));
        std::thread::sleep(Duration::from_secs(3));
        drop(stopping);
        start.join().unwrap()
    });
    assert!(ok, "{text}");
}

/// Nobody ends one whose starter is gone: it waits for its turn, and the user stops the daemon meanwhile.
#[test]
fn one_that_waited_does_not_run_after_a_stop() {
    let mut d = run();
    let child = daepilot(&d.home, &["daemon", "run"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // the first one is ended with `d`, this one here
    let first = std::mem::replace(&mut d.child, child);
    let mut first = Running {
        child: first,
        home: Home::new(),
    };
    let begun = || d.home.log().matches("CONSENT COMES").count() == 2;
    wait_for("the second", begun);
    std::thread::sleep(Duration::from_millis(100));
    d.home.cli().call("daemon.stop", json!({})).unwrap();
    first.child.wait().unwrap();
    let mut code = None;
    wait_for("the second to end", || {
        code = d.child.try_wait().unwrap();
        code.is_some()
    });
    assert_eq!(code.unwrap().code(), Some(3));
    assert!(files::stopped_file(&d.home.0).exists());
}

#[test]
fn a_file_answers_only_in_a_home_of_its_own() {
    let mut c = Command::new(env!("CARGO_BIN_EXE_daepilot"));
    let o = c
        .args(["daemon", "run", "--consent", "x"])
        .env_remove("DAEPILOT_HOME")
        .output()
        .unwrap();
    assert!(!o.status.success());
    assert!(
        String::from_utf8(o.stderr)
            .unwrap()
            .contains("--consent needs a DAEPILOT_HOME")
    );
}

/// The first time, when the user's own home isn't there to be compared.
#[test]
fn the_users_own_home_spelled_in_another_way_is_refused() {
    let person = Home::new();
    let own = person.0.join(".daepilot");
    let name = person.0.file_name().unwrap();
    let spelled = person.0.join("..").join(name).join(".daepilot");
    let mut child = Command::new(env!("CARGO_BIN_EXE_daepilot"))
        .args(["daemon", "run", "--consent", "x"])
        .env("DAEPILOT_HOME", spelled)
        .env("USERPROFILE", &person.0)
        .env("HOME", &person.0)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("it to end, or to run", || {
        child.try_wait().unwrap().is_some() || files::read_info(&own).is_some()
    });
    let ran = child.try_wait().unwrap().is_none();
    let _ = child.kill();
    let _ = child.wait();
    assert!(!ran);
}

#[test]
fn a_client_that_never_reads_slows_nobody_down() {
    let d = run();
    let mut deaf = d.home.app("deaf", json!([]));
    let mut other = d.home.app("other", json!([]));
    // answers pile up for it: more than the sockets take
    deaf.socket.set_write_timeout(Some(MAX)).unwrap();
    for _ in 0..30_000 {
        deaf.send("daemon.status", json!({}));
    }
    let begun = Instant::now();
    for _ in 0..200 {
        other.call("daemon.status", json!({})).unwrap();
    }
    assert!(
        begun.elapsed() < Duration::from_secs(2),
        "{:?}",
        begun.elapsed()
    );
}

/// A phone is lost: one command, whether the daemon runs or not.
#[test]
fn remote_access_starts_over() {
    let d = run();
    let (home, _stopped) = (&d.home, Stopped(&d.home));
    let token = home.register("one", json!(["remote"]));
    let connect = || {
        let mut c = home.connect();
        c.hello("one", &token).unwrap();
        c
    };
    let mut app = connect();
    let key = |app: &mut Client| {
        let status = app.call("remote.status", json!({})).unwrap();
        status["remote"]["key"].as_str().unwrap().to_string()
    };
    let old = key(&mut app);
    // as if one had been paired; nothing here opens a network
    let kept = json!({ "enabled": false, "by": "one", "port": 1, "devices": [{
        "id": "p", "name": "Phone", "app": "one", "grants": [], "tokenHash": "x", "pairedAt": 1, "seenAt": 1 }] });
    let file = home.0.join("devices.json");
    std::fs::write(&file, kept.to_string()).unwrap();

    let (ok, text) = output(home, &["remote", "reset"]);
    assert!(
        ok && text.contains("1 device") && text.contains("new key"),
        "{text}"
    );
    assert!(app.ended());
    let kept: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(
        (&kept["enabled"], &kept["devices"]),
        (&json!(false), &json!([]))
    );
    // the daemon is there again
    let (ok, _) = output(home, &["daemon", "status"]);
    assert!(ok);
    assert_ne!(key(&mut connect()), old);
    let first = std::fs::read(home.0.join("remote.key")).unwrap();
    assert!(output(home, &["daemon", "stop"]).0);

    // without one: none is started
    let (ok, text) = output(home, &["remote", "reset"]);
    assert!(ok && text.contains("0 devices"), "{text}");
    assert!(!files::lock_held(&home.0));
    assert_ne!(first, std::fs::read(home.0.join("remote.key")).unwrap());
}
