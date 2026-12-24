//! The client against a daemon: the fake, or a real one (`DAEPILOT_BIN=… cargo test -p daepilot-client`).

use daepilot_client::protocol::{
    ApprovalAsk, Choice, End, ErrorKind, Grant, ProcessStart, Terminal,
};
use daepilot_client::testing::{TestDaemon, refused, wait};
use daepilot_client::{
    Client, Error, Exit, From, Link, OnExit, OnOutput, Options, Output, Reason, own_env,
};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

const SOON: Duration = Duration::from_secs(20);

fn command(script: &str) -> Vec<String> {
    let words: &[&str] = if cfg!(windows) {
        &["cmd", "/v:on", "/q", "/c", script]
    } else {
        &["sh", "-c", script]
    };
    words.iter().map(|w| w.to_string()).collect()
}

fn piped(name: &str, script: &str) -> ProcessStart {
    serde_json::from_value(json!({ "name": name, "command": command(script) })).unwrap()
}

/// Reads a line, says it back, until its input ends or a line says "end".
fn echo(name: &str) -> ProcessStart {
    piped(
        name,
        if cfg!(windows) {
            "for /l %i in (1,1,100000) do (set L=& set /p L=& (if \"!L!\"==\"end\" exit 7) & (if defined L echo got !L!) & (if not defined L exit 0))"
        } else {
            "while read L; do [ \"$L\" = end ] && exit 7; echo got $L; done"
        },
    )
}

fn shell(name: &str) -> ProcessStart {
    let command = if cfg!(windows) {
        vec!["cmd".into(), "/q".into()]
    } else {
        vec!["sh".into()]
    };
    ProcessStart {
        command,
        terminal: Some(Terminal { cols: 80, rows: 24 }),
        ..piped(name, "")
    }
}

/// What a process said, per stream, and how it ended.
#[derive(Clone)]
struct Heard {
    out: Arc<Mutex<[Vec<u8>; 2]>>,
    exit: Arc<Mutex<Option<Exit>>>,
}

fn listen() -> (Heard, OnOutput, OnExit) {
    let heard = Heard {
        out: Arc::default(),
        exit: Arc::default(),
    };
    let (o, e) = (heard.out.clone(), heard.exit.clone());
    let on_output = move |o_: Output| o.lock().unwrap()[o_.stream].extend(o_.data);
    let on_exit = move |x| *e.lock().unwrap() = Some(x);
    (heard, Box::new(on_output), Box::new(on_exit))
}

impl Heard {
    fn text(&self, stream: usize) -> String {
        String::from_utf8_lossy(&self.out.lock().unwrap()[stream]).into_owned()
    }
    fn says(&self, what: &str) -> bool {
        wait(|| self.text(0).contains(what))
    }
    fn exit(&self) -> Exit {
        assert!(
            wait(|| self.exit.lock().unwrap().is_some()),
            "no exit; it said {:?}",
            self.text(0)
        );
        self.exit.lock().unwrap().clone().unwrap()
    }
}

#[test]
fn the_user_is_asked_once_and_the_token_is_kept() {
    let d = TestDaemon::start("consent");
    let first = d.client("app");
    first.close();
    let second = d.client("app");
    let status: Value = second.call("daemon.status", json!({}), SOON).unwrap();
    assert_eq!(status["protocol"], 1);
    assert_eq!(d.asked(), 1);
    // a token the daemon doesn't take: the user is asked again, and the new one replaces it
    second.close();
    std::fs::write(d.home.join("clients/app.token"), "stale").unwrap();
    d.client("app").close();
    assert_eq!(d.asked(), 2);
    d.client("app").close();
}

/// Tests run at once, and may well take their daemon from the same function.
#[test]
fn two_test_daemons_of_one_name_are_apart() {
    let (one, two) = (TestDaemon::start("same"), TestDaemon::start("same"));
    let (c, other) = (one.client("app"), two.client("app"));
    let (_, o, e) = listen();
    c.start(&echo("p"), o, e).unwrap();
    assert_eq!((c.processes().unwrap().len(), one.asked()), (1, 1));
    assert_eq!((other.processes().unwrap().len(), two.asked()), (0, 1));
    c.close();
    other.close();
}

