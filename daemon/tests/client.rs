//! The Rust client with the real program: installed, started, replaced and stopped, in temporary homes.

mod common;
#[path = "common/place.rs"]
mod place;

use common::{MAX, wait_for};
use daepilot::server::{VERSION, files};
use daepilot_client::protocol::{End, Grant, ProcessStart, Terminal};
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
    app_called("one", p, program)
}

fn app_called(id: &str, p: &Place, program: Option<PathBuf>) -> (Client, Arc<Mutex<Vec<Link>>>) {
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
        ..Options::new(id, id, "1", &[Grant::Process])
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

    // and something new starts it, or a button
    p.run(&mine(), &["daemon", "stop"]);
    wait_for("the end", || !c.connected());
    let e = c.wait(START);
    assert!(matches!(e, Err(Error::NoDaemon(_))), "{e:?}");
    c.retry();
    c.wait(START).unwrap();
    p.run(&mine(), &["daemon", "stop"]);
    wait_for("the end", || !c.connected());
    let e = c.start(&endless("a"), Box::new(|_| {}), Box::new(|_| {}));
    assert!(matches!(e, Err(Error::Offline(_))), "{e:?}");
    wait_for("the client", || c.connected());
    c.close();
}

/// Whichever comes first: both are connected at their first try, and the newer daemon is the one that stays.
#[test]
fn two_apps_of_different_versions_at_the_same_moment() {
    let old = like("0.0.", "1");
    let rounds = std::env::var("TEST_ROUNDS").map_or(3, |r| r.parse().unwrap());
    for round in 0..rounds {
        let p = Place::new();
        let both = [("a", p.program(&old)), ("b", mine())];
        let both = both.map(|(id, program)| app_called(id, &p, Some(program)));
        for (i, (c, told)) in both.iter().enumerate() {
            let first = c.wait(START);
            assert!(
                first.is_ok(),
                "round {round}, app {i}: {first:?}, {:?}\n{}",
                told.lock().unwrap(),
                p.home.log()
            );
        }
        p.runs(VERSION);
        for (c, _) in &both {
            wait_for("the client to come along", || c.connected());
            c.close();
        }
        let starts = p.home.log().matches("started: pid").count();
        assert!(starts <= 2, "round {round}: {}", p.home.log());
    }
}

/// How often it found that the user had stopped the daemon.
fn tries(told: &Mutex<Vec<Link>>) -> usize {
    let stopped =
        |l: &&Link| matches!(l, Link::Down(Error::NoDaemon(why)) if why.contains("stopped"));
    told.lock().unwrap().iter().filter(stopped).count()
}

/// Not a test: a process that is asked to end. It says so and ends with 3, or takes no notice.
#[cfg(windows)]
#[test]
fn asked() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    static ASKED: AtomicBool = AtomicBool::new(false);
    unsafe extern "system" fn heard(_: u32) -> i32 {
        ASKED.store(true, Ordering::SeqCst);
        1
    }
    let Ok(how) = std::env::var("DAEPILOT_TEST_ASKED") else {
        return;
    };
    // SAFETY: the handler only sets a flag
    unsafe { SetConsoleCtrlHandler(Some(heard), 1) };
    println!("READY");
    while !(ASKED.load(Ordering::SeqCst) && how == "polite") {
        std::thread::sleep(Duration::from_millis(5));
    }
    println!("GOODBYE");
    std::process::exit(3);
}

#[test]
fn a_process_that_is_asked_to_end_can_tidy_up_first() {
    let p = Place::new();
    let (c, _) = app(&p, Some(mine()));
    c.wait(START).unwrap();
    let run = |how: &str, terminal: Option<Terminal>, batch: bool| {
        let command = if cfg!(windows) && !batch {
            let me = std::env::current_exe().unwrap();
            json!([me, "--exact", "asked", "--nocapture"])
        } else if cfg!(windows) {
            // as `npm.cmd` and the like
            let batch = p.home.0.join("run.cmd");
            let me = std::env::current_exe().unwrap();
            let line = format!("@\"{}\" --exact asked --nocapture", me.display());
            std::fs::write(&batch, line).unwrap();
            json!([batch])
        } else {
            let ends = "trap 'echo GOODBYE; exit 3' TERM HUP";
            let deaf = "trap '' TERM HUP";
            let first = if how == "polite" { ends } else { deaf };
            json!([
                "/bin/sh",
                "-c",
                format!("{first}; echo READY; while :; do sleep 0.05; done")
            ])
        };
        let start = json!({ "name": how, "command": command, "env": { "DAEPILOT_TEST_ASKED": how }, "terminal": terminal });
        let (said, exit) = (Arc::new(Mutex::new(vec![])), Arc::new(Mutex::new(None)));
        let (s, e) = (said.clone(), exit.clone());
        let p = c
            .start(
                &serde_json::from_value(start).unwrap(),
                Box::new(move |o| s.lock().unwrap().extend(o.data)),
                Box::new(move |x| *e.lock().unwrap() = Some(x)),
            )
            .unwrap();
        let says = |word: &str| String::from_utf8_lossy(&said.lock().unwrap()).contains(word);
        wait_for("the process", || says("READY"));
        let max = if how == "polite" {
            MAX
        } else {
            Duration::from_millis(300)
        };
        let now = p.stop(max).unwrap();
        assert!(!now.running && now.tree_gone == Some(true));
        wait_for("the exit", || exit.lock().unwrap().is_some());
        let exit = exit.lock().unwrap().take().unwrap();
        assert_eq!(exit.end, now.end);
        (exit.end.unwrap(), exit.code, says("GOODBYE"))
    };
    for terminal in [None, Some(Terminal { cols: 80, rows: 24 })] {
        assert_eq!(
            run("polite", terminal.clone(), false),
            (End::Stopped, Some(3), true)
        );
        let (end, _, said) = run("deaf", terminal, false);
        assert_eq!((end, said), (End::Killed, false));
    }
    assert_eq!(run("polite", None, true), (End::Stopped, Some(3), true));
    c.close();
}

/// It lost the daemon in a crash, and wasn't there when the user stopped the next one.
#[test]
fn a_stop_holds_for_a_client_that_was_not_connected() {
    let p = Place::new();
    let (c, told) = app(&p, Some(mine()));
    c.wait(START).unwrap();
    std::fs::write(files::stopped_file(&p.home.0), "").unwrap();
    kill(p.info().pid);
    wait_for("three tries", || tries(&told) >= 3);
    assert!(!files::lock_held(&p.home.0));
    // an app that is started is something new
    let (other, _) = app(&p, Some(mine()));
    other.wait(START).unwrap();
    wait_for("the client", || c.connected());
    c.close();
    other.close();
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
