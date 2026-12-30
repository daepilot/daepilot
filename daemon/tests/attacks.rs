//! What goes wrong between the parts, tried on the real binary in a temporary home.

mod common;

use common::{Client, Home, kind, wait_for};
use daepilot::server::files;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};

const ALL: [&str; 5] = ["run", "folder", "process", "extension", "remote"];

struct Running {
    child: Child,
    home: Home,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run() -> Running {
    let home = Home::new();
    std::fs::write(home.0.join("consent"), "allow").unwrap();
    let agents = home.0.join("agents");
    std::fs::create_dir(&agents).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_daepilot"))
        .args(["daemon", "run"])
        .env("DAEPILOT_HOME", &home.0)
        .env("DAEPILOT_CONSENT", home.0.join("consent"))
        .env("DAEPILOT_AGENTS", agents)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let r = Running { child, home };
    wait_for("daemon.json", || files::read_info(&r.home.0).is_some());
    r
}

/// A program that does nothing until it is ended.
fn endless() -> Vec<&'static str> {
    if cfg!(windows) {
        vec!["ping", "-n", "1000", "127.0.0.1"]
    } else {
        vec!["sleep", "1000"]
    }
}

fn extension(home: &Home, name: &str) -> Value {
    let dir = home.0.join(format!("source-{name}"));
    std::fs::create_dir_all(&dir).unwrap();
    let m = json!({ "name": name, "version": "1", "command": endless(), "autostart": true });
    std::fs::write(dir.join("daepilot.json"), m.to_string()).unwrap();
    json!({ "path": dir })
}

#[test]
fn a_web_page_gets_no_connection() {
    let d = run();
    for origin in [
        "Origin: https://evil.example\r\n",
        "origin: null\r\n",
        "ORIGIN:http://127.0.0.1\r\n",
        "Origin: \r\n",
        "X: y\r\nOrigin: http://localhost\r\nHost: evil.example\r\n",
    ] {
        assert!(Client::to(d.home.port(), origin).is_err(), "{origin:?}");
    }
    // a form, or `fetch` without a preflight
    for first in ["POST /v1", "GET /v1", "GET /daemon.token", "OPTIONS /v1"] {
        let mut s = TcpStream::connect(("127.0.0.1", d.home.port())).unwrap();
        s.set_read_timeout(Some(common::MAX)).unwrap();
        let ask = format!(
            "{first} HTTP/1.1\r\nHost: evil.example\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\n{{}}"
        );
        s.write_all(ask.as_bytes()).unwrap();
        let mut got = String::new();
        let _ = s.read_to_string(&mut got);
        assert!(!got.contains(" 200 ") && !got.contains(" 101 ") && !got.contains("Allow-Origin"));
    }
}

#[test]
fn an_app_finds_nothing_of_another() {
    let d = run();
    let mut a = d.home.app("a", json!(ALL));
    let mut b = d.home.app("b", json!(ALL));
    let mut none = d.home.app("none", json!([]));
    a.call(
        "process.start",
        json!({ "name": "p", "command": endless() }),
    )
    .unwrap();
    a.call("extension.install", extension(&d.home, "x"))
        .unwrap();
    let up = a
        .call(
            "approval.ask",
            json!({ "tool": "T", "input": {}, "canAlways": false }),
        )
        .unwrap();
    let id = up["approval"]["id"].clone();
    for (method, params) in [
        ("process.get", json!({ "name": "p" })),
        ("process.open", json!({ "name": "p" })),
        ("process.write", json!({ "name": "p", "b64": "" })),
        ("process.kill", json!({ "name": "p" })),
        ("process.stop", json!({ "name": "p" })),
        ("extension.log", json!({ "name": "x" })),
        ("extension.call", json!({ "name": "x", "method": "m" })),
        ("extension.stop", json!({ "name": "x" })),
        ("extension.start", json!({ "name": "x" })),
        ("extension.remove", json!({ "name": "x" })),
        ("approval.answer", json!({ "id": id, "choice": "allow" })),
        ("approval.wait", json!({ "id": id, "waitMs": 0 })),
        ("approval.withdraw", json!({ "id": id })),
        ("device.remove", json!({ "id": "x" })),
        ("task.get", json!({ "id": "t0000000000000000" })),
        ("task.cancel", json!({ "id": "../a/t0000000000000000" })),
    ] {
        assert_eq!(
            b.call(method, params.clone()),
            kind("not_found"),
            "{method}"
        );
        assert_eq!(none.call(method, params), kind("forbidden"), "{method}");
    }
    assert_eq!(
        b.call("extension.install", extension(&d.home, "x")),
        kind("exists")
    );
    for list in [
        "process.list",
        "extension.list",
        "approval.list",
        "task.list",
        "device.list",
    ] {
        let all = b.call(list, json!({})).unwrap();
        let empty = all.as_object().unwrap().values().all(|v| *v == json!([]));
        assert!(empty, "{list}: {all}");
    }
    for own in [
        "app.list",
        "app.remove",
        "daemon.stop",
        "task.all",
        "task.usage",
        "task.stop",
        "process.count",
    ] {
        assert_eq!(
            b.call(own, json!({ "app": "a", "id": "x" })),
            kind("forbidden"),
            "{own}"
        );
    }
    // the daemon's own home is no folder for a task
    for folder in [
        d.home.0.clone(),
        d.home.0.join("tasks"),
        d.home.0.join("clients"),
    ] {
        let _ = std::fs::create_dir(&folder);
        let r = b.call("task.run", json!({ "prompt": "x", "folder": folder }));
        assert_eq!(r, kind("invalid"));
    }
}