/// Two running copies of one app: the one whose token is replaced takes up the new one instead of asking again.
#[test]
fn a_token_another_copy_of_the_app_replaced_is_read_again() {
    let d = TestDaemon::start("copies");
    let first = d.client("app");
    let file = d.home.join("clients/app.token");
    let old = std::fs::read_to_string(&file).unwrap();
    // the second registers again, by another name: the daemon closes the first one's connection
    std::fs::write(&file, "stale").unwrap();
    let options = Options {
        name: "Renamed".into(),
        ..d.options("app")
    };
    let second = Client::new(options, |_, _| {});
    second.wait(SOON).unwrap();
    assert_ne!(std::fs::read_to_string(&file).unwrap(), old);
    for c in [&first, &second] {
        assert!(wait(|| c.connected() && c.processes().is_ok()));
    }
    assert_eq!(d.asked(), 2);
    first.close();
    second.close();
}

#[test]
fn copies_that_connect_at_once_are_one_question() {
    let d = TestDaemon::start("at-once");
    // (a real daemon before the one that knows of this asks each, but lets them all in too)
    let once = |asked| assert!(d.real() || d.asked() == asked, "{}", d.asked());
    let all: Vec<_> = (0..8)
        .map(|_| Client::new(d.options("app"), |_, _| {}))
        .collect();
    for c in &all {
        c.wait(SOON).unwrap();
        c.tasks().unwrap();
    }
    once(1);
    all.iter().for_each(Client::close);

    std::fs::remove_dir_all(d.home.join("clients")).unwrap();
    d.remove("app");
    let copies: Vec<_> = (0..4)
        .map(|_| {
            let mut c = Command::new(std::env::current_exe().unwrap());
            c.args(["a_copy", "--exact"]).envs(d.env()).env(COPY, "1");
            c.stdout(Stdio::null()).spawn().unwrap()
        })
        .collect();
    for mut c in copies {
        assert!(c.wait().unwrap().success());
    }
    once(2);
    let left = std::fs::read_dir(d.home.join("clients")).unwrap();
    assert_eq!(left.count(), 1);
}

const COPY: &str = "DAEPILOT_TEST_COPY";

/// Not a test: another process of the app.
#[test]
fn a_copy() {
    if std::env::var_os(COPY).is_none() {
        return;
    }
    let grants = [Grant::Run, Grant::Folder, Grant::Process];
    let c = Client::new(Options::new("app", "app", "1.0.0", &grants), |_, _| {});
    c.wait(SOON).unwrap();
    c.tasks().unwrap();
    // the others may be about to ask
    std::thread::sleep(Duration::from_secs(2));
    c.wait(SOON).unwrap();
}

#[test]
fn a_token_that_another_copy_gets_meanwhile_is_used() {
    let d = TestDaemon::start("meanwhile");
    d.client("app").close();
    let file = d.home.join("clients/app.token");
    let token = std::fs::read_to_string(&file).unwrap();
    std::fs::remove_file(&file).unwrap();
    let options = Options {
        check: Some(Arc::new(move |_| {
            std::fs::write(&file, &token).unwrap();
            Ok(())
        })),
        ..d.options("app")
    };
    let c = Client::new(options, |_, _| {});
    c.wait(SOON).unwrap();
    assert_eq!(d.asked(), 1);
    c.close();
}

#[test]
fn an_app_that_the_user_removed_asks_again_when_it_wants_something_not_before() {
    let d = TestDaemon::start("removed");
    d.client("app").close();
    // with a token from before
    let c = d.client("app");
    let task = c.run("hi").unwrap();
    task.result().unwrap();
    d.remove("app");
    assert!(wait(|| !c.connected()));
    let removed = |e: Error| {
        assert_eq!(e.kind(), Some(ErrorKind::Unauthorized), "{e}");
        assert_eq!(e.reason(), Some(Reason::Removed));
    };
    removed(c.wait(SOON).unwrap_err());
    removed(c.tasks().unwrap_err());
    removed(c.error().unwrap());
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(d.asked(), 1);
    c.run("hi").unwrap();
    assert_eq!(d.asked(), 2);

    // what doesn't wait asks too, and this time it asked itself before
    d.remove("app");
    assert!(wait(|| c.error().is_some_and(|e| e.reason().is_some())));
    let e = c.start(&echo("p"), Box::new(|_| {}), Box::new(|_| {}));
    assert!(matches!(e, Err(Error::Offline(_))));
    c.wait(SOON).unwrap();
    assert_eq!(d.asked(), 3);

    // a no then holds until a button is pressed
    d.remove("app");
    d.consent(false);
    assert!(wait(|| !c.connected()));
    for _ in 0..2 {
        let e = c.run("hi").err().unwrap();
        assert_eq!(e.kind(), Some(ErrorKind::ConsentDenied));
    }
    assert_eq!(d.asked(), 4);
    c.close();
}

