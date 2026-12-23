//! The Rust client with the real program: installed, started, replaced and stopped, in temporary homes.

mod common;
#[path = "common/place.rs"]
mod place;

use common::{MAX, wait_for};
use daepilot::server::{VERSION, files};
use daepilot_client::protocol::{Grant, ProcessStart};
use daepilot_client::{Client, Error, Link, Options};
use place::{Place, like, mine, said};
use serde_json::json;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

/// Slow the first time a new program runs: a virus scanner looks at it.
const START: Duration = Duration::from_secs(60);

/// A client as an app has it, which brought `program`, and what it was told.
fn app(p: &Place, program: Option<PathBuf>) -> (Client, Arc<Mutex<Vec<Link>>>) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let consent = std::env::temp_dir().join("daepilot-test-consent");
        std::fs::write(&consent, "allow").unwrap();
        // SAFETY: every test comes by here before it starts a thread or a program
        unsafe {
            // the client starts the daemon: no dialog then either
            std::env::set_var("DAEPILOT_CONSENT", consent);
            std::env::remove_var("DAEPILOT_BIN");
            // no daepilot of this computer
            std::env::set_var("PATH", "");
        }
    });
    let options = Options {
        home: p.home.0.clone(),
        program,
        ..Options::new("one", "One", "1", &[Grant::Process])
    };
    let told: Arc<Mutex<Vec<Link>>> = Arc::default();
    let t = told.clone();
    let client = Client::new(options, move |_, l| t.lock().unwrap().push(l));
    (client, told)
}

fn endless(name: &str) -> ProcessStart {
    let command = if cfg!(windows) {
        let cmd = r"C:\Windows\System32\cmd.exe";
        json!([cmd, "/q", "/k"])
    } else {
        json!(["/bin/sh", "-c", "read x"])
    };
    serde_json::from_value(json!({ "name": name, "command": command })).unwrap()
}

fn version(c: &Client) -> String {
    let s: serde_json::Value = c.call("daemon.status", json!({}), MAX).unwrap();
    s["version"].as_str().unwrap().into()
}

#[test]
fn nothing_installed_then_installed_started_and_connected() {
    let p = Place::new();
    let (c, _) = app(&p, None);
    let e = c.wait(START).unwrap_err();
    assert!(e.to_string().contains("isn't installed"), "{e}");
    c.close();
    let (c, _) = app(&p, Some(p.home.0.join("nothing-here")));
    let e = c.wait(START).unwrap_err();
    assert!(e.to_string().contains("nothing-here"), "{e}");
    c.close();

    let (c, _) = app(&p, Some(mine()));
    c.wait(START).unwrap();
    assert_eq!(version(&c), VERSION);
    assert_eq!(said(&p.installed()), VERSION);
    c.close();
    // another app that brings none finds it, an older one leaves it
    for program in [None, Some(p.program(&like("0.0.", "1")))] {
        let (c, _) = app(&p, program);
        c.wait(START).unwrap();
        assert_eq!(version(&c), VERSION);
        c.close();
    }
    assert_eq!(p.home.log().matches("started: pid").count(), 1);
}

#[test]
fn an_older_daemon_is_replaced_once_it_is_idle() {
    let p = Place::new();
    let old = like("0.0.", "1");
    let (first, _) = app(&p, Some(p.program(&old)));
    first.wait(START).unwrap();
    let busy = first
        .start(&endless("a"), Box::new(|_| {}), Box::new(|_| {}))
        .unwrap();
    // the newer app doesn't wait: it uses the old daemon
    let (second, _) = app(&p, Some(mine()));
    second.wait(START).unwrap();
    assert_eq!(version(&second), old);
    let work = second
        .start(&endless("b"), Box::new(|_| {}), Box::new(|_| {}))
        .unwrap();
    busy.kill().unwrap();
    work.kill().unwrap();
    p.runs(VERSION);
    for c in [&first, &second] {
        wait_for("the client to come along", || c.connected());
        assert_eq!(version(c), VERSION);
        c.close();
    }
    assert_eq!(p.home.log().matches("started: pid").count(), 2);
}

#[test]
fn a_stop_by_the_user_holds_and_a_crash_does_not() {
    let p = Place::new();
    let (c, told) = app(&p, Some(mine()));
    c.wait(START).unwrap();
    let pid = p.info().pid;

    // a crash: back by itself
    kill(pid);
    wait_for("another daemon", || {
        files::read_info(&p.home.0).is_some_and(|i| i.pid != pid) && c.connected()
    });

    // looked for a few times, and not started; asking how it is changes nothing
    p.run(&mine(), &["daemon", "stop"]);
    let tries = |told: &Mutex<Vec<Link>>| {
        let stopped =
            |l: &&Link| matches!(l, Link::Down(Error::NoDaemon(why)) if why.contains("stopped"));
        told.lock().unwrap().iter().filter(stopped).count()
    };
    wait_for("three tries", || {
        assert!(matches!(
            c.processes(),
            Err(Error::Offline(_) | Error::Lost)
        ));
        tries(&told) >= 3
    });
    assert!(!files::lock_held(&p.home.0));

    // one that somebody else starts is taken up
    p.run(&mine(), &["daemon", "start"]);
    wait_for("the client", || c.connected());

    // and something new starts it
    p.run(&mine(), &["daemon", "stop"]);
    wait_for("the end", || !c.connected());
    let e = c.start(&endless("a"), Box::new(|_| {}), Box::new(|_| {}));
    assert!(matches!(e, Err(Error::Offline(_))), "{e:?}");
    wait_for("the client", || c.connected());
    c.close();
}

/// A daemon this test started, by its id.
fn kill(pid: u32) {
    let mut c = if cfg!(windows) {
        let mut c = std::process::Command::new(r"C:\Windows\System32\taskkill.exe");
        c.args(["/f", "/pid"]);
        c
    } else {
        let mut c = std::process::Command::new("/bin/kill");
        c.arg("-9");
        c
    };
    let o = c.arg(pid.to_string()).output().unwrap();
    assert!(o.status.success(), "{o:?}");
}
