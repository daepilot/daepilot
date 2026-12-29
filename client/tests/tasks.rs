//! Tasks against a daemon with a scripted agent: the fake, or a real one (`DAEPILOT_BIN=… cargo test -p daepilot-client`).

use daepilot_client::protocol::{
    AnsweredBy, Approval, Choice, ErrorKind, Failure, Grant, Hold, ProcessStart, TaskRun, TaskState,
};
use daepilot_client::testing::{TestDaemon, agent, wait};
use daepilot_client::{Client, Error, Options, Task};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

const SOON: Duration = Duration::from_secs(20);

/// All of the answer and what was new in it, each time some came.
type Told = Arc<Mutex<Vec<(String, String)>>>;

fn read(task: &Task) -> Told {
    let told = Told::default();
    let t = told.clone();
    task.on_text(move |all, new| t.lock().unwrap().push((all.into(), new.into())));
    told
}

fn kind<T: std::fmt::Debug>(r: Result<T, Error>) -> ErrorKind {
    r.unwrap_err().kind().unwrap()
}

/// An agent that says a word, and goes on when it is told to.
fn held(d: &TestDaemon) -> mpsc::Sender<()> {
    let (go, on) = mpsc::channel::<()>();
    let on = Mutex::new(on);
    d.agent(move |turn| {
        turn.say("one ");
        let _ = on.lock().unwrap().recv();
        turn.say("two");
        Ok(Value::Null)
    });
    go
}

#[test]
fn a_task_is_given_and_its_answer_comes_as_it_is_written() {
    let d = TestDaemon::start("text");
    d.agent(|turn| {
        assert_eq!((turn.prompt.as_str(), &turn.folder), ("세어 줘", &None));
        for word in ["하나 ", "둘 😀 ", "셋"] {
            turn.say(word);
        }
        Ok(Value::Null)
    });
    let c = d.client("app");
    let task = c.run("세어 줘").unwrap();
    let told = read(&task);
    assert_eq!(task.result().unwrap(), "하나 둘 😀 셋");
    let told = told.lock().unwrap();
    let new: String = told.iter().map(|t| t.1.as_str()).collect();
    assert_eq!(new, "하나 둘 😀 셋");
    assert_eq!(told.last().unwrap().0, new);
    let info = task.info().unwrap();
    assert_eq!(
        (info.state, info.agent.as_str()),
        (TaskState::Done, "claude")
    );
    // its end again, and that of a task nobody here followed
    assert_eq!(task.wait(Duration::ZERO).unwrap(), Some(info.clone()));
    assert_eq!(c.task(&info.id).result().unwrap(), "하나 둘 😀 셋");
    assert_eq!(c.tasks().unwrap(), [info]);
}

/// A quick task can be over before the app gets to say that it wants to read.
#[test]
fn who_reads_after_the_end_hears_the_answer_before_the_result() {
    let d = TestDaemon::start("late");
    d.agent(|turn| {
        turn.say("one ");
        turn.say("two");
        Ok(Value::Null)
    });
    let c = d.client("app");
    for _ in 0..20 {
        let task = c.run("count").unwrap();
        assert_eq!(task.result().unwrap(), "one two");
        let told = [read(&task), read(&task)];
        assert_eq!(task.result().unwrap(), "one two");
        for told in told {
            assert_eq!(
                *told.lock().unwrap(),
                [("one two".into(), "one two".into())]
            );
        }
    }
    // its end is known, whether there is a connection to hear the text from or not
    let task = c.run("count").unwrap();
    task.result().unwrap();
    c.offline(true);
    let told = read(&task);
    assert_eq!(task.result().unwrap(), "one two");
    c.offline(false);
    assert!(wait(|| !told.lock().unwrap().is_empty()));
}

/// Who is told waits for nobody, itself included.
#[test]
fn an_end_that_is_known_can_be_asked_for_in_a_callback() {
    let d = TestDaemon::start("callback-end");
    let c = d.client("app");
    d.agent(|turn| {
        turn.say("hi");
        Ok(Value::Null)
    });
    let task = c.run("x").unwrap();
    task.result().unwrap();
    let (tx, rx) = mpsc::channel();
    let same = task.clone();
    task.on_text(move |_, _| drop(tx.send(same.result().unwrap())));
    assert_eq!(rx.recv_timeout(SOON).unwrap(), "hi");
}