#[test]
fn a_name_does_not_pretend() {
    let d = run();
    let hidden = ["a\u{202e}b", "a\u{200b}", "a\nb", "\u{3164}", ""];
    let own = ["daepilot", " Daepilot ", "\u{201d} daepilot"];
    for name in hidden.into_iter().chain(own) {
        let mut p = d.home.register_params("a", json!([]));
        p["name"] = json!(name);
        let r = d.home.connect().call("app.register", p);
        assert_eq!(r, kind("invalid"), "{name:?}");
    }
    assert!(!d.home.0.join("asked").exists());
}

/// The user allows it again, with less than before.
#[test]
fn what_an_app_lost_ends() {
    let d = run();
    let mut a = d.home.app("a", json!(["process", "extension"]));
    let p = json!({ "name": "p", "command": endless(), "keep": true });
    a.call("process.start", p).unwrap();
    a.call("extension.install", extension(&d.home, "x"))
        .unwrap();
    let mut cli = d.home.cli();
    let busy = |cli: &mut Client| cli.call("process.count", json!({})).unwrap()["running"].clone();
    assert_eq!(busy(&mut cli), json!({ "a": 1 }));
    d.home.register("a", json!([]));
    assert_eq!(busy(&mut cli), json!({}));
    let all = cli.call("extension.list", json!({})).unwrap();
    assert_eq!(all["extensions"][0]["state"], "stopped");
    assert_eq!(
        cli.call("extension.start", json!({ "name": "x" })).unwrap()["extension"]["state"],
        "stopped"
    );
    d.home.register("a", json!(["extension"]));
    let all = cli.call("extension.list", json!({})).unwrap();
    assert_eq!(all["extensions"][0]["state"], "starting");

    // and all of it with the app
    let mut a = d.home.app("a", json!(["process", "extension"]));
    let p = json!({ "name": "p", "command": endless(), "keep": true });
    a.call("process.start", p).unwrap();
    let its = |end: &str| d.home.0.join("extensions").join(format!("x{end}"));
    assert!(its("").exists() && its(".data").exists());
    cli.call("app.remove", json!({ "app": "a" })).unwrap();
    assert!(a.ended());
    assert_eq!(busy(&mut cli), json!({}));
    let all = cli.call("extension.list", json!({})).unwrap();
    assert_eq!(all["extensions"], json!([]));
    wait_for("its folders to go", || {
        !its("").exists() && !its(".data").exists()
    });
}

/// Whatever the folder it was told to live in lets others do.
#[cfg(windows)]
#[test]
fn nobody_else_reads_its_files() {
    let d = run();
    let mut a = d.home.app("a", json!(ALL));
    a.call("extension.install", extension(&d.home, "x"))
        .unwrap();
    let access = |path: &std::path::Path| {
        let out = Command::new("icacls").arg(path).output().unwrap();
        String::from_utf8_lossy(&out.stdout).matches(":(").count()
    };
    let mut left: Vec<_> = std::fs::read_dir(&d.home.0)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            !["consent", "agents", "source-x"]
                .iter()
                .any(|own| p.ends_with(own))
        })
        .collect();
    assert!(left.len() > 6);
    while let Some(path) = left.pop() {
        // the user, the system, administrators
        assert_eq!(access(&path), 3, "{}", path.display());
        if path.is_dir() {
            left.extend(std::fs::read_dir(path).unwrap().flatten().map(|e| e.path()));
        }
    }
}
