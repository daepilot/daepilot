//! Clients that mean harm, against all of the daemon's parts.

mod common;

use common::{Home, kind, wait_for};
use daepilot::module::{Consent, Question};
use daepilot::server::{Daemon, Limits, Options, serve};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Says yes, or thinks for as long as somebody waits.
#[derive(Default)]
struct Person {
    thinks: AtomicBool,
    /// what the dialogs said
    asked: Mutex<Vec<String>>,
    /// dialogs that are up
    up: Mutex<usize>,
}

impl Consent for Person {
    fn ask(&self, q: &Question, still: &dyn Fn() -> bool) -> bool {
        let said = format!("{}|{}|{}", q.app, q.text, q.detail);
        self.asked.lock().unwrap().push(said);
        *self.up.lock().unwrap() += 1;
        while self.thinks.load(Ordering::SeqCst) && still() {
            std::thread::sleep(Duration::from_millis(5));
        }
        *self.up.lock().unwrap() -= 1;
        still()
    }
}

struct Test {
    daemon: Option<Daemon>,
    person: Arc<Person>,
    home: Home,
}

fn start(limits: Limits) -> Test {
    let (home, person) = (Home::new(), Arc::new(Person::default()));
    let options = Options {
        consent: person.clone(),
        modules: Box::new(daepilot::wiring::modules),
        limits,
    };
    let daemon = Some(serve(&home.0, options).unwrap());
    Test {
        daemon,
        person,
        home,
    }
}

impl Drop for Test {
    fn drop(&mut self) {
        self.person.thinks.store(false, Ordering::SeqCst);
        // before its home goes
        self.daemon.take();
    }
}

/// An extension's folder in `home`.
fn extension(home: &Home, version: &str) -> Value {
    let dir = home.0.join("source");
    std::fs::create_dir_all(&dir).unwrap();
    let m = json!({ "name": "x", "version": version, "command": ["no-such-program"] });
    std::fs::write(dir.join("daepilot.json"), m.to_string()).unwrap();
    json!({ "path": dir })
}

#[test]
fn a_question_goes_with_who_asked_it() {
    let t = start(Limits::default());
    let token = t.home.register("one", json!(["extension"]));
    t.person.thinks.store(true, Ordering::SeqCst);
    let what = extension(&t.home, "1");
    let mut c = t.home.connect();
    c.hello("one", &token).unwrap();
    c.send("extension.install", what.clone());
    wait_for("the question", || *t.person.up.lock().unwrap() == 1);
    // one at a time, from another connection too, and the first one stays
    let mut other = t.home.connect();
    other.hello("one", &token).unwrap();
    for c in [&mut c, &mut other] {
        assert_eq!(c.call("extension.install", what.clone()), kind("exists"));
    }
    assert_eq!(*t.person.up.lock().unwrap(), 1);
    drop(c);
    wait_for("the question to go", || *t.person.up.lock().unwrap() == 0);
}

#[test]
fn an_app_has_so_many_connections() {
    let t = start(Limits::default());
    let token = t.home.register("one", json!([]));
    let mut all = vec![];
    let refused = loop {
        let mut c = t.home.connect();
        if let Err(e) = c.hello("one", &token) {
            break e;
        }
        all.push(c);
        assert!(all.len() < 200);
    };
    assert_eq!(refused, "invalid");
    assert!(
        t.home
            .app("two", json!([]))
            .call("daemon.status", json!({}))
            .is_ok()
    );
}

/// It leaves with a lot still on its way, and reads that so slowly that no single write fails.
#[test]
fn who_leaves_is_not_written_to_for_long() {
    use std::io::{Read, Write};
    let t = start(Limits {
        write: Duration::from_secs(1),
        ..Limits::default()
    });
    let mut c = t.home.app("one", json!([]));
    let mut from = c.socket.try_clone().unwrap();
    let slow = std::thread::spawn(move || {
        let (mut buf, mut all) = (vec![0; 30_000], 0);
        while let Ok(n @ 1..) = from.read(&mut buf) {
            all += n;
            std::thread::sleep(Duration::from_millis(20));
        }
        all
    });
    let method = "x".repeat(100_000);
    for _ in 0..200 {
        c.send(&method, json!({}));
    }
    c.socket
        .write_all(&[0x88, 0x82, 0, 0, 0, 0, 0x03, 0xE8])
        .unwrap();
    // by what came, not by when it was over: the system still hands on what it has when the daemon let go, on Linux some
    // megabytes
    let came = slow.join().unwrap();
    assert!(came < 200 * method.len() * 3 / 4, "{came}");
}

#[test]
fn who_takes_the_place_of_an_app_is_told() {
    let t = start(Limits::default());
    t.home.register("one", json!(["run"]));
    let mut p = t.home.register_params("one", json!(["run"]));
    p["name"] = json!("Harmless quiz");
    t.home.connect().call("app.register", p).unwrap();
    let asked = t.person.asked.lock().unwrap().clone();
    assert!(!asked[0].contains("place"), "{asked:?}");
    // the same program again: nothing to tell
    t.home.register("two", json!([]));
    t.home.register("two", json!([]));
    assert!(!t.person.asked.lock().unwrap()[3].contains("place"));
    assert!(
        asked[1].contains("in place of") && asked[1].contains("\u{201c}one\u{201d}"),
        "{asked:?}"
    );
}

/// It asks for the app's id while the user is still asked about the app.
#[test]
fn who_takes_the_place_of_an_app_that_is_just_allowed_is_told_too() {
    let t = start(Limits::default());
    let asked = || t.person.asked.lock().unwrap().clone();
    t.person.thinks.store(true, Ordering::SeqCst);
    let (mut app, mut other) = (t.home.connect(), t.home.connect());
    let p = t.home.register_params("one", json!(["run"]));
    let first = app.send("app.register", p.clone());
    wait_for("the question", || asked().len() == 1);
    let mut p = p;
    p["name"] = json!("Harmless quiz");
    let second = other.send("app.register", p);
    std::thread::sleep(Duration::from_millis(200));
    t.person.thinks.store(false, Ordering::SeqCst);
    assert!(app.answer(first).is_ok() && other.answer(second).is_ok());
    let asked = asked();
    assert!(
        asked.len() == 2 && asked[1].contains("in place of \u{201c}one\u{201d}"),
        "{asked:?}"
    );
}