#[test]
fn a_removed_app_comes_back_with_the_yes_that_another_copy_got() {
    let d = TestDaemon::start("other-yes");
    let c = d.client("app");
    d.remove("app");
    assert!(wait(|| c.error().is_some_and(|e| e.reason().is_some())));
    let other = d.client("app");
    assert!(wait(|| c.connected()));
    assert_eq!(d.asked(), 2);
    c.close();
    other.close();
}

#[test]
fn a_no_is_not_asked_about_again() {
    let d = TestDaemon::start("denied");
    d.consent(false);
    let (tx, rx) = mpsc::channel();
    let c = Client::new(d.options("app"), move |_, link| drop(tx.send(link)));
    assert_eq!(
        c.wait(SOON).unwrap_err().kind(),
        Some(ErrorKind::ConsentDenied)
    );
    assert_eq!(rx.recv_timeout(SOON).unwrap(), Link::Asking);
    // it goes on trying, with the same answer
    for _ in 0..3 {
        assert!(refused(
            &rx.recv_timeout(SOON).unwrap(),
            ErrorKind::ConsentDenied
        ));
    }
    assert_eq!(d.asked(), 1);
    // why a request fails can be shown to the user
    let e = c.processes().unwrap_err();
    assert!(
        matches!(&e, Error::Offline(why) if why.contains("said no")),
        "{e}"
    );
    let e = c.start(&echo("p"), Box::new(|_| {}), Box::new(|_| {}));
    assert!(matches!(e, Err(Error::Offline(_))));
    assert_eq!(c.error().unwrap().kind(), Some(ErrorKind::ConsentDenied));
    c.close();
}

#[test]
fn a_button_asks_again_after_a_no() {
    let d = TestDaemon::start("again");
    d.consent(false);
    let c = Client::new(d.options("app"), |_, _| {});
    let no = Some(ErrorKind::ConsentDenied);
    assert_eq!(c.wait(SOON).unwrap_err().kind(), no);
    // waiting again isn't asking again
    assert_eq!(c.wait(SOON).unwrap_err().kind(), no);
    assert_eq!(d.asked(), 1);
    c.retry();
    assert_eq!(c.wait(SOON).unwrap_err().kind(), no);
    assert_eq!(d.asked(), 2);
    d.consent(true);
    c.retry();
    c.wait(SOON).unwrap();
    assert_eq!((d.asked(), c.error()), (3, None));
    // nothing to try
    c.retry();
    c.processes().unwrap();
    assert_eq!(d.asked(), 3);
    c.close();
}

#[test]
fn waiting_after_a_drop_is_for_the_next_connection() {
    let mut d = TestDaemon::start("wait");
    let c = d.client("app");
    d.stop();
    assert!(wait(|| !c.connected()));
    assert!(matches!(c.wait(SOON), Err(Error::NoDaemon(_))));
    assert!(matches!(c.error(), Some(Error::NoDaemon(_))));
    d.start_again();
    // not what the last try came to, before there was a daemon
    c.wait(Duration::MAX).unwrap();
    c.processes().unwrap();
    c.offline(true);
    assert!(wait(|| !c.connected()));
    assert_eq!(c.wait(Duration::from_millis(50)), Err(Error::Lost));
    c.offline(false);
    c.wait(SOON).unwrap();
    c.close();
}

#[test]
fn a_piped_process_gets_its_input_and_both_streams_arrive_apart() {
    let d = TestDaemon::start("pipe");
    let c = d.client("app");
    let script = if cfg!(windows) {
        "set /p L=& echo got !L! !T!& echo note 1>&2& exit 4"
    } else {
        "read L; echo got $L $T; echo note 1>&2; exit 4"
    };
    let (heard, o, e) = listen();
    let start = ProcessStart {
        env: [("T".into(), Some("set".into()))].into(),
        ..piped("p", script)
    };
    let p = c.start(&start, o, e).unwrap();
    assert!(p.process.pid.is_some() && p.process.terminal.is_none());
    p.write(b"hello\n").unwrap();
    assert_eq!(
        heard.exit(),
        Exit {
            code: Some(4),
            lost: false,
            end: Some(End::Exited),
        }
    );
    assert!(
        heard.text(0).contains("got hello set"),
        "{:?}",
        heard.text(0)
    );
    assert!(heard.text(1).contains("note") && !heard.text(0).contains("note"));
    // it's still there to be asked about, until it's forgotten
    let after = p.get().unwrap();
    assert!(!after.running && after.exit_code == Some(4));
    p.forget().unwrap();
    assert_eq!(p.get().unwrap_err().kind(), Some(ErrorKind::NotFound));
    c.close();
}

