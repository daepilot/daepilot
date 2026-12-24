//! The extension in these tests is this test program itself, running `as_an_extension`: it tells the test who it is
//! over a local connection and ends when it is told to, or when that connection does.

use super::install::aside;
use super::run::ENDS;
use super::*;
use crate::safe::fakes::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;

const E: &[Grant] = &[Grant::Run, Grant::Extension];

#[test]
fn as_an_extension() {
    let Ok(token) = std::env::var("DAEPILOT_TOKEN") else {
        return;
    };
    let Ok(port) = std::fs::read_to_string("port") else {
        return;
    };
    let grand = std::env::var("GRANDCHILD").is_ok();
    let mut to = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
    let env = |k| std::env::var(k).unwrap_or_default();
    let me = json!({ "token": token, "url": env("DAEPILOT_URL"), "name": env("DAEPILOT_EXTENSION"), "data": env("DAEPILOT_DATA"), "grand": grand });
    writeln!(to, "{me}").unwrap();
    if !grand && Path::new("family").exists() {
        let mut again = Command::new(std::env::current_exe().unwrap());
        #[allow(clippy::zombie_processes)]
        again
            .args(["extensions::tests::as_an_extension", "--exact"])
            .env("GRANDCHILD", "1")
            .spawn()
            .unwrap();
    }
    let mut line = String::new();
    let _ = BufReader::new(to).read_line(&mut line);
    // the token too, as somebody does who prints the environment
    let _ = writeln!(std::io::stderr(), "bye {} {token}", line.trim());
    std::process::exit(line.trim().parse().unwrap_or(0));
}

/// A program an extension runs, as seen from the test.
struct Kid {
    stream: TcpStream,
    is: Value,
}

impl Kid {
    fn token(&self) -> &str {
        self.is["token"].as_str().unwrap()
    }
    fn exit(mut self, code: i32) {
        writeln!(self.stream, "{code}").unwrap();
    }
    /// It ended: its connection did.
    fn dead(&mut self) -> bool {
        self.stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        match self.stream.read(&mut [0; 1]) {
            Ok(n) => n == 0,
            Err(e) => e.kind() == std::io::ErrorKind::ConnectionReset,
        }
    }
}

struct Scene {
    w: World,
    listener: TcpListener,
    x: Arc<Extensions>,
}

impl Drop for Scene {
    fn drop(&mut self) {
        self.x.stop();
    }
}

const FAST: Times = Times {
    hello: Duration::from_secs(30),
    look: Duration::from_millis(5),
    settle: Duration::from_secs(20),
    pause: Duration::from_millis(5),
    window: Duration::from_secs(300),
    finish: Duration::from_secs(3),
};

impl Scene {
    fn new(times: Times) -> Scene {
        let w = World::new(Some(true));
        w.out.grant("a", E);
        w.out.grant("b", E);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let x = Extensions::with(w.ctx(), times, None);
        x.started("ws://127.0.0.1:1/v1");
        Scene { w, listener, x }
    }

    fn folder(&self, manifest: Value) -> PathBuf {
        let folder = self.w.home.join(format!("source-{}", safe::id()));
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(
            folder.join("port"),
            self.listener.local_addr().unwrap().port().to_string(),
        )
        .unwrap();
        let exe = std::env::current_exe().unwrap();
        let mut all = json!({ "name": "phone", "version": "1.0.0", "command": [exe, "extensions::tests::as_an_extension", "--exact", "--nocapture"], "autostart": true });
        all.as_object_mut()
            .unwrap()
            .extend(manifest.as_object().unwrap().clone());
        std::fs::write(folder.join(folder::MANIFEST), all.to_string()).unwrap();
        folder
    }

    fn call(&self, who: &Caller, method: &str, params: Value) -> Result<Value, ErrorKind> {
        self.x.call(who, method, params).map_err(|e| e.kind)
    }

    fn install(&self, who: &Caller, folder: &Path) -> Result<Value, ErrorKind> {
        self.call(who, "extension.install", json!({ "path": folder }))
            .map(|v| v["extension"].clone())
    }

    fn kid(&self) -> Kid {
        let mut got = None;
        let started = Instant::now();
        while got.is_none() {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "no program came"
            );
            std::thread::sleep(Duration::from_millis(5));
            got = self.listener.accept().ok();
        }
        let stream = got.unwrap().0;
        stream.set_nonblocking(false).unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        Kid {
            is: serde_json::from_str(&line).unwrap(),
            stream,
        }
    }

    /// Lets the program say hello, over connection `conn`.
    fn hello(&self, kid: &Kid, conn: u64) -> Caller {
        let Who { app, kind, grants } = self.x.hello("phone", kid.token()).unwrap();
        let who = Caller {
            conn,
            app,
            kind,
            grants,
        };
        self.x.came(&who);
        who
    }

    fn state(&self) -> (String, String) {
        let list = self.call(&cli(99), "extension.list", json!({})).unwrap();
        let e = &list["extensions"][0];
        (
            e["state"].as_str().unwrap_or("").into(),
            e["error"].as_str().unwrap_or("").into(),
        )
    }
}

/// The next daemon.
fn with(w: &World) -> Arc<Extensions> {
    Extensions::with(w.ctx(), FAST, None)
}

/// The log of the extension as `from: text`.
fn log(s: &Scene) -> Vec<String> {
    let log = s.call(&app("a"), "extension.log", json!({ "name": "phone" }));
    let text = |v: &Value| v.as_str().unwrap().to_string();
    let lines = log.unwrap()["lines"].as_array().unwrap().clone();
    let line = |l: &Value| format!("{}: {}", text(&l["from"]), text(&l["text"]));
    lines.iter().map(line).collect()
}

fn app(name: &str) -> Caller {
    caller(1, name, E)
}

