//! `daepilot install` with the real program, and copies of it that say they are another version, in temporary homes.

mod common;
#[path = "common/place.rs"]
mod place;

use common::{Client, wait_for};
use daepilot::server::{VERSION, files};
use place::{EXE, Place, like, mine, said};
use serde_json::json;
use std::io::Read;
use std::process::Stdio;
use std::time::{Duration, Instant};

/// The code the daemon ends a connection with.
fn goodbye(mut c: Client) -> u16 {
    let mut got = vec![];
    // Windows may end it with an error after the last byte
    let _ = c.socket.read_to_end(&mut got);
    match got.as_slice() {
        [.., 0x88, 2, a, b] => u16::from_be_bytes([*a, *b]),
        _ => panic!("no close frame: {got:?}"),
    }
}

/// A command that runs until it's killed.
fn endless() -> Vec<&'static str> {
    if cfg!(windows) {
        vec!["cmd", "/q", "/k"]
    } else {
        vec!["sh", "-c", "read x"]
    }
}

#[test]
fn installed_once_and_only_replaced_by_a_newer_one() {
    let p = Place::new();
    let (old, new) = (like("0.0.", "1"), like("9.9.", "9"));
    p.install(&p.program(&old));
    assert_eq!(said(&p.installed()), old);
    let written = || {
        std::fs::metadata(p.installed())
            .unwrap()
            .modified()
            .unwrap()
    };
    let before = written();
    p.install(&p.program(&old));
    assert_eq!(written(), before);
    p.install(&mine());
    assert_eq!(said(&p.installed()), VERSION);
    p.install(&p.program(&new));
    for older in [mine(), p.program(&old)] {
        p.install(&older);
        assert_eq!(said(&p.installed()), new);
    }
    assert_eq!(p.files(), [EXE]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(p.installed())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }
    // none was started
    assert!(files::read_info(&p.home.0).is_none());
}

#[test]
fn a_newer_one_takes_the_place_of_an_idle_daemon() {
    let p = Place::new();
    let old = like("0.0.", "1");
    p.install(&p.program(&old));
    // the installed program itself runs: Windows can't replace it
    p.run(&p.installed(), &["daemon", "start"]);
    assert_eq!(p.info().version, old);
    let c = p.home.app("one", json!([]));
    p.install(&mine());
    // it waited for the new one
    let now = p.info();
    assert_eq!(now.version, VERSION);
    // the client hears that another daemon comes
    assert_eq!(goodbye(c), 1012);
    assert_eq!(said(&p.installed()), VERSION);
    // once more, or by an older one: nothing changes
    p.install(&mine());
    p.install(&p.program(&old));
    assert_eq!(p.info(), now);
    // what was replaced goes when it can: by now, or at the next start
    wait_for("the leftovers to go", || {
        p.install(&mine());
        p.files() == [EXE]
    });
}

#[test]
fn a_busy_daemon_goes_on_until_it_is_idle() {
    let p = Place::new();
    let old = like("0.0.", "1");
    p.install(&p.program(&old));
    p.run(&p.installed(), &["daemon", "start"]);
    let before = p.info();
    let mut c = p.home.app("one", json!(["process"]));
    let start = |name: &str| json!({ "name": name, "command": endless(), "keep": true });
    c.call("process.start", start("a")).unwrap();
    let begun = Instant::now();
    p.install(&mine());
    assert!(begun.elapsed() < Duration::from_secs(10), "it waited");
    // another app goes on with it, new work included
    let mut two = p.home.app("two", json!(["process"]));
    two.call("process.start", start("b")).unwrap();
    let status = two.call("daemon.status", json!({})).unwrap();
    assert_eq!(status["draining"], false);
    c.call("process.kill", json!({ "name": "a" })).unwrap();
    assert_eq!(
        two.call("process.get", json!({ "name": "b" })).unwrap()["process"]["running"],
        true
    );
    assert_eq!(p.info(), before);
    two.call("process.kill", json!({ "name": "b" })).unwrap();
    p.runs(VERSION);
    assert_eq!(goodbye(two), 1012);
    // (it says so after `daemon.json` is there)
    let starts = || p.home.log().matches("started: pid").count();
    wait_for("the second start", || starts() >= 2);
    assert_eq!(starts(), 2);
}

