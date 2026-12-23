//! The real `daepilot` binary on Linux and macOS: signals, starting apart from who starts it, file modes, a home that
//! can't be written.
#![cfg(unix)]

mod common;

use common::{Client, Home, wait_for};
use daepilot::env;
use daepilot::server::files;
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn sh(home: &Home, script: &str) -> Command {
    let mut c = Command::new("/bin/sh");
    c.args(["-c", script, "sh", env!("CARGO_BIN_EXE_daepilot")])
        .env("DAEPILOT_HOME", &home.0)
        .stdin(Stdio::null());
    c
}

fn started(script: &str) -> (Home, Child) {
    let home = Home::new();
    fs::write(home.0.join("consent"), "allow").unwrap();
    let child = sh(&home, script)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("daemon.json", || files::read_info(&home.0).is_some());
    (home, child)
}

const RUN: &str = r#"exec "$1" daemon run --consent "$DAEPILOT_HOME/consent""#;

fn signal(pid: u32, signal: i32) -> bool {
    // SAFETY: a plain call; 0 only asks
    unsafe { libc::kill(pid as i32, signal) == 0 }
}

fn process(c: &mut Client, more: Value) -> u32 {
    let mut p = json!({ "name": "p", "command": ["sleep", "60"], "keep": true });
    p.as_object_mut()
        .unwrap()
        .extend(more.as_object().unwrap().clone());
    let r = c.call("process.start", p).unwrap();
    r["process"]["pid"].as_u64().unwrap() as u32
}

#[test]
fn a_signal_ends_it_in_order() {
    for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        let (home, mut daemon) = started(RUN);
        let mut c = home.app("one", json!(["process"]));
        let pid = process(&mut c, json!({}));
        assert!(signal(daemon.id(), s));
        assert!(daemon.wait().unwrap().success(), "signal {s}");
        assert!(files::read_info(&home.0).is_none() && !files::lock_held(&home.0));
        wait_for("its process to go", || !signal(pid, 0));
    }
}

/// Its pipes are gone, but a program that doesn't use them, or has left, wouldn't notice.
#[cfg(target_os = "linux")]
#[test]
fn what_a_killed_daemon_left_is_ended_by_the_next() {
    let (home, mut daemon) = started(RUN);
    let mut c = home.app("one", json!(["process"]));
    let left = home.0.join("left");
    let script = r#"(setsid sh -c 'echo $$ >"$0"; exec sleep 60' "$0" &); exec sleep 60"#;
    let command = json!(["sh", "-c", script, left]);
    let pid = process(&mut c, json!({ "command": command }));
    let read = || fs::read_to_string(&left).ok()?.trim().parse::<u32>().ok();
    wait_for("the one that left", || read().is_some());
    let other = read().unwrap();

    // a daemon of another home, and of a copy of this one
    let copy = Home::new();
    for f in ["daemon.lock", "daemon.json"] {
        fs::copy(home.0.join(f), copy.0.join(f)).unwrap();
    }
    assert!(signal(daemon.id(), libc::SIGKILL));
    daemon.wait().unwrap();
    let start = |home: &Home| {
        let said = sh(
            home,
            r#"DAEPILOT_CONSENT="$DAEPILOT_HOME/consent" "$1" daemon start"#,
        )
        .output()
        .unwrap();
        assert!(said.status.success(), "{said:?}");
        files::read_info(&home.0).unwrap().pid
    };
    let second = start(&copy);
    assert!(signal(pid, 0) && signal(other, 0));

    let next = start(&home);
    // (this process is their parent no more: init waits for them)
    wait_for("both to go", || !signal(pid, 0) && !signal(other, 0));
    assert!(home.log().contains("the daemon before this one"));
    for (home, pid) in [(&home, next), (&copy, second)] {
        assert!(signal(pid, libc::SIGTERM));
        wait_for("it to stop", || !files::lock_held(&home.0));
    }
}