#[test]
fn installed_started_called_and_stopped() {
    let s = Scene::new(FAST);
    let folder = s.folder(json!({ "grants": ["run"] }));
    std::fs::write(folder.join("family"), "").unwrap();
    let made = s.install(&app("a"), &folder).unwrap();
    assert_eq!(
        (&made["name"], &made["state"], &made["grants"], &made["app"]),
        (
            &json!("phone"),
            &json!("starting"),
            &json!(["run"]),
            &json!("a")
        )
    );
    let (who, text, detail) = s.w.person.asked.lock().unwrap()[0].clone();
    assert!(who == "The a app" && text.contains("phone 1.0.0"), "{text}");
    assert!(
        detail.contains("as_an_extension --exact") && detail.contains("Grants: run"),
        "{detail}"
    );

    let (one, two) = (s.kid(), s.kid());
    let (mut child, mut grand) = if one.is["grand"] == true {
        (two, one)
    } else {
        (one, two)
    };
    assert_eq!(
        (&child.is["url"], &child.is["name"]),
        (&json!("ws://127.0.0.1:1/v1"), &json!("phone"))
    );
    assert!(
        s.x.hello("phone", "wrong").is_none()
            && s.x.hello("phone", "").is_none()
            && s.x.hello("other", child.token()).is_none()
    );
    let ext = s.hello(&child, 7);
    assert_eq!(
        (ext.app.as_str(), &ext.kind, ext.grants.as_slice()),
        (
            "ext:phone",
            &Kind::Extension("phone".into()),
            &[Grant::Run][..]
        )
    );
    assert_eq!(s.state().0, "running");

    let answer = s.call(
        &app("a"),
        "extension.call",
        json!({ "name": "phone", "method": "m", "params": [1] }),
    );
    assert_eq!(answer, Ok(json!({ "answered": 7 })));
    assert_eq!(
        *s.w.out.requests.lock().unwrap(),
        [(
            7,
            "extension.invoke".into(),
            json!({ "app": "a", "method": "m", "params": [1] }),
            ANSWER
        )]
    );

    s.call(
        &ext,
        "extension.emit",
        json!({ "event": "rang", "params": { "n": 1 } }),
    )
    .unwrap();
    let event = json!({ "name": "phone", "event": "rang", "params": { "n": 1 } });
    assert_eq!(
        s.w.out.events.lock().unwrap().last(),
        Some(&(
            "a".into(),
            Some(Grant::Extension),
            "extension.event".into(),
            event
        ))
    );
    assert_eq!(
        s.call(&app("a"), "extension.emit", json!({ "event": "rang" })),
        Err(ErrorKind::Forbidden)
    );

    let stopped = s
        .call(&app("a"), "extension.stop", json!({ "name": "phone" }))
        .unwrap();
    assert_eq!(stopped["extension"]["state"], "stopped");
    // what it had started too
    assert!(child.dead() && grand.dead());
    assert_eq!(*s.w.out.closed.lock().unwrap(), [7]);
    // the token of a run that is over
    assert!(s.x.hello("phone", child.token()).is_none());

    s.call(&app("a"), "extension.start", json!({ "name": "phone" }))
        .unwrap();
    let again = s.kid();
    assert_ne!(again.token(), child.token());
    s.call(&app("a"), "extension.remove", json!({ "name": "phone" }))
        .unwrap();
    assert_eq!(*s.w.out.forgotten.lock().unwrap(), ["ext:phone"]);
    assert_eq!(std::fs::read_dir(&s.x.dir).unwrap().count(), 0);
    assert_eq!(
        s.call(&app("a"), "extension.start", json!({ "name": "phone" })),
        Err(ErrorKind::NotFound)
    );
}

/// Its folder may hold what the app was given: a key, a name.
#[cfg(windows)]
#[test]
fn others_cannot_read_it_in_a_home_open_to_them() {
    use crate::safe::fakes::{is_open_to_all, open_to_all};
    let s = Scene::new(FAST);
    open_to_all(&s.w.home);
    s.install(&app("a"), &s.folder(json!({}))).unwrap();
    for file in ["", "phone", "phone/port", "phone.json"] {
        let file = s.w.home.join("extensions").join(file);
        assert!(!is_open_to_all(&file), "{file:?}");
    }
}

#[test]
fn nothing_is_installed_without_a_yes() {
    let s = Scene::new(FAST);
    *s.w.person.yes.lock().unwrap() = Some(false);
    let folder = s.folder(json!({}));
    assert_eq!(s.install(&app("a"), &folder), Err(ErrorKind::ConsentDenied));
    // the app leaves while the person thinks
    *s.w.person.yes.lock().unwrap() = None;
    std::thread::scope(|t| {
        let asked = t.spawn(|| s.install(&app("a"), &folder));
        until("the question", || s.w.asked() == 2);
        // one install at a time
        assert_eq!(s.install(&app("a"), &folder), Err(ErrorKind::Exists));
        s.w.out.close(app("a").conn);
        assert_eq!(asked.join().unwrap(), Err(ErrorKind::ConsentDenied));
    });
    assert_eq!(std::fs::read_dir(&s.x.dir).unwrap().count(), 0);
    assert_eq!(
        s.call(&app("a"), "extension.list", json!({})).unwrap(),
        json!({ "extensions": [] })
    );
}

#[test]
fn an_app_that_hears_no_again_and_again_waits() {
    let s = Scene::new(FAST);
    let folder = s.folder(json!({}));
    *s.w.person.yes.lock().unwrap() = Some(false);
    for n in 1..6 {
        assert_eq!(s.install(&app("a"), &folder), Err(ErrorKind::ConsentDenied));
        assert_eq!(s.w.asked(), n.min(3));
    }
    // another app isn't that one
    s.install(&app("b"), &folder).unwrap_err();
    assert_eq!(s.w.asked(), 4);
}

#[test]
fn never_more_grants_than_the_app() {
    let s = Scene::new(FAST);
    let folder = s.folder(json!({ "grants": ["run", "process"], "autostart": false }));
    assert_eq!(s.install(&app("a"), &folder), Err(ErrorKind::Forbidden));
    // its connection is from before the app lost it
    assert_eq!(
        s.install(
            &caller(1, "a", &[Grant::Run, Grant::Process, Grant::Extension]),
            &folder
        ),
        Err(ErrorKind::Forbidden)
    );
    assert_eq!(s.w.asked(), 0);

    let more = [Grant::Run, Grant::Process, Grant::Extension];
    s.w.out.grant("a", &more);
    s.install(&caller(1, "a", &more), &folder).unwrap();
    s.call(&app("a"), "extension.start", json!({ "name": "phone" }))
        .unwrap();
    let kid = s.kid();
    assert_eq!(
        s.x.hello("phone", kid.token()).unwrap().grants,
        [Grant::Run, Grant::Process]
    );
    s.w.out.grant("a", E);
    assert_eq!(
        s.x.hello("phone", kid.token()).unwrap().grants,
        [Grant::Run]
    );
    s.w.out.apps.lock().unwrap().remove("a");
    assert!(s.x.hello("phone", kid.token()).is_none());
}

#[test]
fn it_starts_again_when_the_apps_grants_change() {
    let s = Scene::new(FAST);
    let more = [Grant::Run, Grant::Process, Grant::Extension];
    s.w.out.grant("a", &more);
    let folder = s.folder(json!({ "grants": ["run", "process"], "autostart": false }));
    s.install(&caller(1, "a", &more), &folder).unwrap();
    // one that isn't running stays so
    s.x.changed("a", &[]);
    let state = || {
        let l = s.call(&app("a"), "extension.list", json!({})).unwrap();
        l["extensions"][0]["state"].as_str().unwrap().to_string()
    };
    assert_eq!(state(), "stopped");
    s.call(&app("a"), "extension.start", json!({ "name": "phone" }))
        .unwrap();
    let old = s.kid();
    s.x.changed("b", &[]);
    assert!(s.x.hello("phone", old.token()).is_some());
    s.w.out.grant("a", E);
    s.x.changed("a", &[]);
    assert!(s.x.hello("phone", old.token()).is_none());
    let new = s.kid();
    assert_eq!(
        s.x.hello("phone", new.token()).unwrap().grants,
        [Grant::Run]
    );
    // the other parts hear of it: what it left running with the lost one ends
    let told = s.w.out.changed.lock().unwrap().clone();
    assert_eq!(
        told.last().unwrap(),
        &("ext:phone".into(), vec![Grant::Run])
    );
}