/// The older one was being started while the newer was installed, so the install found none to tell.
#[test]
fn an_older_daemon_hears_of_a_newer_program_that_came_first() {
    let p = Place::new();
    let old = like("0.0.", "1");
    p.install(&mine());
    p.run(&p.program(&old), &["daemon", "start"]);
    assert_eq!(p.info().version, old);
    // as a client does next
    let said = p.run(&p.installed(), &["daemon", "start"]);
    let now = p.info();
    assert_eq!(now.version, VERSION);
    assert!(said.contains(&format!("pid {}", now.pid)), "{said}");
    // one that isn't installed starts nothing in the place of another
    p.run(&p.installed(), &["daemon", "stop"]);
    p.run(&p.program(&old), &["daemon", "start"]);
    p.run(&mine(), &["daemon", "start"]);
    assert_eq!(p.info().version, old);
}

/// The daemon crashes after the newer program came and before it could take over.
#[test]
fn a_crash_in_between() {
    let p = Place::new();
    let old = like("0.0.", "1");
    p.install(&p.program(&old));
    let mut daemon = p
        .command(&p.installed(), &["daemon", "run"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    p.runs(&old);
    let mut c = p.home.app("one", json!(["process"]));
    let start = json!({ "name": "a", "command": endless() });
    c.call("process.start", start).unwrap();
    p.install(&mine());
    assert_eq!(p.info().version, old);
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    p.run(&p.installed(), &["daemon", "start"]);
    assert_eq!(p.info().version, VERSION);
}

/// Many at once, of three versions, and some of them end in the middle of it.
#[test]
fn installs_at_once_and_cut_off() {
    let p = Place::new();
    let (old, new) = (like("0.0.", "1"), like("9.9.", "9"));
    let programs = [p.program(&old), mine(), p.program(&new)];
    for round in 0..4u64 {
        let mut all: Vec<_> = (0..6)
            .map(|i| {
                let mut c = p.command(&programs[i % 3], &["install"]);
                c.stdout(Stdio::null()).stderr(Stdio::null());
                c.spawn().unwrap()
            })
            .collect();
        // wherever each of them is by then
        std::thread::sleep(Duration::from_millis(round * 40));
        for child in all.iter_mut().skip(3) {
            let _ = child.kill();
        }
        for (i, mut child) in all.into_iter().enumerate() {
            assert!(child.wait().unwrap().success() || i >= 3);
        }
        assert_eq!(said(&p.installed()), new);
        std::fs::remove_file(p.installed()).unwrap();
    }
    p.install(&mine());
    assert_eq!(p.files(), [EXE]);
}

#[test]
fn a_stop_by_the_user_is_told_from_an_end() {
    let p = Place::new();
    for args in [
        &["daemon", "stop"][..],
        &["daemon", "stop", "--when-idle"][..],
    ] {
        p.run(&mine(), &["daemon", "start"]);
        let c = p.home.app("one", json!([]));
        p.run(&mine(), args);
        assert_eq!(goodbye(c), daepilot_protocol::CLOSE_STOPPED);
        assert!(!files::lock_held(&p.home.0));
    }
}

/// Apps that aren't connected at that moment, and an install at work, read it in a file.
#[test]
fn a_stop_by_the_user_is_left_in_a_file() {
    let p = Place::new();
    let file = files::stopped_file(&p.home.0);
    p.run(&mine(), &["daemon", "start"]);
    assert!(!file.exists());
    p.run(&mine(), &["daemon", "stop"]);
    assert!(file.exists());
    // whoever starts it means it
    p.run(&mine(), &["daemon", "start"]);
    assert!(!file.exists());

    // a crash isn't a stop, but the user may stop it before an app starts it again
    crash(p.info().pid);
    wait_for("the end", || !files::lock_held(&p.home.0));
    assert!(!file.exists());
    let stop = p.command(&mine(), &["daemon", "stop"]).output().unwrap();
    assert!(!stop.status.success() && file.exists());

    // making room isn't one either
    std::fs::remove_file(&file).unwrap();
    let old = like("0.0.", "1");
    p.run(&p.program(&old), &["daemon", "start"]);
    p.install(&mine());
    assert_eq!(p.info().version, VERSION);
    assert!(!file.exists());
}

#[test]
fn all_of_it_goes_when_it_is_uninstalled() {
    let p = Place::new();
    let home = &p.home.0;
    let refused = |mut c: std::process::Command| !c.output().unwrap().status.success();
    let nothing = p.run(&mine(), &["uninstall", "--yes"]);
    assert!(nothing.contains("there is no daepilot"), "{nothing}");
    p.install(&mine());
    p.run(&p.installed(), &["daemon", "start"]);
    p.home.register("one", json!(["process"]));
    for dir in ["clients", "tasks/one", "extensions/x"] {
        std::fs::create_dir_all(home.join(dir)).unwrap();
        std::fs::write(home.join(dir).join("f"), "").unwrap();
    }
    std::fs::write(home.join("mine.txt"), "").unwrap();
    // without a yes, and nobody to ask
    assert!(refused(p.command(&p.installed(), &["uninstall"])));
    assert!(files::lock_held(home));

    // by the installed program itself, with what isn't daepilot's left alone
    let temp = common::Home::new();
    let mut c = p.command(&p.installed(), &["uninstall", "--yes"]);
    // GetTempPath looks at TMP first
    let done = c.env("TMP", &temp.0).output().unwrap();
    let said = String::from_utf8(done.stdout).unwrap();
    assert!(
        done.status.success() && said.contains("What else"),
        "{said}"
    );
    let mut left: Vec<_> = std::fs::read_dir(home)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, ["consent", "mine.txt"]);

    // an app brings it again
    p.install(&mine());
    p.run(&mine(), &["daemon", "start"]);
    for f in left {
        std::fs::remove_file(home.join(f)).unwrap();
    }
    p.run(&mine(), &["uninstall", "--yes"]);
    assert!(!home.exists());
}

/// A daemon this test started, by its id.
fn crash(pid: u32) {
    let pid = pid.to_string();
    let args = if cfg!(windows) {
        vec!["taskkill", "/f", "/pid", &pid]
    } else {
        vec!["kill", "-9", &pid]
    };
    let mut c = std::process::Command::new(args[0]);
    assert!(c.args(&args[1..]).output().unwrap().status.success());
}

/// Also when a newer one was to take its place.
#[test]
fn a_stop_by_the_user_wins_over_an_update() {
    let p = Place::new();
    let old = like("0.0.", "1");
    p.install(&p.program(&old));
    p.run(&p.installed(), &["daemon", "start"]);
    let mut c = p.home.app("one", json!(["process"]));
    let start = json!({ "name": "a", "command": endless() });
    c.call("process.start", start).unwrap();
    p.install(&mine());
    p.run(&mine(), &["daemon", "stop"]);
    let log = p.home.log();
    assert_eq!(log.matches("started: pid").count(), 1, "{log}");
    assert!(!files::lock_held(&p.home.0));
}

#[test]
fn an_automated_run_changes_no_autostart() {
    let p = Place::new();
    let o = p.command(&mine(), &["autostart", "on"]).output().unwrap();
    assert!(!o.status.success());
    assert!(p.run(&mine(), &["autostart", "status"]).contains("doesn't"));
}

/// What Windows runs at login: it finds its home by where it is.
#[cfg(windows)]
#[test]
fn the_launcher_starts_the_daemon_of_its_home() {
    let p = Place::new();
    p.install(&mine());
    let launcher = p.home.0.join("bin").join("daepilotw.exe");
    std::fs::copy(concat!(env!("OUT_DIR"), "/daepilotw.exe"), &launcher).unwrap();
    let mut c = p.command(&launcher, &[]);
    assert!(c.env_remove("DAEPILOT_HOME").status().unwrap().success());
    assert_eq!(p.info().version, VERSION);
}