/// A script's background jobs have Ctrl+C ignored, `nohup` a closed terminal.
#[test]
fn what_was_ignored_before_it_started() {
    let (home, mut daemon) = started(&format!("trap '' INT QUIT HUP CHLD; {RUN}"));
    let mut c = home.app("one", json!(["process"]));
    assert!(signal(daemon.id(), libc::SIGHUP));
    // a program it starts takes Ctrl+C again
    let pid = process(&mut c, json!({}));
    assert!(signal(pid, libc::SIGINT));
    wait_for("the process to go", || !signal(pid, 0));
    // and its exit code is known
    process(
        &mut c,
        json!({ "name": "q", "command": ["sh", "-c", "exit 4"] }),
    );
    wait_for("the exit code", || {
        let q = c.call("process.get", json!({ "name": "q" })).unwrap();
        q["process"]["exitCode"] == 4
    });
    assert!(signal(daemon.id(), libc::SIGINT));
    assert!(daemon.wait().unwrap().success());
}

#[test]
fn more_connections_than_files_at_first() {
    let (home, mut daemon) = started(&format!("ulimit -Sn 40; {RUN}"));
    let token = home.register("one", json!([]));
    let mut all: Vec<Client> = (0..60).map(|_| home.connect()).collect();
    assert!(all.iter_mut().all(|c| c.hello("one", &token).is_ok()));
    signal(daemon.id(), libc::SIGTERM);
    daemon.wait().unwrap();
}

#[test]
fn started_apart_from_who_starts_it() {
    let home = Home::new();
    // 9: a pipe that whoever runs `start` didn't close for it
    let mut out = sh(
        &home,
        r#"exec 9>&1; DAEPILOT_CONSENT="$DAEPILOT_HOME/consent" "$1" daemon start >/dev/null"#,
    );
    let said = out.process_group(0).output().unwrap();
    assert!(said.status.success(), "{said:?}");
    let pid = files::read_info(&home.0).unwrap().pid;
    // SAFETY: only asks
    assert_eq!(unsafe { libc::getsid(pid as i32) }, pid as i32);
    assert!(signal(pid, libc::SIGTERM));
    wait_for("it to stop", || !files::lock_held(&home.0));
    assert!(files::read_info(&home.0).is_none());
}

/// What it prints on the way is passed over, and what it leaves in the background holds nobody up.
#[test]
fn the_shell_tells_the_environment_of_the_user() {
    const RC: &str = "echo hello; sleep 5 & read -r x\n\
        export PATH=\"/nvm/bin:$PATH\" KEY='two\nlines' DAEPILOT_HOME=/another\n\
        [ -n \"$VSCODE_RESOLVING_ENVIRONMENT\" ] || exec tmux\n";
    let home = Home::new();
    for name in [".bash_profile", ".zshrc"] {
        fs::write(home.0.join(name), RC).unwrap();
    }
    let me = Path::new(env!("CARGO_BIN_EXE_daepilot"));
    let own = || {
        vec![
            ("HOME".into(), home.0.clone().into()),
            ("LANG".into(), "C".into()),
        ]
    };
    let long = Duration::from_secs(30);
    let ask = |shell: &Path, max| env::ask(shell, me, own(), &home.0, max);
    for shell in ["/bin/bash", "/bin/zsh"].map(Path::new) {
        if !shell.exists() {
            continue;
        }
        let began = Instant::now();
        let all = ask(shell, long).expect("an answer");
        assert!(began.elapsed() < long);
        let of = |name: &str| {
            let it = all.iter().find(|(k, _)| k == name);
            it.map(|(_, v)| v.to_str().unwrap()).unwrap_or_default()
        };
        assert!(
            of("PATH").starts_with("/nvm/bin:/"),
            "{shell:?}: {}",
            of("PATH")
        );
        assert_eq!((of("KEY"), of("LANG")), ("two\nlines", "C"));
    }
    let sh = |name: &str, text: &str| {
        let path = home.0.join(name);
        // by another process: what a test beside this one starts right now would hold a file of ours open
        let write = r#"printf '%s' "$1" > "$2" && chmod +x "$2""#;
        let mut c = Command::new("/bin/sh");
        c.args(["-c", write, "sh", text]).arg(&path);
        assert!(c.status().unwrap().success());
        path
    };
    let deaf = sh("deaf", "#!/bin/sh\nsleep 60\n");
    assert_eq!(ask(&deaf, Duration::from_millis(200)), None);
    assert_eq!(ask(&sh("other", "#!/bin/sh\necho hi\n"), long), None);
    assert_eq!(ask(&home.0.join("none"), long), None);
    // nothing of it stays: there may be secrets in it
    let left = fs::read_dir(&home.0).unwrap();
    let names = left.map(|f| f.unwrap().file_name().into_string().unwrap());
    assert!(!names.into_iter().any(|n| n.starts_with("daemon.")));
}