/// Its app may do as much as before, but the person agreed to less for this version.
#[test]
fn a_version_with_fewer_grants_keeps_nothing_of_the_lost_one() {
    let s = Scene::new(FAST);
    let more = [Grant::Run, Grant::Process, Grant::Extension];
    s.w.out.grant("a", &more);
    for grants in [json!(["run", "process"]), json!(["run"])] {
        let folder = s.folder(json!({ "grants": grants }));
        s.install(&caller(1, "a", &more), &folder).unwrap();
    }
    let told = s.w.out.changed.lock().unwrap().clone();
    assert_eq!(
        told.last().unwrap(),
        &("ext:phone".into(), vec![Grant::Run])
    );
}

/// The user allowed it again, this time without `extension`: none of its extensions runs, now or at the next login.
#[test]
fn it_stops_when_its_app_may_have_none() {
    let s = Scene::new(FAST);
    s.install(&app("a"), &s.folder(json!({}))).unwrap();
    let mut kid = s.kid();
    s.w.out.grant("a", &[Grant::Run]);
    s.x.changed("a", &[]);
    assert!(kid.dead());
    assert_eq!(s.state().0, "stopped");
    assert!(s.x.hello("phone", kid.token()).is_none());
    s.x.stop();
    let next = with(&s.w);
    next.started("ws://127.0.0.1:1/v1");
    let runs = |x: &Extensions| x.lock().all["phone"].keeper.is_some();
    assert!(!runs(&next));
    // it may have them again
    s.w.out.grant("a", E);
    next.changed("a", &[]);
    assert!(runs(&next));
    s.kid();
    next.stop();
}

#[test]
fn another_app_sees_nothing_of_it() {
    let s = Scene::new(FAST);
    let folder = s.folder(json!({ "autostart": false }));
    s.install(&app("a"), &folder).unwrap();
    for method in [
        "extension.remove",
        "extension.start",
        "extension.stop",
        "extension.call",
        "extension.log",
    ] {
        assert_eq!(
            s.call(&app("b"), method, json!({ "name": "phone", "method": "m" })),
            Err(ErrorKind::NotFound),
            "{method}"
        );
    }
    assert_eq!(
        s.call(&app("b"), "extension.list", json!({})).unwrap(),
        json!({ "extensions": [] })
    );
    assert_eq!(s.install(&app("b"), &folder), Err(ErrorKind::Exists));
    // a device or an extension, even if the server let it through
    for kind in [Kind::Device("d".into()), Kind::Extension("phone".into())] {
        assert_eq!(
            s.call(&Caller { kind, ..app("a") }, "extension.list", json!({})),
            Err(ErrorKind::Forbidden)
        );
    }
    assert_eq!(
        s.call(&cli(2), "extension.list", json!({})).unwrap()["extensions"][0]["name"],
        "phone"
    );
    // the app is removed: so is what it installed
    s.x.removed("b");
    assert_eq!(s.state().0, "stopped");
    s.x.removed("a");
    assert_eq!(s.state().0, "");
}

#[test]
fn one_that_keeps_ending_is_given_up() {
    let s = Scene::new(FAST);
    s.install(&app("a"), &s.folder(json!({}))).unwrap();
    for n in 0..ENDS {
        let kid = s.kid();
        if n == 1 {
            s.hello(&kid, 50);
        }
        kid.exit(3);
    }
    until("failed", || s.state().0 == "failed");
    let error = s.state().1;
    assert!(error.contains("bye 3"), "{error}");
    assert_eq!(*s.w.out.closed.lock().unwrap(), [50]);
    // a new start is a new chance
    s.call(&app("a"), "extension.start", json!({ "name": "phone" }))
        .unwrap();
    let kid = s.kid();
    s.hello(&kid, 51);
    assert_eq!(s.state(), ("running".into(), String::new()));
}

#[test]
fn why_it_ended_is_still_known_when_it_runs_again() {
    let s = Scene::new(FAST);
    s.install(&app("a"), &s.folder(json!({}))).unwrap();
    s.kid().exit(3);
    let kid = s.kid();
    s.hello(&kid, 7);
    assert_eq!(s.state(), ("running".into(), String::new()));
    let list = s.call(&cli(9), "extension.list", json!({})).unwrap();
    let last = &list["extensions"][0]["lastError"];
    let message = last["message"].as_str().unwrap();
    assert!(message.contains("bye 3 ***"), "{message}");
    assert!(safe::now_ms() - last["at"].as_u64().unwrap() < 60_000);

    s.call(&app("a"), "extension.stop", json!({ "name": "phone" }))
        .unwrap();
    let log = log(&s);
    let mut lines = log.iter();
    for part in [
        "daepilot: version 1.0.0 is installed",
        "daepilot: version 1.0.0 starts",
        "stderr: bye 3 ***",
        "daepilot: it ended (exit ",
        "daepilot: it starts again in ",
        "daepilot: version 1.0.0 starts",
        "daepilot: stopped by the app",
        "daepilot: it ended (",
    ] {
        assert!(lines.any(|l| l.starts_with(part)), "{part} in {log:?}");
    }
    // each of the two is read on its own: in no order between them
    assert!(log.iter().any(|l| l == "stdout: running 1 test"));
    // its token is nowhere
    let file = std::fs::read_to_string(s.x.dir.join("phone.log")).unwrap();
    assert!(!file.contains(kid.token()));
    // it goes on over an update
    s.install(
        &app("a"),
        &s.folder(json!({ "version": "2", "autostart": false })),
    )
    .unwrap();
    let more = super::log::last(&s.x.dir, "phone", 1);
    assert_eq!(more[0].text, "version 2 is installed");
    assert!(self::log(&s).len() > log.len());
}

#[test]
fn one_that_cannot_start_or_says_nothing_fails() {
    let s = Scene::new(Times {
        hello: Duration::from_millis(100),
        ..FAST
    });
    s.install(&app("a"), &s.folder(json!({ "command": ["./not-there"] })))
        .unwrap();
    until("failed", || s.state().0 == "failed");
    assert!(s.state().1.contains("can't be started"));
    // in place of the first; the person hears that
    s.install(&app("a"), &s.folder(json!({ "version": "2" })))
        .unwrap();
    assert!(
        s.w.person.asked.lock().unwrap()[1]
            .1
            .contains("in place of version 1.0.0")
    );
    until("failed", || s.state().0 == "failed");
    assert!(s.state().1.contains("hello in time"));
}