#[test]
fn the_end_of_the_input_reaches_the_process() {
    let d = TestDaemon::start("eof");
    let c = d.client("app");
    let (heard, o, e) = listen();
    let p = c.start(&echo("p"), o, e).unwrap();
    p.write(b"one\n").unwrap();
    assert!(heard.says("got one"));
    p.close_input().unwrap();
    assert!(!heard.exit().lost);
    c.close();
}

#[test]
fn a_command_that_cannot_start_and_a_name_in_use_are_refused() {
    let d = TestDaemon::start("refused");
    let c = d.client("app");
    let (_, o, e) = listen();
    let missing = ProcessStart {
        command: vec!["no-such-program-daepilot".into()],
        ..piped("p", "")
    };
    assert!(matches!(c.start(&missing, o, e), Err(Error::Refused(_))));
    let (heard, o, e) = listen();
    c.start(&echo("p"), o, e).unwrap();
    let other = d.client("app");
    for client in [&c, &other] {
        let (_, o, e) = listen();
        assert_eq!(
            client.start(&echo("p"), o, e).unwrap_err().kind(),
            Some(ErrorKind::Exists)
        );
    }
    // another app doesn't see it
    let stranger = d.client("stranger");
    assert_eq!(
        stranger.process("p").unwrap_err().kind(),
        Some(ErrorKind::NotFound)
    );
    assert!(stranger.processes().unwrap().is_empty());
    c.kill("p").unwrap();
    assert!(!heard.exit().lost);
    [c, other, stranger].iter().for_each(Client::close);
}

/// The connection drops while a process writes: afterwards the app has exactly what the process said.
#[test]
fn output_goes_on_after_a_drop_with_nothing_lost_and_nothing_twice() {
    let d = TestDaemon::start("drop");
    let (tx, links) = mpsc::channel();
    let c = Client::new(d.options("app"), move |_, link| drop(tx.send(link)));
    // (`connected` is true a moment before it is told)
    let up = || while !matches!(links.recv_timeout(SOON).unwrap(), Link::Up { .. }) {};
    c.wait(SOON).unwrap();
    up();
    let count = if cfg!(windows) {
        "for /l %i in (1,1,4000) do @echo line %i"
    } else {
        "i=0; while [ $i -lt 4000 ]; do i=$((i+1)); echo line $i; done"
    };
    let (heard, o, e) = listen();
    c.start(&piped("p", count), o, e).unwrap();
    let (term, o, e) = listen();
    let t = c.start(&shell("t"), o, e).unwrap();
    for n in [300, 3000] {
        assert!(
            wait(|| heard.text(0).lines().count() > n),
            "{:?}",
            heard.text(0).lines().count()
        );
        c.offline(true);
        assert!(wait(|| !c.connected()));
        assert!(matches!(t.write(b"x"), Err(Error::Offline(_))));
        c.offline(false);
        up();
    }
    assert_eq!(
        heard.exit(),
        Exit {
            code: Some(0),
            lost: false,
            end: Some(End::Exited),
        }
    );
    let text = heard.text(0);
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let expected: Vec<String> = (1..=4000).map(|i| format!("line {i}")).collect();
    assert_eq!(lines, expected);
    // the terminal too takes input again, in the order typed
    assert!(wait(|| t.write(b"echo aft").is_ok()));
    t.write(b"er-the-drop\r").unwrap();
    assert!(term.says("after-the-drop"), "{:?}", term.text(0));
    t.kill().unwrap();
    assert_eq!(term.exit().end, Some(End::Killed));
    assert!(!links.try_iter().any(|l| matches!(l, Link::Up { .. })));
    c.close();
}