#[test]
fn an_answer_is_data_that_matches_its_schema() {
    #[derive(Debug, PartialEq, Deserialize)]
    struct Review {
        stars: u8,
        why: String,
    }
    let d = TestDaemon::start("data");
    d.agent(|turn| {
        assert!(turn.schema.is_some());
        Ok(match turn.prompt.as_str() {
            "good" => json!({ "stars": 4, "why": "short" }),
            _ => json!({ "stars": "many", "why": "long" }),
        })
    });
    let c = d.client("app");
    let ask = |prompt: &str| TaskRun {
        schema: Some(json!({
            "type": "object",
            "properties": { "stars": { "type": "integer" }, "why": { "type": "string" } },
            "required": ["stars", "why"],
        })),
        ..TaskRun::new(prompt)
    };
    let task = c.run(ask("good")).unwrap();
    let review = Review {
        stars: 4,
        why: "short".into(),
    };
    assert_eq!(task.data::<Review>().unwrap(), review);
    // it matches the schema, not this type
    assert_eq!(kind(task.data::<Vec<u8>>()), ErrorKind::BadAnswer);
    let task = c.run(ask("bad")).unwrap();
    assert_eq!(kind(task.data::<Review>()), ErrorKind::BadAnswer);
}

#[test]
fn a_task_that_fails_says_why() {
    let d = TestDaemon::start("fails");
    let c = d.client("app");
    for of in [
        ErrorKind::AgentLogin,
        ErrorKind::AgentLimit,
        ErrorKind::AgentFailed,
    ] {
        d.agent(move |_| Err::<Value, _>(Failure::new(of, "not today")));
        let task = c.run("hi").unwrap();
        let Err(Error::Refused(why)) = task.result() else {
            panic!("no failure");
        };
        assert_eq!(why.kind, of);
        assert!(why.message.contains("not today"), "{}", why.message);
    }
    assert_eq!(kind(c.run("  ")), ErrorKind::Invalid);
    assert_eq!(kind(c.task("nope").result()), ErrorKind::NotFound);
}

#[test]
fn a_task_is_cancelled() {
    let d = TestDaemon::start("cancel");
    let _go = held(&d);
    let c = d.client("app");
    let task = c.run("count").unwrap();
    let told = read(&task);
    assert!(wait(|| !told.lock().unwrap().is_empty()));
    assert_eq!(task.wait(Duration::from_millis(50)).unwrap(), None);
    std::thread::scope(|s| {
        let waits = s.spawn(|| task.result());
        task.cancel().unwrap();
        assert_eq!(kind(waits.join().unwrap()), ErrorKind::Cancelled);
    });
    assert_eq!(task.info().unwrap().state, TaskState::Cancelled);
    task.cancel().unwrap();
}