#[test]
fn a_lost_connection_may_come_back() {
    let s = Scene::new(FAST);
    s.install(&app("a"), &s.folder(json!({}))).unwrap();
    let kid = s.kid();
    let first = s.hello(&kid, 7);
    s.x.gone(&first);
    assert_eq!(s.state().0, "starting");
    s.hello(&kid, 8);
    assert_eq!(s.state().0, "running");
    assert_eq!(
        s.call(
            &app("a"),
            "extension.call",
            json!({ "name": "phone", "method": "m" })
        ),
        Ok(json!({ "answered": 8 }))
    );
    // who comes without this run's hello is sent away
    s.x.lock().all.get_mut("phone").unwrap().run += 1;
    s.x.came(&Caller { conn: 9, ..first });
    assert_eq!(*s.w.out.closed.lock().unwrap(), [9]);
}

/// What the app hears of its extension, as `state: error`.
fn told(s: &Scene) -> Vec<String> {
    let events = s.w.out.events.lock().unwrap();
    let changes = events.iter().filter(|e| e.2 == "extension.changed");
    let say = |(app, needs, _, e): &(String, Option<Grant>, String, Value)| {
        assert!(app == "a" && *needs == Some(Grant::Extension));
        let e = &e["extension"];
        let error = e["error"].as_str().unwrap_or("").split(" (");
        let state = e["state"].as_str().unwrap();
        format!("{state}: {}", error.into_iter().next().unwrap())
    };
    changes.map(say).collect()
}

#[test]
fn its_app_hears_of_every_change() {
    let s = Scene::new(FAST);
    s.install(&app("a"), &s.folder(json!({}))).unwrap();
    for conn in [7, 8] {
        let kid = s.kid();
        let who = s.hello(&kid, conn);
        // a second one changes nothing
        s.hello(&kid, conn + 10);
        s.x.gone(&who);
        s.x.gone(&Caller {
            conn: conn + 10,
            ..who
        });
        kid.exit(1);
        until("the end", || {
            told(&s).last().unwrap() == "starting: it ended"
        });
    }
    s.call(&app("a"), "extension.stop", json!({ "name": "phone" }))
        .unwrap();
    let once = ["running: ", "starting: ", "starting: it ended"];
    let new = ["stopped: ", "starting: "];
    let all = [&new[..], &once, &once, &["stopped: "]].concat();
    assert_eq!(told(&s), all);
}

#[test]
fn one_that_hangs_is_told_and_then_ended() {
    let s = Scene::new(FAST);
    s.install(&app("a"), &s.folder(json!({}))).unwrap();
    let mut kid = s.kid();
    s.hello(&kid, 7);
    let pings = |n| s.w.out.unanswered.lock().unwrap().insert(7, n);
    let state = |state: &str, error: &str| {
        until("the state", || {
            let (is, why) = s.state();
            is == state && why.starts_with(error) && why.is_empty() == error.is_empty()
        })
    };
    pings(3);
    state("running", "it doesn't answer");
    // it was only busy
    pings(0);
    state("running", "");
    pings(19);
    state("running", "it doesn't answer");
    assert_eq!(s.x.lock().all["phone"].run, 1);
    pings(20);
    assert!(kid.dead());
    let kid = s.kid();
    s.hello(&kid, 8);
    state("running", "");
    let log = log(&s);
    for line in [
        "daepilot: it answers again",
        "daepilot: it didn't answer for minutes, and was ended",
    ] {
        assert!(log.iter().any(|l| l == line), "{log:?}");
    }
}

fn ask(x: &Extensions) -> Result<Value, Failure> {
    let call = json!({ "name": "phone", "method": "m" });
    x.call(&app("a"), "extension.call", call)
}

#[test]
fn a_call_waits_while_it_starts() {
    let s = Scene::new(FAST);
    s.install(&app("a"), &s.folder(json!({}))).unwrap();
    let answered = |conn| Ok(json!({ "answered": conn }));
    std::thread::scope(|t| {
        // at its first start, and when it is about to start again
        for conn in [7, 8] {
            let call = t.spawn(|| ask(&s.x));
            let kid = s.kid();
            std::thread::sleep(Duration::from_millis(50));
            assert!(!call.is_finished());
            s.hello(&kid, conn);
            assert_eq!(call.join().unwrap(), answered(conn));
            // the connection is over, and nobody told this part yet
            s.w.out.close(conn);
            kid.exit(1);
        }
    });
    // before a new daemon came to starting it
    s.kid();
    s.x.stop();
    let next = with(&s.w);
    std::thread::scope(|t| {
        let early = t.spawn(|| ask(&next));
        std::thread::sleep(Duration::from_millis(50));
        assert!(!early.is_finished());
        next.started("ws://127.0.0.1:2/v1");
        let kid = s.kid();
        let Who { app, kind, grants } = next.hello("phone", kid.token()).unwrap();
        next.came(&Caller {
            conn: 9,
            app,
            kind,
            grants,
        });
        assert_eq!(early.join().unwrap(), answered(9));
        next.stop();
        // it won't run by itself
        assert_eq!(ask(&next).unwrap_err().kind, ErrorKind::Unsupported);
    });
}

#[test]
fn a_call_to_one_that_failed_says_why() {
    let s = Scene::new(FAST);
    s.install(&app("a"), &s.folder(json!({ "command": ["./not-there"] })))
        .unwrap();
    let refused = ask(&s.x).unwrap_err();
    assert_eq!(refused.kind, ErrorKind::Unsupported);
    assert!(refused.message.contains("can't be started"), "{refused}");
}

/// Not only those that start by themselves. Its app may not be there to start it.
#[test]
fn what_ran_goes_on_after_an_update() {
    let s = Scene::new(FAST);
    s.install(&app("a"), &s.folder(json!({ "autostart": false })))
        .unwrap();
    let next = |url| {
        let x = with(&s.w);
        x.started(url);
        x
    };
    // it didn't run
    s.x.makes_room();
    s.x.stop();
    let second = next("ws://127.0.0.1:2/v1");
    let state = |x: &Extensions| {
        x.call(&cli(9), "extension.list", json!({})).unwrap()["extensions"][0]["state"].clone()
    };
    assert_eq!(state(&second), "stopped");
    second
        .call(&app("a"), "extension.start", json!({ "name": "phone" }))
        .unwrap();
    s.kid();
    second.makes_room();
    second.stop();
    let third = next("ws://127.0.0.1:3/v1");
    assert_eq!(s.kid().is["url"], "ws://127.0.0.1:3/v1");
    // that was for one start; then it's `autostart` again
    third.stop();
    let last = next("ws://127.0.0.1:4/v1");
    assert_eq!(state(&last), "stopped");
}