/// The first terminal a session's leader opens can become its own; the daemon would end with it.
#[cfg(target_os = "linux")]
#[test]
fn a_terminal_doesnt_become_the_daemons_own() {
    let (home, mut daemon) = started(&RUN.replace("exec", "exec setsid"));
    let pid = files::read_info(&home.0).unwrap().pid;
    let mut c = home.app("one", json!(["process"]));
    let terminal = json!({ "terminal": { "cols": 80, "rows": 24 } });
    process(&mut c, terminal);
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    // "… state ppid pgrp session tty_nr"
    let mut after = stat.rsplit_once(')').unwrap().1.split_whitespace();
    assert_eq!(after.nth(4), Some("0"));
    signal(pid, libc::SIGTERM);
    daemon.wait().unwrap();
}

#[test]
fn nothing_is_open_to_others_whatever_the_umask() {
    let (home, mut daemon) = started(&format!("umask 0; {RUN}"));
    // a relay that isn't there: the key is made all the same
    let relay = json!({ "relay": "ws://127.0.0.1:1", "lan": false });
    let mut c = home.app("one", json!(["remote"]));
    c.call("remote.enable", relay).unwrap();
    for f in [
        "daemon.json",
        "daemon.token",
        "daemon.lock",
        "daemon.log",
        "apps.json",
        "devices.json",
        "remote.key",
    ] {
        let mode = fs::metadata(home.0.join(f)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{f}");
    }
    signal(daemon.id(), libc::SIGTERM);
    daemon.wait().unwrap();
}

/// No dialog can come up in this test: there is no screen to show it on, and no program that would.
#[cfg(target_os = "linux")]
#[test]
fn without_a_screen_every_question_is_a_no() {
    let home = Home::new();
    let mut c = sh(&home, r#"PATH= exec "$1" daemon run"#);
    c.env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY");
    let mut daemon = c
        .stderr(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("daemon.json", || files::read_info(&home.0).is_some());
    let asked = home
        .connect()
        .call("app.register", home.register_params("one", json!([])));
    let status = sh(&home, r#"exec "$1" daemon status"#).output().unwrap();
    signal(daemon.id(), libc::SIGTERM);
    daemon.wait().unwrap();
    assert_eq!(asked, common::kind("consent_denied"));
    let status = String::from_utf8(status.stdout).unwrap();
    assert!(status.contains("nobody can be asked"), "{status}");
    assert!(home.log().contains("nobody can be asked"));
}

#[test]
fn a_home_that_cant_be_written_is_told() {
    // SAFETY: only asks
    if unsafe { libc::geteuid() } == 0 {
        return eprintln!("root may write anywhere: skipped");
    }
    let home = Home::new();
    fs::set_permissions(&home.0, fs::Permissions::from_mode(0o500)).unwrap();
    let [run, start] =
        ["run", "start"].map(|c| sh(&home, &format!(r#""$1" daemon {c}"#)).output().unwrap());
    fs::set_permissions(&home.0, fs::Permissions::from_mode(0o700)).unwrap();
    for said in [run, start] {
        let text = String::from_utf8_lossy(&said.stderr);
        assert!(
            !said.status.success() && text.contains("ermission denied"),
            "{text}"
        );
    }
}