#[test]
fn a_terminals_output_comes_with_its_size_again_too() {
    let d = TestDaemon::start("sizes");
    let c = d.client("app");
    type Pieces = Vec<(Option<Terminal>, Vec<u8>)>;
    let watch = || {
        let seen: Arc<Mutex<Pieces>> = Arc::default();
        let s = seen.clone();
        let on_output: OnOutput = Box::new(move |o| {
            let mut seen = s.lock().unwrap();
            match seen.last_mut() {
                Some((size, data)) if *size == o.size => data.extend(o.data),
                _ => seen.push((o.size, o.data)),
            }
        });
        (seen, on_output)
    };
    let (seen, o) = watch();
    let t = c.start(&shell("t"), o, Box::new(|_| {})).unwrap();
    let says = |word: &str| {
        t.write(format!("echo {word}\r").as_bytes()).unwrap();
        let said = || {
            let seen = seen.lock().unwrap();
            let last = seen.last().map(|(_, d)| String::from_utf8_lossy(d));
            // typed, then said
            last.is_some_and(|l| l.matches(word).count() > 1)
        };
        assert!(wait(said), "{word}");
    };
    says("small");
    t.resize(120, 40).unwrap();
    says("large");
    let other = d.client("app");
    let (again, o) = watch();
    let (_, _, e) = listen();
    other.open("t", From::Oldest, o, e).unwrap();
    assert!(wait(|| *again.lock().unwrap() == *seen.lock().unwrap()));
    let sizes: Vec<_> = again
        .lock()
        .unwrap()
        .iter()
        .map(|(s, _)| s.clone())
        .collect();
    let size = |cols, rows| Some(Terminal { cols, rows });
    assert_eq!(sizes, [size(80, 24), size(120, 40)]);
    t.kill().unwrap();
    c.close();
    other.close();
}

#[test]
fn another_window_hears_of_the_apps_processes() {
    let d = TestDaemon::start("windows");
    let (c, other, stranger) = (d.client("app"), d.client("app"), d.client("stranger"));
    let (tx, told) = mpsc::channel();
    other.on_process(move |p| tx.send(p.clone()).unwrap());
    let (tx, never) = mpsc::channel();
    stranger.on_process(move |p| tx.send(p.clone()).unwrap());
    let (_, o, e) = listen();
    let t = c.start(&shell("t"), o, e).unwrap();
    let p = told.recv_timeout(SOON).unwrap();
    assert!(p.name == "t" && p.id == t.process.id && p.running);
    t.resize(120, 40).unwrap();
    let size = told.recv_timeout(SOON).unwrap().terminal.unwrap();
    assert_eq!((size.cols, size.rows), (120, 40));
    t.kill().unwrap();
    let p = told.recv_timeout(SOON).unwrap();
    assert_eq!((p.running, p.end), (false, Some(End::Killed)));
    assert!(never.try_recv().is_err());
    for c in [c, other, stranger] {
        c.close();
    }
}