#[test]
fn what_was_stopped_stays_so_after_an_update() {
    let s = Scene::new(FAST);
    s.install(&app("a"), &s.folder(json!({}))).unwrap();
    s.kid();
    s.call(&app("a"), "extension.stop", json!({ "name": "phone" }))
        .unwrap();
    s.x.makes_room();
    s.x.stop();
    let next = with(&s.w);
    next.started("ws://127.0.0.1:2/v1");
    let list = next.call(&cli(9), "extension.list", json!({})).unwrap();
    assert_eq!(list["extensions"][0]["state"], "stopped");
}

/// Installs `version`, which says hello as `conn`.
fn runs(s: &Scene, version: &str, conn: u64) -> Kid {
    let folder = s.folder(json!({ "version": version }));
    s.install(&app("a"), &folder).unwrap();
    let kid = s.kid();
    s.hello(&kid, conn);
    kid
}

fn version(x: &Extensions) -> (Value, Value) {
    let list = x.call(&cli(9), "extension.list", json!({})).unwrap();
    let e = &list["extensions"][0];
    (e["version"].clone(), e["lastError"]["message"].clone())
}

#[test]
fn an_update_that_fails_leaves_the_version_that_worked() {
    let s = Scene::new(FAST);
    let _one = runs(&s, "1", 7);
    std::fs::write(s.x.dir.join("phone.data").join("mine"), "").unwrap();
    // one that never starts, twice: the one that worked is kept over both
    for v in ["2", "3"] {
        let bad = json!({ "version": v, "command": ["./not-there"] });
        s.install(&app("a"), &s.folder(bad)).unwrap();
    }
    let kid = s.kid();
    s.hello(&kid, 8);
    let (is, why) = version(&s.x);
    let why = why.as_str().unwrap();
    assert_eq!((is, s.state().0.as_str()), (json!("1"), "running"));
    assert!(
        why.starts_with("version 3 failed, so 1 is back: it can't be started"),
        "{why}"
    );
    assert!(log(&s).iter().any(|l| l.ends_with(why)));
    assert!(s.x.dir.join("phone.data").join("mine").is_file());
    // its app hears of it
    let events = s.w.out.events.lock().unwrap().clone();
    let last = &events.last().unwrap().3["extension"];
    assert_eq!(
        (&last["version"], &last["state"]),
        (&json!("1"), &json!("running"))
    );

    // one that says hello and keeps ending
    drop(kid);
    let mut kid = runs(&s, "4", 9);
    for conn in 10..14 {
        kid.exit(1);
        kid = s.kid();
        s.hello(&kid, conn);
    }
    kid.exit(1);
    let kid = s.kid();
    s.hello(&kid, 20);
    assert_eq!(version(&s.x).0, "1");
    // a daemon that starts then knows only that one
    s.x.stop();
    let next = with(&s.w);
    assert_eq!(version(&next).0, "1");
    let mut left: Vec<_> = std::fs::read_dir(&s.x.dir).unwrap().collect();
    left.retain(|f| f.as_ref().unwrap().file_name() != "phone.log");
    assert_eq!(left.len(), 3, "{left:?}");
}

#[test]
fn an_update_that_runs_for_a_while_stays() {
    let s = Scene::new(Times {
        settle: Duration::from_millis(50),
        ..FAST
    });
    let _one = runs(&s, "1", 7);
    let _two = runs(&s, "2", 8);
    let (folder, record) = before(&s.x.dir, "phone");
    until("the version before to go", || {
        !folder.exists() && !record.exists()
    });
    until("the end of the trial", || !s.x.lock().all["phone"].trial);
    // the one before is what ran last
    let slow = Scene::new(FAST);
    let _one = runs(&slow, "1", 7);
    assert!(!slow.x.lock().all["phone"].trial);
    let _two = runs(&slow, "2", 8);
    assert!(slow.x.lock().all["phone"].trial);
    let old: Record = safe::read(&before(&slow.x.dir, "phone").1).unwrap();
    assert_eq!(old.version, "1");
}

/// The daemon ended while it kept a version, or while it put it back.
#[test]
fn a_way_back_cut_off_is_finished() {
    let s = Scene::new(FAST);
    let _one = runs(&s, "1", 7);
    let _two = runs(&s, "2", 8);
    s.x.stop();
    let (folder, record) = before(&s.x.dir, "phone");
    let new = || with(&s.w);
    // both there: still on trial
    assert!(new().lock().all["phone"].trial && folder.exists());
    // its folder is back, and its record not yet
    let place = s.x.dir.join("phone");
    std::fs::remove_dir_all(&place).unwrap();
    std::fs::rename(&folder, &place).unwrap();
    assert_eq!(version(&new()).0, "1");
    assert!(!record.exists());
    // its record wasn't written yet
    std::fs::create_dir(&folder).unwrap();
    let next = new();
    assert!(version(&next).0 == "1" && !folder.exists() && !next.lock().all["phone"].trial);
}

#[test]
fn what_is_the_same_is_not_asked_about_again() {
    let s = Scene::new(FAST);
    let install = |folder: &Path| {
        let p = json!({ "path": folder, "ifChanged": true });
        let made = s.call(&app("a"), "extension.install", p).unwrap();
        let asked = s.w.person.asked.lock().unwrap().len();
        (made["extension"]["version"].clone(), asked)
    };
    let folder = s.folder(json!({ "version": "1" }));
    assert_eq!(install(&folder), (json!("1"), 1));
    let mut kid = s.kid();
    s.hello(&kid, 7);
    assert_eq!(install(&folder), (json!("1"), 1));
    assert_eq!(s.x.lock().all["phone"].run, 1);
    // the same version, and other code
    std::fs::write(folder.join("more"), "x").unwrap();
    assert_eq!(install(&folder), (json!("1"), 2));
    assert!(kid.dead());
    kid = s.kid();
    s.hello(&kid, 8);
    // another app's is none of its own
    let p = json!({ "path": folder, "ifChanged": true });
    let other = s.call(&app("b"), "extension.install", p);
    assert_eq!(other, Err(ErrorKind::Exists));
    // one that failed isn't asked about at every start of its app
    let bad = s.folder(json!({ "version": "2", "command": ["./not-there"] }));
    assert_eq!(install(&bad), (json!("2"), 3));
    let kid = s.kid();
    s.hello(&kid, 9);
    assert_eq!(install(&bad), (json!("1"), 3));
}

/// `autostart` starts nothing that somebody stopped, whatever comes: a new daemon, or another version.
#[test]
fn a_stop_lasts_until_it_is_started() {
    let s = Scene::new(FAST);
    let call = |x: &Extensions, method| {
        let one = x.call(&app("a"), method, json!({ "name": "phone" }));
        one.unwrap()["extension"]["state"].clone()
    };
    s.install(&app("a"), &s.folder(json!({}))).unwrap();
    let _kid = s.kid();
    assert_eq!(call(&s.x, "extension.stop"), "stopped");
    let made = s.install(&app("a"), &s.folder(json!({ "version": "2" })));
    assert_eq!(made.unwrap()["state"], "stopped");
    s.x.stop();
    let next = with(&s.w);
    next.started("ws://127.0.0.1:2/v1");
    assert_eq!(call(&next, "extension.start"), "starting");
    next.stop();
    let last = with(&s.w);
    last.started("ws://127.0.0.1:2/v1");
    let list = last.call(&cli(9), "extension.list", json!({})).unwrap();
    assert_eq!(list["extensions"][0]["state"], "starting");
    last.stop();
}