#[test]
fn a_conversation_goes_on_in_its_folder() {
    let d = TestDaemon::start("continue");
    let folder = d.folder.canonicalize().unwrap();
    d.agent(move |turn| {
        let here = turn.folder.as_ref().unwrap().canonicalize().unwrap();
        assert_eq!(here, folder);
        Ok(format!("{} after {:?}", turn.prompt, turn.earlier))
    });
    let c = d.client("app");
    let ask = |prompt: &str, after: Option<&Task>| TaskRun {
        folder: Some(d.folder.to_str().unwrap().into()),
        continues: after.map(|t| t.id().into()),
        ..TaskRun::new(prompt)
    };
    let one = c.run(ask("one", None)).unwrap();
    assert_eq!(one.result().unwrap(), "one after []");
    let two = c.run(ask("two", Some(&one))).unwrap();
    assert_eq!(two.result().unwrap(), r#"two after ["one"]"#);
    let three = c.run(ask("three", Some(&two))).unwrap();
    assert_eq!(three.result().unwrap(), r#"three after ["one", "two"]"#);
}

/// What came while the app was away is not lost, nor told twice.
#[test]
fn a_task_goes_on_while_the_app_is_away() {
    let d = TestDaemon::start("away");
    let go = held(&d);
    let c = d.client("app");
    let task = c.run("count").unwrap();
    let told = read(&task);
    assert!(wait(|| !told.lock().unwrap().is_empty()));
    c.offline(true);
    assert!(wait(|| !c.connected()));
    go.send(()).unwrap();
    // another copy of the app sees its end
    let other = d.client("app");
    assert_eq!(other.task(task.id()).result().unwrap(), "one two");
    c.offline(false);
    assert_eq!(task.result().unwrap(), "one two");
    let new: Vec<_> = told.lock().unwrap().iter().map(|t| t.1.clone()).collect();
    assert_eq!(new, ["one ", "two"]);
}

#[test]
fn a_restarted_app_finds_its_task_and_a_restarted_daemon_has_lost_it() {
    let mut d = TestDaemon::start("restart");
    let _go = held(&d);
    let first = d.client("app");
    let id = first.run("count").unwrap().id().to_string();
    let told = read(&first.task(&id));
    assert!(wait(|| !told.lock().unwrap().is_empty()));
    first.close();

    let c = d.client("app");
    let all = c.tasks().unwrap();
    assert_eq!((all.len(), all[0].id.as_str()), (1, id.as_str()));
    assert_eq!(all[0].state, TaskState::Running);
    let task = c.task(&id);
    let told = read(&task);
    assert!(wait(|| told
        .lock()
        .unwrap()
        .first()
        .is_some_and(|t| t.0 == "one ")));

    d.stop();
    d.start_again();
    assert_eq!(kind(task.result()), ErrorKind::Interrupted);
}

/// Shows each prompt that comes up to `f`, which may answer it.
fn answers(c: &Client, f: impl Fn(&Client, &Approval) + Send + 'static) {
    let (tx, rx) = mpsc::channel::<Vec<Approval>>();
    c.on_waiting(move |all| drop(tx.send(all.to_vec())));
    let c = c.clone();
    std::thread::spawn(move || {
        for all in rx {
            all.iter().for_each(|a| f(&c, a));
        }
    });
}

#[test]
fn an_app_shows_what_its_task_wants_to_do_and_answers() {
    let d = TestDaemon::start("wants");
    d.agent(|turn| {
        turn.say("let me see");
        let may = turn.wants("Write", json!({ "file_path": "a.txt", "content": "a" }));
        let may_too = turn.wants("Bash", json!({ "command": "rm a.txt" }));
        turn.say(&format!("{may} {may_too}"));
        Ok(Value::Null)
    });
    let c = d.client("app");
    let asked = Arc::new(Mutex::new(vec![]));
    let a = asked.clone();
    answers(&c, move |c, approval| {
        a.lock().unwrap().push(approval.clone());
        let choice = match approval.ask.tool.as_str() {
            "Write" => Choice::Allow,
            _ => Choice::Deny,
        };
        c.answer(&approval.id, choice).unwrap();
    });
    let task = c
        .run(TaskRun {
            folder: Some(d.folder.to_str().unwrap().into()),
            ..TaskRun::new("tidy up")
        })
        .unwrap();
    assert_eq!(task.result().unwrap(), "true false");
    let asked = asked.lock().unwrap();
    let tools: Vec<_> = asked.iter().map(|a| a.ask.tool.as_str()).collect();
    assert_eq!(tools, ["Write", "Bash"]);
    assert_eq!(asked[0].task.as_deref(), Some(task.id()));
    assert_eq!(asked[0].answered_by, AnsweredBy::App);
    assert!(c.approvals().unwrap().is_empty());
}

/// A prompt that waited before somebody looked is shown too, and goes when its task does.
#[test]
fn a_prompt_goes_with_its_task() {
    let d = TestDaemon::start("prompt");
    d.agent(|turn| Ok(turn.wants("Bash", json!({ "command": "ls" }))));
    let c = d.client("app");
    let task = c
        .run(TaskRun {
            folder: Some(d.folder.to_str().unwrap().into()),
            ..TaskRun::new("look")
        })
        .unwrap();
    assert!(wait(|| c.approvals().unwrap().len() == 1));
    let (tx, rx) = mpsc::channel();
    c.on_waiting(move |all| {
        let _ = tx.send(all.len());
    });
    assert_eq!(rx.recv_timeout(SOON), Ok(1));
    task.cancel().unwrap();
    assert_eq!(rx.recv_timeout(SOON), Ok(0));
}

#[test]
fn an_app_can_do_only_what_the_user_agreed_to() {
    let d = TestDaemon::start("grants");
    let with = |app: &str, grants: &[Grant]| {
        let grants = grants.to_vec();
        let c = Client::new(
            Options {
                grants,
                ..d.options(app)
            },
            |_, _| {},
        );
        c.wait(SOON).unwrap();
        c
    };
    let folder = TaskRun {
        folder: Some(d.folder.to_str().unwrap().into()),
        ..TaskRun::new("hi")
    };
    let runs = with("runs", &[Grant::Run]);
    assert_eq!(runs.run("hi").unwrap().result().unwrap(), "hi");
    assert_eq!(kind(runs.run(folder)), ErrorKind::Forbidden);
    assert_eq!(kind(runs.processes()), ErrorKind::Forbidden);
    let starts = with("starts", &[Grant::Process]);
    assert_eq!(kind(starts.run("hi")), ErrorKind::Forbidden);
}

#[test]
fn the_agents_are_listed() {
    let d = TestDaemon::start("agents");
    let c = d.client("app");
    let all = c.agents().unwrap();
    let here: Vec<_> = all.iter().filter(|a| a.installed).collect();
    assert_eq!(here.len(), 1, "{here:?}");
    assert_eq!(here[0].id, "claude");
    assert_eq!(here[0].answers.hold, Hold::Strict);
    if d.real() {
        return;
    }
    d.agents(vec![]);
    assert_eq!(kind(c.run("hi")), ErrorKind::AgentMissing);
    d.agents(vec![agent("free", Hold::Loose)]);
    assert_eq!(kind(c.run("hi")), ErrorKind::AgentMissing);
    let named = |loose| TaskRun {
        agent: Some("free".into()),
        loose,
        ..TaskRun::new("hi")
    };
    assert_eq!(kind(c.run(named(false))), ErrorKind::Unsupported);
    assert_eq!(c.run(named(true)).unwrap().result().unwrap(), "hi");
    d.consent(false);
    assert_eq!(kind(c.run(named(true))), ErrorKind::ConsentDenied);
}

/// Nothing a test does may end up in the user's own daemon.
#[test]
fn a_test_does_not_reach_the_users_own_daemon() {
    let d = TestDaemon::start("own");
    let own = std::env::home_dir().unwrap().join(".daepilot");
    let c = Client::new(
        Options {
            home: own,
            ..d.options("app")
        },
        |_, _| {},
    );
    assert!(matches!(c.wait(SOON), Err(Error::Untrusted(_))));
}

/// Callbacks hold up the connection they would wait for.
#[test]
fn waiting_in_a_callback_is_refused() {
    let d = TestDaemon::start("callback");
    let _go = held(&d);
    let c = d.client("app");
    let task = c.run("count").unwrap();
    let (tx, rx) = mpsc::channel();
    let same = task.clone();
    task.on_text(move |_, _| drop(tx.send(same.result())));
    let answer = rx.recv_timeout(SOON).unwrap();
    assert!(matches!(answer, Err(Error::Offline(_))), "{answer:?}");
}

/// Neither may one whose connection is gone by then: what it waits for needs what it holds.
#[test]
fn waiting_in_a_callback_is_refused_after_a_drop_too() {
    let d = TestDaemon::start("callback-drop");
    let _go = held(&d);
    let c = d.client("app");
    let task = c.run("count").unwrap();
    let (tx, rx) = mpsc::channel();
    let (same, client) = (task.clone(), c.clone());
    task.on_text(move |_, _| {
        client.offline(true);
        client.offline(false);
        drop(tx.send((same.result().err(), same.cancel(), client.tasks().err())));
    });
    let (result, cancel, tasks) = rx.recv_timeout(SOON).unwrap();
    for e in [result, cancel.err(), tasks] {
        assert!(matches!(e, Some(Error::Offline(_))), "{e:?}");
    }
    assert_eq!(task.info().unwrap().state, TaskState::Running);
}

/// Two places of an app that found the same task again, each by itself.
#[test]
fn everyone_who_follows_a_task_hears_of_it() {
    let d = TestDaemon::start("both");
    let go = held(&d);
    let id = d.client("app").run("count").unwrap().id().to_string();
    let c = d.client("app");
    let (one, two) = (c.task(&id), c.task(&id));
    let told = [read(&one), read(&two)];
    assert!(wait(|| told.iter().all(|t| !t.lock().unwrap().is_empty())));
    go.send(()).unwrap();
    let all = |t: &Told| t.lock().unwrap().last().unwrap().0 == "one two";
    assert!(wait(|| told.iter().all(all)));
}

/// What it starts is as strange to the user as itself.
#[test]
fn a_process_of_a_test_has_nothing_of_the_users() {
    let d = TestDaemon::start("apart");
    let c = d.client("app");
    let (tx, rx) = mpsc::channel();
    let command: &[&str] = if cfg!(windows) {
        &[
            "cmd",
            "/d",
            "/c",
            "echo %CD%;%USERPROFILE%;%APPDATA%;%PATH%",
        ]
    } else {
        &["sh", "-c", "echo \"$PWD;$HOME;$PATH\""]
    };
    let start = ProcessStart::new("env", command.iter().copied());
    let said = move |o: daepilot_client::Output| drop(tx.send(o.data));
    c.start(&start, Box::new(said), Box::new(|_| {})).unwrap();
    let said = rx.recv_timeout(SOON).unwrap();
    let said = String::from_utf8_lossy(&said).to_lowercase();
    assert_eq!(
        said.matches("test-user").count(),
        2 + usize::from(cfg!(windows)),
        "{said}"
    );
    let own = std::env::home_dir().unwrap().join("x");
    let own = own.parent().unwrap().to_string_lossy().to_lowercase();
    let outside: Vec<_> = said.split(';').filter(|p| p.starts_with(&*own)).collect();
    assert!(outside.iter().all(|p| p.contains("test-user")), "{said}");
}

/// A `#[test]` in the guide isn't compiled with the rest of its code: it is a test here.
#[test]
fn the_test_in_the_guide_is_one() {
    let text = |t: &str| t.replace("\r\n", "\n");
    let guide = text(include_str!("../../docs/rust.md"));
    assert!(guide.contains(&text(include_str!("guide.rs"))));
}