#[test]
fn a_command_gets_the_apps_own_environment_and_a_line_for_cmd_its_quotes() {
    let d = TestDaemon::start("env");
    let c = d.client("app");
    let (heard, o, e) = listen();
    // on Windows with the names it keeps for itself, `=C:` and the like
    let mut env = own_env();
    env.insert("OWN".into(), "of the app".into());
    let line = if cfg!(windows) {
        r#"echo "%OWN%" && echo "two  words""#
    } else {
        r#"echo "\"$OWN\"" && echo '"two  words"'"#
    };
    let start = ProcessStart {
        base_env: Some(env),
        ..ProcessStart::new("p", command(line))
    };
    c.start(&start, o, e).unwrap();
    assert_eq!(heard.exit().code, Some(0));
    let said = heard.text(0);
    assert!(
        said.contains(r#""of the app""#) && said.contains(r#""two  words""#),
        "{said}"
    );
    c.close();
}

#[test]
fn a_process_is_asked_to_end() {
    let d = TestDaemon::start("asked");
    let c = d.client("app");
    let (heard, o, e) = listen();
    let p = c.start(&echo("p"), o, e).unwrap();
    let now = p.stop(SOON).unwrap();
    assert_eq!((now.running, now.end), (false, Some(End::Stopped)));
    assert_eq!(heard.exit().end, Some(End::Stopped));
    // it has ended: nothing more to ask for
    assert_eq!(p.stop(SOON).unwrap().end, Some(End::Stopped));
    c.close();
}

/// Its name may be another's by then, started by another window.
#[test]
fn a_process_that_ended_does_not_end_the_next_of_its_name() {
    let d = TestDaemon::start("next");
    let (c, other) = (d.client("app"), d.client("app"));
    let (heard, o, e) = listen();
    let before = c.start(&echo("p"), o, e).unwrap();
    before.write(b"end\n").unwrap();
    assert_eq!(heard.exit().code, Some(7));
    let (heard, o, e) = listen();
    let now = other.start(&echo("p"), o, e).unwrap();
    let gone = Some(ErrorKind::NotFound);
    assert_eq!(before.stop(SOON).unwrap_err().kind(), gone);
    assert_eq!(before.kill().unwrap_err().kind(), gone);
    assert_eq!(before.get().unwrap_err().kind(), gone);
    before.write(b"end\n").unwrap();
    before.close_input().unwrap();
    now.write(b"still\n").unwrap();
    assert!(heard.says("got still"));
    assert!(now.get().unwrap().running);
    now.kill().unwrap();
    c.close();
    other.close();
}

#[test]
fn a_stopped_daemon_says_that_it_ended_the_process() {
    let mut d = TestDaemon::start("stopped");
    let c = d.client("app");
    let (heard, o, e) = listen();
    c.start(&echo("p"), o, e).unwrap();
    d.stop();
    let exit = heard.exit();
    assert_eq!((exit.lost, exit.end), (false, Some(End::Daemon)));
    c.close();
}

#[test]
fn prompts_are_listed_the_oldest_first() {
    let d = TestDaemon::start("oldest");
    let c = d.client("app");
    let ask = |i: usize| ApprovalAsk {
        tool: format!("tool {i}"),
        input: json!({}),
        can_always: false,
        context: Value::Null,
    };
    let asked: Vec<_> = (0..8).map(|i| c.ask(&ask(i)).unwrap()).collect();
    assert_eq!(c.approvals().unwrap(), asked);
    c.close();
}

/// Both ended while the client was away: one with an exit code to tell, one forgotten.
#[test]
fn what_ended_meanwhile_is_told_after_a_drop() {
    let d = TestDaemon::start("meanwhile");
    let c = d.client("app");
    let (ended, o, e) = listen();
    c.start(
        &ProcessStart {
            keep: true,
            ..echo("ended")
        },
        o,
        e,
    )
    .unwrap();
    let (gone, o, e) = listen();
    c.start(
        &ProcessStart {
            keep: true,
            ..echo("gone")
        },
        o,
        e,
    )
    .unwrap();
    c.offline(true);
    let other = d.client("app");
    let (seen, o, e) = listen();
    let p = other.open("ended", From::Oldest, o, e).unwrap();
    // one line at a time: cmd reads ahead and drops what is after the first
    p.write(b"last\n").unwrap();
    assert!(seen.says("got last"));
    p.write(b"end\n").unwrap();
    assert_eq!(seen.exit().code, Some(7));
    other.kill("gone").unwrap();
    assert!(wait(|| !other.process("gone").unwrap().running));
    other
        .call::<Value>("process.forget", json!({ "name": "gone" }), SOON)
        .unwrap();
    c.offline(false);
    assert_eq!(
        ended.exit(),
        Exit {
            code: Some(7),
            lost: false,
            end: Some(End::Exited),
        }
    );
    assert!(ended.text(0).contains("got last"));
    assert_eq!(
        gone.exit(),
        Exit {
            code: None,
            lost: true,
            end: None,
        }
    );
    c.close();
    other.close();
}

#[test]
fn a_kept_process_waits_for_the_next_run_of_the_app_and_others_do_not() {
    let d = TestDaemon::start("keep");
    let first = d.client("app");
    let (heard, o, e) = listen();
    let p = first
        .start(
            &ProcessStart {
                keep: true,
                ..echo("kept")
            },
            o,
            e,
        )
        .unwrap();
    p.write(b"before\n").unwrap();
    assert!(heard.says("got before"));
    let (_, o, e) = listen();
    first.start(&echo("not-kept"), o, e).unwrap();
    let closed = Instant::now();
    first.close();
    let second = d.client("app");
    let running = |name: &str| second.process(name).is_ok_and(|p| p.running);
    assert!(running("not-kept"));
    assert!(wait(|| !running("not-kept")));
    assert!(closed.elapsed() > d.lease() / 2, "ended at once");
    let left = second.process("kept").unwrap();
    assert!(left.running && left.attached == 0 && left.pid == p.process.pid);
    // from now on, or all there is
    let (new, o, e) = listen();
    let again = second.open("kept", From::Now, o, e).unwrap();
    again.write(b"after\n").unwrap();
    assert!(new.says("got after"));
    assert!(!new.text(0).contains("before"));
    let third = d.client("app");
    let (all, o, e) = listen();
    third.open("kept", From::Oldest, o, e).unwrap();
    assert!(all.says("got after") && all.text(0).contains("got before"));
    again.kill().unwrap();
    assert!(!new.exit().lost && !all.exit().lost);
    second.close();
    third.close();
}

#[test]
fn a_kill_while_offline_is_done_at_the_next_connect() {
    let d = TestDaemon::start("offline-kill");
    let (c, other) = (d.client("app"), d.client("app"));
    let (heard, o, e) = listen();
    let kept = ProcessStart {
        keep: true,
        ..echo("p")
    };
    let p = c.start(&kept, o, e).unwrap();
    c.offline(true);
    assert!(wait(|| !c.connected()));
    assert!(p.kill().is_err());
    assert!(other.process("p").unwrap().running);
    c.offline(false);
    heard.exit();
    assert!(!other.process("p").unwrap().running);
    c.close();
    other.close();
}

#[test]
fn processes_are_lost_with_their_daemon_and_the_next_one_is_used() {
    let mut d = TestDaemon::start("gone");
    let mut options = d.options("app");
    // a real one would be started right away again
    options.start = false;
    let c = Client::new(options, |_, _| {});
    c.wait(SOON).unwrap();
    let (heard, o, e) = listen();
    c.start(
        &ProcessStart {
            keep: true,
            ..echo("p")
        },
        o,
        e,
    )
    .unwrap();
    d.stop();
    // a daemon that stops in order ends its processes and says so; one that's just gone can't
    let exit = heard.exit();
    // (on unix a killed process has no code)
    assert!(exit.lost || exit.code.is_some() || cfg!(unix), "{exit:?}");
    assert!(wait(|| !c.connected()));
    let (_, o, e) = listen();
    assert!(matches!(c.start(&echo("p"), o, e), Err(Error::Offline(_))));
    d.start_again();
    assert!(wait(|| c.connected()));
    assert_eq!(d.asked(), 1, "it's registered already");
    let (heard, o, e) = listen();
    c.start(&echo("p"), o, e).unwrap().write(b"end\n").unwrap();
    assert_eq!(heard.exit().code, Some(7));
    c.close();
}

/// Needs the real one: the fake can't be started from a binary.
#[test]
fn a_daemon_is_started_when_none_runs() {
    let mut d = TestDaemon::start("autostart");
    d.client("app").close();
    d.stop();
    if !d.real() {
        return;
    }
    // known to the daemon already, so nobody is asked
    let options = Options {
        start: true,
        ..d.options("app")
    };
    let c = Client::new(options, |_, _| {});
    c.wait(SOON).unwrap();
    let (heard, o, e) = listen();
    c.start(&echo("p"), o, e).unwrap().write(b"end\n").unwrap();
    assert_eq!(heard.exit().code, Some(7));
    c.close();
}

#[test]
fn processes_count_as_ended_when_the_daemon_is_out_of_reach_too_long() {
    let d = TestDaemon::start("away");
    let c = Client::new(
        Options {
            lost_after: Duration::from_millis(400),
            ..d.options("app")
        },
        |_, _| {},
    );
    c.wait(SOON).unwrap();
    let (heard, o, e) = listen();
    c.start(
        &ProcessStart {
            keep: true,
            ..echo("p")
        },
        o,
        e,
    )
    .unwrap();
    c.offline(true);
    assert_eq!(
        heard.exit(),
        Exit {
            code: None,
            lost: true,
            end: None,
        }
    );
    // the daemon still has it: it can be taken up again
    c.offline(false);
    assert!(wait(|| c.connected()));
    let (heard, o, e) = listen();
    c.open("p", From::Oldest, o, e)
        .unwrap()
        .write(b"end\n")
        .unwrap();
    assert_eq!(
        heard.exit(),
        Exit {
            code: Some(7),
            lost: false,
            end: Some(End::Exited),
        }
    );
    c.close();
}

#[test]
fn a_prompt_is_answered_once_from_any_connection_of_the_app() {
    let d = TestDaemon::start("approval");
    let (c, other) = (d.client("app"), d.client("app"));
    let events: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
    let ev = events.clone();
    other.on_event(move |name, params| ev.lock().unwrap().push((name.into(), params.clone())));
    let ask = ApprovalAsk {
        tool: "Bash".into(),
        input: json!({ "command": "ls" }),
        can_always: true,
        context: json!({ "mine": 1 }),
    };
    let a = c.ask(&ask).unwrap();
    assert_eq!(a.ask, ask);
    assert_eq!(
        c.wait_answer(&a.id, Duration::from_millis(50)).unwrap(),
        None
    );
    assert!(wait(|| events.lock().unwrap().iter().any(|(n, p)| n
        == "approval.requested"
        && p["approval"]["id"] == a.id)));
    let (waiting, id) = (c.clone(), a.id.clone());
    let answer = std::thread::spawn(move || waiting.wait_answer(&id, SOON));
    other.answer(&a.id, Choice::Always).unwrap();
    assert_eq!(answer.join().unwrap().unwrap(), Some(Choice::Always));
    assert_eq!(
        c.answer(&a.id, Choice::Deny).unwrap_err().kind(),
        Some(ErrorKind::NotFound)
    );
    assert!(wait(|| events.lock().unwrap().iter().any(|(n, p)| n
        == "approval.resolved"
        && p["choice"] == "always")));
    // nobody waits any more
    let a = c.ask(&ask).unwrap();
    c.withdraw(&a.id).unwrap();
    assert_eq!(
        other.answer(&a.id, Choice::Allow).unwrap_err().kind(),
        Some(ErrorKind::NotFound)
    );
    c.close();
    other.close();
}

#[test]
fn a_callback_that_asks_for_an_answer_fails_instead_of_hanging() {
    let d = TestDaemon::start("callback");
    let c = d.client("app");
    let (tx, rx) = mpsc::channel();
    let (me, said) = (c.clone(), AtomicUsize::new(0));
    let on_output = move |_| {
        if said.fetch_add(1, SeqCst) == 0 {
            let _ = tx.send(me.processes().map(drop));
            // sending is fine
            me.notify("process.write", json!({ "name": "p", "b64": "ZW5kCg==" }))
                .unwrap();
        }
    };
    let (heard, _, e) = listen();
    c.start(&echo("p"), Box::new(on_output), e)
        .unwrap()
        .write(b"hi\n")
        .unwrap();
    assert!(matches!(
        rx.recv_timeout(SOON).unwrap(),
        Err(Error::Offline(_))
    ));
    assert_eq!(heard.exit().code, Some(7));
    c.close();
}

/// After a crash `daemon.json` stays, and another program may have the port: it hears neither token nor name.
#[test]
fn whoever_took_the_port_of_a_daemon_that_crashed_is_told_nothing() {
    let home = std::env::temp_dir().join(format!("daepilot-false-{}", std::process::id()));
    std::fs::create_dir_all(home.join("clients")).unwrap();
    std::fs::write(home.join("clients/app.token"), "secret").unwrap();
    std::fs::write(home.join("daemon.token"), "secret").unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let info = json!({ "pid": 1, "port": port, "version": "9", "protocol": 1, "startedAt": 0 });
    std::fs::write(home.join("daemon.json"), info.to_string()).unwrap();
    let heard = std::thread::spawn(move || {
        let mut s = listener.accept().unwrap().0;
        let mut got = [0; 4096];
        let mut n = 0;
        while !got[..n].ends_with(b"\r\n\r\n") {
            n += s.read(&mut got[n..]).unwrap();
        }
        let hi = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";
        s.write_all(hi).unwrap();
        // a frame of its own, masked
        let frame = |s: &mut std::net::TcpStream| {
            let mut head = [0; 2];
            s.read_exact(&mut head).ok()?;
            let mut len = [0; 2];
            if head[1] & 127 == 126 {
                s.read_exact(&mut len).ok()?;
            } else {
                len[1] = head[1] & 127;
            }
            let mut mask = [0; 4];
            s.read_exact(&mut mask).ok()?;
            let mut data = vec![0; u16::from_be_bytes(len) as usize];
            s.read_exact(&mut data).ok()?;
            data.iter_mut()
                .zip(mask.iter().cycle())
                .for_each(|(d, m)| *d ^= m);
            serde_json::from_slice::<Value>(&data).ok()
        };
        let asked = frame(&mut s).unwrap();
        let answer = json!({ "jsonrpc": "2.0", "id": asked["id"], "result": { "proof": "x" } });
        let answer = answer.to_string();
        s.write_all(&[0x81, answer.len() as u8]).unwrap();
        s.write_all(answer.as_bytes()).unwrap();
        (asked, frame(&mut s))
    });
    let options = Options {
        home: home.clone(),
        start: false,
        ..Options::new("app", "App", "1", &[])
    };
    let c = Client::new(options, |_, _| {});
    assert!(matches!(c.wait(SOON), Err(Error::NoDaemon(_))));
    c.close();
    let (asked, more) = heard.join().unwrap();
    assert_eq!(asked["method"], "daemon.prove");
    assert_eq!(more, None);
    std::fs::remove_dir_all(home).unwrap();
}

/// The daemon, but not a program the app takes for it: no hello, and the user isn't asked.
#[test]
fn a_daemon_the_check_refuses_is_not_used() {
    let d = TestDaemon::start("check");
    let options = Options {
        check: Some(Arc::new(|_| Err("another program".into()))),
        ..d.options("app")
    };
    let c = Client::new(options, |_, _| {});
    assert_eq!(
        c.wait(SOON),
        Err(Error::Untrusted("another program".into()))
    );
    c.close();
    assert_eq!(d.asked(), 0);
}