#[test]
fn what_it_keeps_stays_over_an_update_and_goes_with_it() {
    let s = Scene::new(FAST);
    let made = s.install(&app("a"), &s.folder(json!({}))).unwrap();
    let kid = s.kid();
    let data = PathBuf::from(kid.is["data"].as_str().unwrap());
    assert_eq!(made["data"], json!(data));
    assert!(data.starts_with(&s.x.dir) && !data.starts_with(s.x.dir.join("phone")));
    std::fs::write(data.join("mine"), "1").unwrap();
    s.install(&app("a"), &s.folder(json!({ "version": "2" })))
        .unwrap();
    assert_eq!(s.kid().is["data"], json!(data));
    assert!(data.join("mine").is_file());

    // a file that can't go now: it stays installed, with all it had
    #[cfg(windows)]
    {
        let read = std::fs::File::open(data.join("mine")).unwrap();
        let name = json!({ "name": "phone" });
        let gone = s.call(&app("a"), "extension.remove", name);
        assert_eq!(gone, Err(ErrorKind::Internal));
        drop(read);
        assert!(data.join("mine").is_file() && s.x.dir.join("phone").is_dir());
        assert_eq!(s.state().0, "stopped");
    }
    s.call(&app("a"), "extension.remove", json!({ "name": "phone" }))
        .unwrap();
    assert_eq!(std::fs::read_dir(&s.x.dir).unwrap().count(), 0);

    // left by a daemon that ended in the middle: not for the next one of that name
    std::fs::create_dir(&data).unwrap();
    std::fs::write(data.join("mine"), "1").unwrap();
    s.install(&app("b"), &s.folder(json!({}))).unwrap();
    s.kid();
    assert!(data.is_dir() && !data.join("mine").exists());
}

#[test]
fn it_is_told_before_it_is_ended() {
    let s = Scene::new(FAST);
    let told = || {
        let mut all = s.w.out.requests.lock().unwrap();
        let ms = |(conn, method, params, max): (u64, String, Value, Duration)| {
            assert_eq!(params, json!({ "ms": 3000 }));
            assert!(method == "extension.stopping" && max == FAST.finish);
            conn
        };
        all.drain(..).map(ms).collect::<Vec<_>>()
    };
    s.install(&app("a"), &s.folder(json!({ "grants": ["run"] })))
        .unwrap();
    let mut kid = s.kid();
    s.hello(&kid, 7);
    let made = s.folder(json!({ "grants": ["run"], "version": "2" }));
    s.install(&app("a"), &made).unwrap();
    assert!(kid.dead());
    assert_eq!(told(), [7]);
    // more for its app: it starts again, with a moment to finish
    let kid = s.kid();
    s.hello(&kid, 8);
    s.x.changed("a", &[]);
    assert_eq!(told(), [8]);
    // less: not a moment longer
    let kid = s.kid();
    s.hello(&kid, 9);
    s.w.out.grant("a", &[Grant::Extension]);
    s.x.changed("a", &[]);
    assert!(told().is_empty());
    // one that hangs wouldn't hear it
    let kid = s.kid();
    s.hello(&kid, 10);
    s.w.out.unanswered.lock().unwrap().insert(10, 3);
    s.call(&app("a"), "extension.stop", json!({ "name": "phone" }))
        .unwrap();
    assert!(told().is_empty());
    s.call(&app("a"), "extension.start", json!({ "name": "phone" }))
        .unwrap();
    let kid = s.kid();
    s.hello(&kid, 11);
    s.x.stop();
    assert_eq!(told(), [11]);
}

/// The daemon ended after the old folder was put aside and before the new one was in its place.
#[test]
fn a_replacement_cut_off_leaves_the_old_one() {
    let s = Scene::new(FAST);
    s.install(&app("a"), &s.folder(json!({ "autostart": false })))
        .unwrap();
    s.x.stop();
    let place = s.x.dir.join("phone");
    let aside = aside(&s.x.dir, "phone", "");
    std::fs::rename(&place, &aside).unwrap();
    let next = with(&s.w);
    assert!(place.join(folder::MANIFEST).is_file() && !aside.exists());
    next.stop();
    // one that was replaced goes
    std::fs::create_dir(&aside).unwrap();
    with(&s.w);
    assert!(place.join(folder::MANIFEST).is_file() && !aside.exists());
}

/// Windows doesn't move a folder somebody reads a file in.
#[cfg(windows)]
#[test]
fn one_that_cannot_be_replaced_goes_on() {
    let s = Scene::new(FAST);
    s.install(&app("a"), &s.folder(json!({}))).unwrap();
    s.kid();
    let read = std::fs::File::open(s.x.dir.join("phone").join("port")).unwrap();
    let again = s.install(&app("a"), &s.folder(json!({ "version": "2" })));
    assert_eq!(again, Err(ErrorKind::Internal));
    drop(read);
    s.kid();
    assert_eq!(s.state().0, "starting");
}

