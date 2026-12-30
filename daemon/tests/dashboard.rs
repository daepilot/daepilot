//! The dashboard and the command line's views, with the real binary in a temporary home.

mod common;

use common::{Home, kind, wait_for};
use daepilot::server::files;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};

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

fn daepilot(home: &Home, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_daepilot"));
    c.args(args)
        .env("DAEPILOT_HOME", &home.0)
        .env("DAEPILOT_CONSENT", home.0.join("consent"))
        .stdin(Stdio::null());
    c
}

fn run() -> Running {
    let home = Home::new();
    std::fs::write(home.0.join("consent"), "allow").unwrap();
    let child = daepilot(&home, &["daemon", "run"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let r = Running { child, home };
    wait_for("daemon.json", || files::read_info(&r.home.0).is_some());
    r
}

fn says(home: &Home, args: &[&str]) -> String {
    let out = daepilot(home, args).output().unwrap();
    String::from_utf8([out.stdout, out.stderr].concat())
        .unwrap()
        .trim()
        .into()
}

/// One request; `head` are more header lines. The status and the whole answer.
fn http(port: u16, first: &str, head: &str, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(common::MAX)).unwrap();
    let ask = format!(
        "{first} HTTP/1.1\r\n{head}Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    s.write_all(ask.as_bytes()).unwrap();
    let mut got = vec![];
    let _ = s.read_to_end(&mut got);
    let got = String::from_utf8_lossy(&got).into_owned();
    let status = got.split(' ').nth(1).and_then(|n| n.parse().ok());
    (status.unwrap_or(0), got)
}

struct Page {
    port: u16,
    token: String,
}

/// The port and the key of an address.
fn parts(url: &str) -> (u16, String) {
    let rest = url.strip_prefix("http://127.0.0.1:").expect(url);
    let (port, key) = rest.split_once("/#").unwrap();
    (port.parse().unwrap(), key.into())
}

fn own(port: u16) -> String {
    format!("Host: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\n")
}

fn enter(port: u16, key: &str) -> (u16, Value) {
    let body = json!({ "key": key }).to_string();
    let (status, got) = http(port, "POST /api/enter", &own(port), &body);
    (status, json_of(&got))
}

fn json_of(answer: &str) -> Value {
    let body = answer.split_once("\r\n\r\n").map_or("", |(_, b)| b);
    serde_json::from_str(body).unwrap_or(Value::Null)
}

impl Page {
    fn open(home: &Home) -> Page {
        let (port, key) = parts(&says(home, &["open", "--url"]));
        let (status, got) = enter(port, &key);
        assert_eq!(status, 200);
        let token = got["token"].as_str().unwrap().into();
        Page { port, token }
    }

    fn call(&self, method: &str, params: Value) -> (u16, Value) {
        let head = format!("{}Authorization: Bearer {}\r\n", own(self.port), self.token);
        let first = format!("POST /api/{method}");
        let (status, got) = http(self.port, &first, &head, &params.to_string());
        (status, json_of(&got))
    }
}

#[test]
fn a_key_works_once_and_opens_nothing_else() {
    let d = run();
    let (port, key) = parts(&says(&d.home, &["open", "--url"]));
    assert_ne!(port, d.home.port());
    assert_eq!(enter(port, "x").0, 401);
    let (status, got) = enter(port, &key);
    assert_eq!(status, 200);
    assert_eq!(enter(port, &key).0, 401);
    // a second one is another way into the same page
    let (again, other) = parts(&says(&d.home, &["open", "--url"]));
    assert_eq!(again, port);
    assert_ne!(other, key);

    let token = got["token"].as_str().unwrap();
    let page = |head: &str| http(port, "POST /api/overview", head, "{}").0;
    let bearer = format!("Authorization: Bearer {token}\r\n");
    assert_eq!(page(&format!("{}{bearer}", own(port))), 200);
    assert_eq!(page(&own(port)), 401);
    let key = format!("Authorization: Bearer {key}\r\n");
    assert_eq!(page(&format!("{}{key}", own(port))), 401);
    // another page of the browser, and another site whose name leads here
    let host = format!("Host: 127.0.0.1:{port}\r\n");
    assert_eq!(page(&format!("{host}{bearer}")), 403);
    for origin in ["https://evil.example", "null", "http://127.0.0.1:1"] {
        assert_eq!(
            page(&format!("{host}Origin: {origin}\r\n{bearer}")),
            403,
            "{origin}"
        );
    }
    let evil = "Host: evil.example\r\nOrigin: http://evil.example\r\n";
    assert_eq!(page(&format!("{evil}{bearer}")), 403);
    assert_eq!(http(port, "GET /", evil, "").0, 403);
    // neither the key, the token nor the daemon's own is in the log
    let log = d.home.log();
    assert!(!log.contains(token) && !log.contains(&other));
}

#[test]
fn it_serves_its_own_files_only() {
    let d = run();
    let (port, _) = parts(&says(&d.home, &["open", "--url"]));
    let host = format!("Host: localhost:{port}\r\n");
    for (path, has) in [
        ("/", "<!doctype html>"),
        ("/page.js", "overview"),
        ("/page.css", "body"),
        ("/tokens.css", "--warn"),
        ("/parts.css", ".btn"),
        ("/logo.png", "image/png\r\n"),
        ("/fonts/PretendardVariable.woff2", "font/woff2\r\n"),
    ] {
        let (status, got) = http(port, &format!("GET {path}"), &host, "");
        assert!(status == 200 && got.contains(has), "{path}");
        for rule in [
            "default-src 'none'",
            "frame-ancestors 'none'",
            "no-store",
            "nosniff",
        ] {
            assert!(got.contains(rule), "{path}: {rule}");
        }
    }
    for first in [
        "GET /daemon.token",
        "GET /../daemon.token",
        "GET /api/overview",
        "POST /",
        "PUT /page.js",
        "GET",
    ] {
        assert_eq!(http(port, first, &host, "").0, 404, "{first}");
    }
    let long = "x".repeat(5000);
    assert_eq!(http(port, "POST /api/enter", &own(port), &long).0, 413);
    // and the daemon's own port is no web server
    let (status, _) = http(d.home.port(), "GET /", &host, "");
    assert_eq!(status, 404);
}

#[test]
fn what_it_shows_and_ends() {
    let d = run();
    let token = d.home.register("one", json!(["run", "process"]));
    let mut app = d.home.connect();
    app.hello("one", &token).unwrap();
    // it waits for its input, on every system
    let start = json!({ "name": "secret", "command": ["sort"] });
    app.call("process.start", start).unwrap();
    let page = Page::open(&d.home);
    let (status, all) = page.call("overview", json!({}));
    assert_eq!(status, 200);
    let one = &all["apps"][0];
    assert_eq!(
        (&one["app"], &one["connected"]),
        (&json!("one"), &json!(true))
    );
    assert_eq!(one["programs"], 1);
    assert!(!all.to_string().contains("secret"));
    assert_eq!(
        all["remote"],
        json!({ "enabled": false, "lan": false, "relay": null })
    );
    let nothing = [&all["tasks"], &all["usage"], &all["devices"]];
    assert_eq!(nothing, [&json!([]); 3]);
    // the command line sees the same
    let seen: Value = serde_json::from_str(&says(&d.home, &["status", "--json"])).unwrap();
    assert_eq!(
        (&seen["running"], &seen["apps"]),
        (&json!(true), &all["apps"])
    );

    // only what ends something, and nothing an app could want
    for no in [
        "remote.enable",
        "remote.invite",
        "extension.install",
        "app.register",
        "dashboard.open",
        "task.run",
        "process.start",
        "app.list",
    ] {
        assert_eq!(page.call(no, json!({})).0, 404, "{no}");
    }
    let (status, no) = page.call("task.stop", json!({ "id": "t1" }));
    assert_eq!((status, &no["kind"]), (400, &json!("not_found")));
    assert_eq!(page.call("app.remove", json!({ "app": "one" })).0, 200);
    assert!(app.ended());
    assert_eq!(page.call("overview", json!({})).1["apps"], json!([]));
    assert_eq!(page.call("daemon.stop", json!({})).0, 200);
    wait_for("the end", || files::read_info(&d.home.0).is_none());
    assert!(files::stopped_file(&d.home.0).exists());
    wait_for("the lock", || !files::lock_held(&d.home.0));
    assert!(TcpStream::connect(("127.0.0.1", page.port)).is_err());
    assert_eq!(says(&d.home, &["status", "--json"]), r#"{"running":false}"#);
    assert_eq!(says(&d.home, &["status"]), "the daemon isn't running");
}

#[test]
fn an_app_opens_it_without_a_way_in() {
    let d = run();
    let mut app = d.home.app("one", json!([]));
    let answer = app.call("dashboard.open", json!({})).unwrap();
    // it isn't told where
    assert_eq!(answer, json!({}));
    let url = std::fs::read_to_string(d.home.0.join("browsed")).unwrap();
    let (port, key) = parts(&url);
    // pressed twice, it opens once
    app.call("dashboard.open", json!({})).unwrap();
    assert_eq!(
        std::fs::read_to_string(d.home.0.join("browsed")).unwrap(),
        url
    );
    assert_eq!(enter(port, &key).0, 200);
    // what looks over all apps isn't for one of them
    for no in ["task.all", "task.usage", "process.count", "app.list"] {
        assert_eq!(app.call(no, json!({})), kind("forbidden"), "{no}");
    }
    assert_eq!(
        app.call("task.stop", json!({ "id": "t1" })),
        kind("forbidden")
    );
}
