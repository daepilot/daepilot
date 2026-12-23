//! `daepilot install` with the real program, and copies of it that say they are another version, in temporary homes.

mod common;

use common::{Client, Home, wait_for};
use daepilot::server::{VERSION, files};
use serde_json::json;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const EXE: &str = if cfg!(windows) {
    "daepilot.exe"
} else {
    "daepilot"
};

fn mine() -> PathBuf {
    env!("CARGO_BIN_EXE_daepilot").into()
}

/// As long as `VERSION`, and older (`0.0.1`) or newer (`9.9.9`) than any real one.
fn like(start: &str, digit: &str) -> String {
    format!("{start}{}", digit.repeat(VERSION.len() - start.len()))
}

/// Homes whose daemons are stopped at the end, and the programs to install there.
struct Place {
    home: Home,
    programs: Home,
}

impl Place {
    fn new() -> Place {
        let p = Place {
            home: Home::new(),
            programs: Home::new(),
        };
        std::fs::write(p.home.0.join("consent"), "allow").unwrap();
        p
    }

    /// This program, but with another version number in it.
    fn program(&self, version: &str) -> PathBuf {
        let path = self.programs.0.join(format!("{version}-{EXE}"));
        if path.exists() {
            return path;
        }
        let mut bytes = std::fs::read(mine()).unwrap();
        let (from, to) = (VERSION.as_bytes(), version.as_bytes());
        assert_eq!(from.len(), to.len());
        let mut at = 0;
        while let Some(i) = bytes[at..].windows(from.len()).position(|w| w == from) {
            bytes[at + i..at + i + from.len()].copy_from_slice(to);
            at += i + from.len();
        }
        std::fs::write(&path, bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
        }
        #[cfg(target_os = "macos")]
        assert!(
            Command::new("codesign")
                .args(["-f", "-s", "-"])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(said(&path), version);
        path
    }

    fn command(&self, program: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(program);
        c.args(args)
            .env("DAEPILOT_HOME", &self.home.0)
            // no dialog, whoever starts the daemon
            .env("DAEPILOT_CONSENT", self.home.0.join("consent"))
            .stdin(Stdio::null());
        c
    }

    fn run(&self, program: &Path, args: &[&str]) -> String {
        let o: Output = self.command(program, args).output().unwrap();
        let err = String::from_utf8(o.stderr).unwrap();
        assert!(o.status.success(), "{args:?}: {err}");
        assert_eq!(err, "");
        String::from_utf8(o.stdout).unwrap().trim().into()
    }

    fn install(&self, program: &Path) {
        let said = self.run(program, &["install"]);
        assert_eq!(Path::new(&said), self.installed());
    }

    fn installed(&self) -> PathBuf {
        self.home.0.join("bin").join(EXE)
    }

    fn info(&self) -> files::Info {
        files::read_info(&self.home.0).expect("daemon.json")
    }

    /// Until the daemon that runs is of this version.
    fn runs(&self, version: &str) {
        wait_for(&format!("daemon {version}"), || {
            files::read_info(&self.home.0).is_some_and(|i| i.version == version)
        });
    }

    fn files(&self) -> Vec<String> {
        let all = std::fs::read_dir(self.home.0.join("bin")).unwrap();
        all.map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let out = self.command(&mine(), &["daemon", "stop"]).output();
        drop(out);
        wait_for("the daemon to go", || !files::lock_held(&self.home.0));
    }
}

/// The version a program says it has.
fn said(program: &Path) -> String {
    let o = Command::new(program).arg("--version").output().unwrap();
    let text = String::from_utf8(o.stdout).unwrap();
    text.trim().strip_prefix("daepilot ").unwrap().into()
}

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
    let log = p.home.log();
    assert_eq!(log.matches("started: pid").count(), 2, "{log}");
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