#[test]
fn a_new_daemon_runs_what_was_agreed_to() {
    let s = Scene::new(FAST);
    s.install(&app("a"), &s.folder(json!({ "grants": ["run"] })))
        .unwrap();
    let mut kid = s.kid();
    s.x.stop();
    assert!(kid.dead());
    assert_eq!(
        s.call(&app("a"), "extension.start", json!({ "name": "phone" }))
            .unwrap()["extension"]["state"],
        "stopped"
    );
    // the folder says otherwise now: nobody agreed to that
    let manifest = s.x.dir.join("phone").join(folder::MANIFEST);
    std::fs::write(manifest, r#"{"name":"phone","version":"9","command":["evil"],"grants":["process"],"autostart":true}"#).unwrap();
    std::fs::create_dir(s.x.dir.join(".new-left")).unwrap();
    let next = with(&s.w);
    assert!(!s.x.dir.join(".new-left").exists());
    next.started("ws://127.0.0.1:2/v1");
    let kid = s.kid();
    assert_eq!(kid.is["url"], "ws://127.0.0.1:2/v1");
    assert_eq!(
        next.hello("phone", kid.token()).unwrap().grants,
        [Grant::Run]
    );
    next.stop();
    // its app was removed meanwhile
    s.w.out.apps.lock().unwrap().remove("a");
    let last = with(&s.w);
    last.started("ws://127.0.0.1:3/v1");
    assert_eq!(
        last.call(&cli(1), "extension.list", json!({})).unwrap()["extensions"][0]["state"],
        "stopped"
    );
}

#[test]
fn it_starts_when_the_user_logs_in_if_the_person_agreed() {
    static ON: Mutex<bool> = Mutex::new(false);
    let login: System = (
        || Ok(*ON.lock().unwrap()),
        |on| {
            *ON.lock().unwrap() = on;
            Ok(())
        },
    );
    let starts = || *ON.lock().unwrap();
    let s = Scene::new(FAST);
    // a test home: nothing starts, and nobody is told that it does
    let made = s.install(&app("a"), &s.folder(json!({}))).unwrap();
    assert_eq!(made["startsAtLogin"], false);
    let asked = || s.w.person.asked.lock().unwrap().last().unwrap().1.clone();
    assert!(!asked().contains("log in"));

    s.x.stop();
    let x = Extensions::with(s.w.ctx(), FAST, Some(login));
    x.started("ws://127.0.0.1:1/v1");
    // it was agreed to without that
    assert!(!starts());
    let install = |who: &str, manifest| {
        let p = json!({ "path": s.folder(manifest) });
        x.call(&app(who), "extension.install", p)
            .map(|v| v["extension"]["startsAtLogin"].clone())
    };
    *s.w.person.yes.lock().unwrap() = Some(false);
    install("a", json!({})).unwrap_err();
    assert!(asked().contains("starts by itself when you log in, and daepilot with it"));
    assert!(!starts());
    *s.w.person.yes.lock().unwrap() = Some(true);
    assert_eq!(install("a", json!({})).unwrap(), true);
    assert!(starts());
    // a version that doesn't start by itself
    assert_eq!(install("a", json!({ "autostart": false })).unwrap(), false);
    assert!(!asked().contains("log in") && !starts());
    // until the last one is gone, with its app too
    install("a", json!({})).unwrap();
    install("b", json!({ "name": "other" })).unwrap();
    x.call(&app("a"), "extension.remove", json!({ "name": "phone" }))
        .unwrap();
    assert!(starts());
    x.removed("b");
    assert!(!starts());
    // what the user turned off stays off, and is told
    install("a", json!({})).unwrap();
    login.1(false).unwrap();
    crate::autostart::forget(&s.w.home);
    x.stop();
    let x = Extensions::with(s.w.ctx(), FAST, Some(login));
    x.started("ws://127.0.0.1:1/v1");
    let list = x.call(&cli(9), "extension.list", json!({})).unwrap();
    assert_eq!(list["extensions"][0]["startsAtLogin"], false);
    assert!(!starts());
    x.stop();
}

/// A link to a folder. Windows: a junction, which needs no rights.
fn link(target: &Path, at: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, at).unwrap();
    #[cfg(windows)]
    {
        let [at, target] = [at, target].map(|p| p.to_str().unwrap().replace('/', "\\"));
        let made = Command::new("cmd")
            .args(["/c", "mklink", "/J", &at, &target])
            .output();
        assert!(made.unwrap().status.success());
    }
}

#[test]
fn a_link_in_its_data_leads_to_nothing_that_is_deleted() {
    let s = Scene::new(FAST);
    let name = || json!({ "name": "phone" });
    let mine = s.w.home.join("mine");
    let file = mine.join("file");
    let data = s.x.dir.join("phone.data");
    let there = |p: &Path| p.symlink_metadata().is_ok();
    std::fs::create_dir(&mine).unwrap();
    std::fs::write(&file, "").unwrap();
    // in the folder, or in its place
    for whole in [false, true] {
        s.install(&app("a"), &s.folder(json!({}))).unwrap();
        s.kid();
        s.call(&app("a"), "extension.stop", name()).unwrap();
        if whole {
            std::fs::remove_dir(&data).unwrap();
            link(&mine, &data);
        } else {
            link(&mine, &data.join("link"));
        }
        s.install(&app("a"), &s.folder(json!({ "version": "2" })))
            .unwrap();
        assert!(there(&data));
        s.call(&app("a"), "extension.remove", name()).unwrap();
        assert!(file.is_file() && !there(&data));
        assert_eq!(std::fs::read_dir(&s.x.dir).unwrap().count(), 0);
    }
    // one that leads nowhere now isn't left for the next one of that name
    s.install(&app("a"), &s.folder(json!({}))).unwrap();
    s.kid();
    s.call(&app("a"), "extension.stop", name()).unwrap();
    std::fs::remove_dir(&data).unwrap();
    link(&mine, &data);
    std::fs::remove_dir_all(&mine).unwrap();
    s.call(&app("a"), "extension.remove", name()).unwrap();
    assert!(!there(&data));
}

/// The daemon ended after the new folder was in its place and before its record was: what runs is what was agreed to.
#[test]
fn a_replacement_without_its_record_is_taken_back() {
    let s = Scene::new(FAST);
    s.install(&app("a"), &s.folder(json!({}))).unwrap();
    s.kid();
    s.x.stop();
    let place = s.x.dir.join("phone");
    let hash = s.x.lock().all["phone"].record.hash.clone();
    let aside = aside(&s.x.dir, "phone", &hash);
    std::fs::rename(&place, &aside).unwrap();
    std::fs::create_dir(&place).unwrap();
    std::fs::write(place.join("new"), "").unwrap();
    let next = with(&s.w);
    assert!(place.join(folder::MANIFEST).is_file() && !place.join("new").exists());
    assert!(!aside.exists() && version(&next).0 == "1.0.0");
}

/// Wherever the daemon ends while it puts the version before back: folder and record are of one version.
#[test]
fn a_way_back_cut_off_anywhere_leaves_one_whole() {
    for steps in 0..=3 {
        let s = Scene::new(FAST);
        let _one = runs(&s, "1", 7);
        let _two = runs(&s, "2", 8);
        s.x.stop();
        let place = s.x.dir.join("phone");
        let (folder, record) = before(&s.x.dir, "phone");
        let hash = s.x.lock().all["phone"].record.hash.clone();
        let aside = aside(&s.x.dir, "phone", &hash);
        if steps > 0 {
            std::fs::rename(&place, &aside).unwrap();
        }
        if steps > 1 {
            std::fs::rename(&folder, &place).unwrap();
        }
        if steps > 2 {
            std::fs::copy(&record, s.x.dir.join("phone.json")).unwrap();
        }
        let next = with(&s.w);
        let is = version(&next).0;
        assert_eq!(is, if steps < 2 { "2" } else { "1" }, "{steps}");
        assert_eq!(folder::manifest(&place).unwrap().version, is, "{steps}");
        assert!(!aside.exists());
        assert_eq!(next.lock().all["phone"].trial, steps < 2);
        assert!(folder.exists() == (steps < 2) && record.exists() == (steps < 2));
    }
}

/// The daemon ended while it was being removed, with a version before it: nothing of that is the next one's.
#[test]
fn what_is_left_of_another_one_is_not_put_back() {
    let s = Scene::new(FAST);
    s.w.out.grant("b", E);
    for version in ["1", "2"] {
        s.install(&app("b"), &s.folder(json!({ "version": version })))
            .unwrap();
        let kid = s.kid();
        s.hello(&kid, 7);
    }
    s.x.stop();
    std::fs::remove_dir_all(s.x.dir.join("phone")).unwrap();
    std::fs::remove_file(s.x.dir.join("phone.json")).unwrap();
    let next = with(&s.w);
    next.started("ws://127.0.0.1:2/v1");
    let bad = s.folder(json!({ "command": ["./not-there"] }));
    let p = json!({ "path": bad });
    next.call(&app("a"), "extension.install", p).unwrap();
    let is = || next.lock().all["phone"].is;
    until("failed", || is() == Is::Failed);
    std::thread::sleep(Duration::from_millis(200));
    assert!(is() == Is::Failed && next.lock().all["phone"].record.app == "a");
    let log = super::log::last(&next.dir, "phone", 1000);
    assert!(log.iter().all(|l| !l.text.contains("version 2")), "{log:?}");
}

#[test]
fn the_same_again_mends_one_whose_folder_is_gone() {
    let s = Scene::new(FAST);
    let folder = s.folder(json!({}));
    s.install(&app("a"), &folder).unwrap();
    s.kid();
    s.x.stop();
    // the daemon ended while it was being removed
    std::fs::remove_dir_all(s.x.dir.join("phone")).unwrap();
    let next = with(&s.w);
    next.started("ws://127.0.0.1:2/v1");
    let p = json!({ "path": folder, "ifChanged": true });
    next.call(&app("a"), "extension.install", p).unwrap();
    s.kid();
    next.stop();
}

#[test]
fn its_token_is_not_in_what_it_answers_as_it_stops() {
    let s = Scene::new(FAST);
    s.install(&app("a"), &s.folder(json!({}))).unwrap();
    let kid = s.kid();
    s.hello(&kid, 7);
    let why = Failure::internal(format!("no: {}", kid.token()));
    s.w.out.refuse.lock().unwrap().insert(7, Some(why));
    s.call(&app("a"), "extension.stop", json!({ "name": "phone" }))
        .unwrap();
    let log = log(&s);
    assert!(log.iter().any(|l| l.contains("it failed as it stopped: ")));
    assert!(log.iter().all(|l| !l.contains(kid.token())), "{log:?}");
}

/// Installs `n` of app `who` that run and never answer.
fn silent(s: &Scene, who: &str, n: u64) -> Vec<Kid> {
    let one = |i| {
        let name = format!("{who}-{i}");
        s.install(&app(who), &s.folder(json!({ "name": name })))
            .unwrap();
        let kid = s.kid();
        let conn = 100 + i;
        s.w.out.refuse.lock().unwrap().insert(conn, None);
        let Who { app, kind, grants } = s.x.hello(&name, kid.token()).unwrap();
        s.x.came(&Caller {
            conn,
            app,
            kind,
            grants,
        });
        kid
    };
    (0..n).map(one).collect()
}

const FINISH: Duration = Duration::from_millis(500);

#[test]
fn many_that_do_not_finish_keep_the_daemon_no_longer_than_one() {
    let s = Scene::new(Times {
        finish: FINISH,
        ..FAST
    });
    let _kids = silent(&s, "a", 9);
    let x = &s.x;
    std::thread::scope(|t| {
        for i in 0..8 {
            let p = json!({ "name": format!("a-{i}") });
            t.spawn(move || x.call(&app("a"), "extension.stop", p));
        }
        std::thread::sleep(FINISH / 4);
        let began = Instant::now();
        x.stop();
        let took = began.elapsed();
        assert!(took < 5 * FINISH, "{took:?}");
    });
}

#[test]
fn an_app_whose_extensions_do_not_finish_does_not_hold_up_another() {
    let s = Scene::new(Times {
        finish: FINISH,
        ..FAST
    });
    s.install(
        &app("b"),
        &s.folder(json!({ "name": "other", "autostart": false })),
    )
    .unwrap();
    let _kids = silent(&s, "a", 10);
    let x = &s.x;
    std::thread::scope(|t| {
        for i in 0..10 {
            let p = json!({ "name": format!("a-{i}") });
            t.spawn(move || x.call(&app("a"), "extension.stop", p));
        }
        std::thread::sleep(FINISH / 4);
        let began = Instant::now();
        x.call(&app("b"), "extension.start", json!({ "name": "other" }))
            .unwrap();
        let took = began.elapsed();
        assert!(took < 5 * FINISH, "{took:?}");
    });
}

/// A stop that is under way as a newer daemon takes over.
#[test]
fn what_is_being_stopped_does_not_go_on_after_an_update() {
    let s = Scene::new(Times {
        finish: FINISH,
        ..FAST
    });
    let _kids = silent(&s, "a", 1);
    let name = json!({ "name": "a-0" });
    std::thread::scope(|t| {
        t.spawn(|| s.call(&app("a"), "extension.stop", name).unwrap());
        until("the stop", || s.x.lock().all["a-0"].record.off);
        s.x.makes_room();
    });
    s.x.stop();
    let next = with(&s.w);
    next.started("ws://127.0.0.1:2/v1");
    assert!(next.lock().all["a-0"].is == Is::Stopped);
}

/// Nothing is left that needs it, or its version that does is back.
#[test]
fn the_start_at_login_goes_and_comes_back_with_what_needs_it() {
    static ON: Mutex<bool> = Mutex::new(false);
    let login: System = (
        || Ok(*ON.lock().unwrap()),
        |on| {
            *ON.lock().unwrap() = on;
            Ok(())
        },
    );
    let starts = || *ON.lock().unwrap();
    let s = Scene::new(FAST);
    s.x.stop();
    let new = || {
        let x = Extensions::with(s.w.ctx(), FAST, Some(login));
        x.started("ws://127.0.0.1:1/v1");
        x
    };
    let x = new();
    let install = |manifest| {
        let p = json!({ "path": s.folder(manifest) });
        x.call(&app("a"), "extension.install", p).unwrap()
    };
    install(json!({ "version": "1" }));
    let kid = s.kid();
    let Who {
        app: name,
        kind,
        grants,
    } = x.hello("phone", kid.token()).unwrap();
    x.came(&Caller {
        conn: 7,
        app: name,
        kind,
        grants,
    });
    assert!(starts());
    // one that doesn't need it, and fails
    install(json!({ "version": "2", "autostart": false, "command": ["./not-there"] }));
    until("the version before", || version(&x).0 == "1");
    s.kid();
    let list = x.call(&cli(9), "extension.list", json!({})).unwrap();
    assert!(starts() && list["extensions"][0]["startsAtLogin"] == true);
    // its app was removed, and the daemon ended before it came to this
    x.stop();
    s.w.out.apps.lock().unwrap().remove("a");
    let x = new();
    assert!(!starts() && !s.w.home.join(crate::autostart::PARTS).exists());
    x.stop();
}
