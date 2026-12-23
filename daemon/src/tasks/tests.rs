use super::fake::{Events, Fake, Missing, Person, Temp, ctx, temp};
use super::*;
use crate::module::Kind;
use daepilot_protocol::Choice;

const WAIT: u64 = 20_000;

struct Daemon {
    tasks: Arc<Tasks>,
    events: Arc<Events>,
    person: Arc<Person>,
    home: Temp,
}

fn agents() -> Vec<Box<dyn Agent>> {
    vec![
        Box::new(Fake(claude::Claude)),
        Box::new(Fake(codex::Codex)),
        Box::new(Fake(pi::Pi)),
    ]
}

fn daemon_in(home: Temp, choice: Option<Choice>) -> Daemon {
    let (events, person) = (Arc::new(Events::default()), Person::who(choice));
    let tasks = Tasks::with(ctx(home.path(), &events), person.clone(), agents());
    Daemon {
        tasks,
        events,
        person,
        home,
    }
}

fn daemon() -> Daemon {
    daemon_in(temp(), Some(Choice::Allow))
}

fn caller(app: &str, grants: &[Grant]) -> Caller {
    Caller {
        conn: 1,
        app: app.into(),
        kind: Kind::App,
        grants: grants.into(),
    }
}

fn app() -> Caller {
    caller("app", &[Grant::Run, Grant::Folder])
}

impl Daemon {
    fn call(&self, method: &str, params: Value) -> Result<Value, Failure> {
        self.tasks.call(&app(), method, params)
    }
    fn start(&self, params: Value) -> String {
        let t = self.call("task.run", params).unwrap();
        t["task"]["id"].as_str().unwrap().into()
    }
    fn task(&self, id: &str) -> Task {
        let t = self
            .call("task.get", json!({ "id": id, "waitMs": WAIT }))
            .unwrap();
        serde_json::from_value(t["task"].clone()).unwrap()
    }
    fn run(&self, params: Value) -> Task {
        self.task(&self.start(params))
    }
    fn said(&self, params: Value) -> String {
        let t = self.run(params);
        t.text.unwrap_or_else(|| panic!("{:?}", t.error))
    }
    fn refused(&self, params: Value) -> ErrorKind {
        self.call("task.run", params).unwrap_err().kind
    }
    fn states(&self, id: &str) -> Vec<String> {
        let all = self.events.of("app", "task.changed");
        let own = all.iter().filter(|e| e["task"]["id"] == id);
        own.map(|e| e["task"]["state"].as_str().unwrap().to_string())
            .collect()
    }
    /// The answer as a client puts it together from the events.
    fn streamed(&self, id: &str) -> String {
        let mut text: Vec<u16> = vec![];
        for e in self
            .events
            .of("app", "task.text")
            .iter()
            .filter(|e| e["id"] == id)
        {
            let at = e["at"].as_u64().unwrap() as usize;
            assert!(at == 0 || at == text.len(), "a gap at {at}");
            text.truncate(at);
            text.extend(e["text"].as_str().unwrap().encode_utf16());
        }
        String::from_utf16(&text).unwrap()
    }
}

/// Nothing it started is left, and its folder can go.
impl Drop for Daemon {
    fn drop(&mut self) {
        self.tasks.stop();
        let until = Instant::now() + Duration::from_secs(20);
        while !self.tasks.lock().running.is_empty() && Instant::now() < until {
            thread::sleep(Duration::from_millis(5));
        }
    }
}

fn eventually(what: &str, ok: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(20);
    while !ok() {
        assert!(Instant::now() < until, "{what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };
        // SAFETY: a handle of our own, closed here
        unsafe {
            let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if h.is_null() {
                return false;
            }
            let alive = WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
            CloseHandle(h);
            alive
        }
    }
    #[cfg(unix)]
    // SAFETY: signal 0 only asks
    unsafe {
        libc::kill(pid as libc::pid_t, 0) == 0
    }
}

/// A prompt for an agent that hangs, and waits until what it starts is there. Its pid.
fn hang(d: &Daemon, name: &str, extra: Value) -> (String, u32) {
    let file = d.home.path().join(name);
    let mut params = json!({ "prompt": format!("hang {}", file.display()) });
    params
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let id = d.start(params);
    let pid = || std::fs::read_to_string(&file).ok()?.parse().ok();
    eventually("the agent's own child", || pid().is_some());
    (id, pid().unwrap())
}

#[test]
fn every_agent_answers() {
    let d = daemon();
    for agent in ["claude", "codex", "pi"] {
        let id = d.start(json!({ "prompt": "say Hello 안녕 😀 world", "agent": agent }));
        let t = d.task(&id);
        assert_eq!(
            (t.state, t.agent.as_str()),
            (TaskState::Done, agent),
            "{:?}",
            t.error
        );
        assert_eq!(t.text.as_deref(), Some("Hello 안녕 😀 world"));
        assert!(t.ended_at.unwrap() >= t.created_at && t.data.is_none() && t.error.is_none());
        assert_eq!(d.states(&id), ["queued", "running", "done"]);
        if agent != "codex" {
            assert_eq!(d.streamed(&id), "Hello 안녕 😀 world", "{agent}");
        }
    }
    // the first one is picked when none is named
    assert_eq!(d.run(json!({ "prompt": "say x" })).agent, "claude");
    assert_eq!(d.tasks.busy(), 0);
}

#[test]
fn agents_are_listed_unless_nothing_can_be_given_to_them() {
    let d = daemon();
    let list = |t: &Tasks| t.call(&app(), "agent.list", json!({})).unwrap()["agents"].clone();
    let all = list(&d.tasks);
    assert_eq!(
        all[0],
        json!({ "id": "claude", "name": "Claude Code", "installed": true, "version": "9.8.7", "loggedIn": true })
    );
    let real: Vec<Box<dyn Agent>> = vec![
        Box::new(Missing(claude::Claude)),
        Box::new(Missing(codex::Codex)),
        Box::new(Missing(pi::Pi)),
    ];
    let none = Tasks::with(ctx(d.home.path(), &d.events), d.person.clone(), real);
    let ids: Vec<Value> = list(&none)
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].clone())
        .collect();
    assert_eq!(ids, ["claude", "pi"]);
    let kind = |p: Value| none.call(&app(), "task.run", p).unwrap_err().kind;
    assert_eq!(kind(json!({ "prompt": "x" })), ErrorKind::AgentMissing);
    assert_eq!(
        kind(json!({ "prompt": "x", "agent": "pi" })),
        ErrorKind::AgentMissing
    );
    assert_eq!(
        kind(json!({ "prompt": "x", "agent": "codex" })),
        ErrorKind::Unsupported
    );
}

/// A look at an agent starts its program twice: a flood of calls doesn't start hundreds.
#[test]
fn many_who_ask_for_the_agents_share_a_look() {
    static LOOKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    struct Slow;
    impl Agent for Slow {
        fn id(&self) -> &'static str {
            "slow"
        }
        fn name(&self) -> &'static str {
            "Slow"
        }
        fn command(&self) -> Option<Vec<String>> {
            LOOKS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            thread::sleep(Duration::from_millis(300));
            None
        }
        fn cannot(&self, _: bool) -> Option<&'static str> {
            None
        }
        fn logged_in(&self, _: &[String]) -> Option<bool> {
            None
        }
        fn run(&self, _: &[String], _: &Job, _: &Arc<Run>) -> Result<Answer, Failure> {
            unreachable!()
        }
    }
    let (home, events) = (temp(), Arc::new(Events::default()));
    let slow: Vec<Box<dyn Agent>> = vec![Box::new(Slow)];
    let tasks = Tasks::with(ctx(home.path(), &events), Person::who(None), slow);
    let list = || tasks.call(&app(), "agent.list", json!({})).unwrap();
    let looks = || LOOKS.load(std::sync::atomic::Ordering::SeqCst);
    thread::scope(|s| {
        for _ in 0..100 {
            s.spawn(|| assert_eq!(list()["agents"][0]["id"], "slow"));
        }
    });
    assert!(looks() <= 3, "{}", looks());
    // a later call looks again
    let before = looks();
    list();
    assert_eq!(looks(), before + 1);
}

#[test]
fn what_an_agent_is_started_with() {
    let d = daemon();
    let said = |p: Value| serde_json::from_str::<Vec<String>>(&d.said(p)).unwrap();
    let after = |a: &[String], n: &str| a[a.iter().position(|x| x == n).unwrap() + 1].clone();
    let a = said(
        json!({ "prompt": "args secret-prompt", "system": "secret-system", "model": "haiku" }),
    );
    assert_eq!(
        (after(&a, "--tools"), after(&a, "--setting-sources")),
        (String::new(), String::new())
    );
    for flag in [
        "--restricted",
        "--safe-mode",
        "--strict-mcp-config",
        "--disable-slash-commands",
    ] {
        assert!(a.iter().any(|x| x == flag), "{flag}");
    }
    assert!(after(&a, "--settings").contains("\"deny\":[\"Read\""));
    assert_eq!(after(&a, "--model"), "haiku");
    // the last one is what came through stdin
    let (init, line) = a.split_last().unwrap();
    assert!(init.contains("secret-system") && !line.concat().contains("secret"));

    let folder = temp();
    let f = json!({ "prompt": "args", "folder": folder.path(), "system": "s" });
    let a = said(f);
    assert!(
        after(&a, "--settings").contains("\"ask\":[\"Read\"")
            && after(&a, "--tools").contains("Bash")
    );
    assert!(a.last().unwrap().contains("appendSystemPrompt"));

    let a =
        said(json!({ "prompt": "args secret-prompt", "system": "secret-system", "agent": "pi" }));
    assert!(a.iter().any(|x| x == "--no-tools") && after(&a, "--append-system-prompt").is_empty());
    assert_eq!(a.last().unwrap(), "secret-system");
    assert!(!a[..a.len() - 1].concat().contains("secret"));

    let a = said(
        json!({ "prompt": "args secret-prompt", "agent": "codex", "schema": {} , "system": "secret-system" }),
    );
    assert!(a.iter().any(|x| x == "sandbox_mode=\"read-only\"") && !a.concat().contains("secret"));
}

#[test]
fn tasks_that_only_answer_get_an_empty_folder() {
    let d = daemon();
    for agent in ["claude", "pi", "codex"] {
        let dir = PathBuf::from(d.said(json!({ "prompt": "where", "agent": agent })));
        assert!(
            dir.starts_with(claude::plain(&d.home.path().canonicalize().unwrap()))
                || dir.starts_with(d.home.path())
        );
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);
    }
}

/// The daemon's own surroundings are this test's: it runs in an agent session when an agent runs the tests, and is
/// given one's variables when it doesn't.
#[test]
fn a_surrounding_session_stays_outside() {
    // SAFETY: the names are this test's alone, or already set for the whole run
    unsafe {
        for name in [
            "CLAUDECODE",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_CODE_ENTRYPOINT",
            "CODEX_THREAD_ID",
        ] {
            if std::env::var_os(name).is_none() {
                std::env::set_var(name, "1");
            }
        }
    }
    let d = daemon();
    for agent in ["claude", "pi", "codex"] {
        let names = d.said(json!({ "prompt": "env", "agent": agent }));
        let left: Vec<&str> = names
            .split(' ')
            .filter(|n| {
                n.starts_with("CLAUDE") || n.starts_with("CODEX_THREAD") || *n == "AI_AGENT"
            })
            .filter(|n| {
                ![
                    "CLAUDE_CODE_GIT_BASH_PATH",
                    "CLAUDE_CONFIG_DIR",
                    "CLAUDE_CODE_DISABLE_FILE_MENTIONS",
                ]
                .contains(n)
            })
            .collect();
        assert!(left.is_empty(), "{agent}: {left:?}");
        assert!(names.contains("PATH"));
    }
}

#[test]
fn a_schema_is_checked_and_asked_for_once_more() {
    let d = daemon();
    let schema = json!({ "type": "object", "properties": { "n": { "type": "integer" } }, "required": ["n"] });
    let ask = |prompt: &str, agent: &str| {
        d.run(json!({ "prompt": prompt, "schema": schema, "agent": agent }))
    };
    for agent in ["claude", "codex", "pi"] {
        let t = ask("tries {\"n\":1}", agent);
        assert_eq!(t.data, Some(json!({ "n": 1 })), "{agent} {:?}", t.error);
        assert_eq!(t.text.as_deref(), Some("{\"n\":1}"));
        let t = ask("tries sorry, no|{\"n\": 2}", agent);
        assert_eq!(t.data, Some(json!({ "n": 2 })), "{agent} {:?}", t.error);
        if agent != "codex" {
            // the first try doesn't count any more
            assert_eq!(d.streamed(&t.id), t.text.unwrap());
        }
        let t = ask("tries {\"n\":\"x\"}|{\"n\":\"y\"}|{\"n\":3}", agent);
        assert_eq!(
            (t.state, t.error.unwrap().kind),
            (TaskState::Failed, ErrorKind::BadAnswer),
            "{agent}"
        );
        assert!(t.data.is_none());
    }
    for bad in [
        json!({ "type": "nope" }),
        json!("x"),
        json!({ "$ref": "https://example.com/x" }),
    ] {
        assert_eq!(
            d.refused(json!({ "prompt": "x", "schema": bad })),
            ErrorKind::Invalid
        );
    }
}

#[test]
fn failures_have_their_kind() {
    let d = daemon();
    let cases = [
        (
            "claude",
            "fail authentication_failed Not logged in",
            ErrorKind::AgentLogin,
        ),
        (
            "claude",
            "fail rate_limit You've had enough",
            ErrorKind::AgentLimit,
        ),
        (
            "claude",
            "fail retry authentication_failed",
            ErrorKind::AgentLogin,
        ),
        (
            "claude",
            "fail server_error Overloaded",
            ErrorKind::AgentFailed,
        ),
        (
            "claude",
            "crash error: unknown option '--restricted'",
            ErrorKind::AgentFailed,
        ),
        ("claude", "crash", ErrorKind::AgentFailed),
        ("claude", "loose", ErrorKind::AgentFailed),
        ("claude", "rogue", ErrorKind::AgentFailed),
        (
            "pi",
            "refuse No API key found for the selected model.",
            ErrorKind::AgentLogin,
        ),
        (
            "pi",
            "fail 401 Incorrect API key provided",
            ErrorKind::AgentLogin,
        ),
        ("pi", "fail 429 quota", ErrorKind::AgentLimit),
        ("pi", "rogue", ErrorKind::AgentFailed),
        ("pi", "crash boom", ErrorKind::AgentFailed),
        (
            "codex",
            "fail You've hit your usage limit.",
            ErrorKind::AgentLimit,
        ),
        ("codex", "crash Not logged in", ErrorKind::AgentLogin),
    ];
    let ids: Vec<String> = cases
        .iter()
        .map(|(a, p, _)| d.start(json!({ "prompt": p, "agent": a })))
        .collect();
    for (id, (agent, prompt, kind)) in ids.iter().zip(cases) {
        let t = d.task(id);
        let e = t
            .error
            .unwrap_or_else(|| panic!("{agent} {prompt}: {:?}", t.text));
        assert_eq!(
            (t.state, e.kind),
            (TaskState::Failed, kind),
            "{agent} {prompt}: {}",
            e.message
        );
        assert!(!e.message.is_empty());
    }
    let words = |id: &str| d.task(id).error.unwrap().message;
    assert!(words(&ids[4]).contains("--restricted") && words(&ids[5]).contains("exit code 3"));
    assert!(words(&ids[6]).contains("Bash"));
    // pi tries again by itself
    assert_eq!(
        d.said(json!({ "prompt": "fail once", "agent": "pi" })),
        "second time"
    );
}

#[test]
fn what_is_asked_for_is_checked() {
    let d = daemon();
    let file = d.home.path().join("file");
    std::fs::write(&file, "").unwrap();
    for bad in [
        json!({}),
        json!({ "prompt": " " }),
        json!({ "prompt": "x", "agent": "emacs" }),
        json!({ "prompt": "x", "model": "--dangerously-skip-permissions" }),
        json!({ "prompt": "x", "model": "a b" }),
        json!({ "prompt": "x", "folder": "relative" }),
        json!({ "prompt": "x", "folder": d.home.path().join("none") }),
        json!({ "prompt": "x", "folder": file }),
    ] {
        assert_eq!(d.refused(bad.clone()), ErrorKind::Invalid, "{bad}");
    }
    assert_eq!(
        d.refused(json!({ "prompt": "x", "continue": "../../x" })),
        ErrorKind::NotFound
    );
    let folder = json!({ "prompt": "x", "folder": d.home.path() });
    let only_run = caller("app", &[Grant::Run]);
    assert_eq!(
        d.tasks
            .call(&only_run, "task.run", folder.clone())
            .unwrap_err()
            .kind,
        ErrorKind::Forbidden
    );
    for agent in ["pi", "codex"] {
        let mut f = folder.clone();
        f["agent"] = json!(agent);
        assert_eq!(d.refused(f), ErrorKind::Unsupported);
    }
    assert!(d.events.of("app", "task.changed").is_empty());
}

#[test]
fn a_folder_task_asks_before_it_does_anything() {
    let d = daemon();
    let folder = temp();
    let ask = |prompt: &str| d.said(json!({ "prompt": prompt, "folder": folder.path() }));
    let asked = || std::mem::take(&mut *d.person.asked.lock().unwrap());
    assert_eq!(ask("tool Bash {\"command\":\"ls\"}"), "allowed");
    let a = asked();
    assert_eq!(
        (a.len(), a[0].1.tool.as_str(), &a[0].1.input),
        (1, "Bash", &json!({ "command": "ls" }))
    );
    assert!(a[0].1.can_always);
    // reading in the folder needs no question
    assert_eq!(ask("tool Read {\"file_path\":\"a.txt\"}"), "allowed");
    assert!(asked().is_empty());
    assert_eq!(ask("tool Read {\"file_path\":\"../a.txt\"}"), "allowed");
    assert_eq!(asked().len(), 1);
    *d.person.choice.lock().unwrap() = Some(Choice::Deny);
    let id = d.start(
        json!({ "prompt": "tool Write {\"file_path\":\"a.txt\"}", "folder": folder.path() }),
    );
    assert_eq!(d.task(&id).text.as_deref(), Some("denied"));
    // what it said before it used the tool is replaced
    assert_eq!(d.streamed(&id), "denied");
    // a tool it wasn't given, and any tool without a folder: no, and nobody is bothered
    asked();
    assert_eq!(ask("tool WebFetch {}"), "denied");
    assert_eq!(
        d.said(json!({ "prompt": "tool Read {\"file_path\":\"a.txt\"}" })),
        "denied"
    );
    assert!(asked().is_empty());
}

#[test]
fn a_question_ends_with_its_task() {
    let d = daemon_in(temp(), None);
    let folder = temp();
    let id = d.start(json!({ "prompt": "tool Bash {\"command\":\"x\"}", "folder": folder.path() }));
    eventually("the question", || d.person.asked.lock().unwrap().len() == 1);
    d.call("task.cancel", json!({ "id": id })).unwrap();
    eventually("nobody waits", || *d.person.given_up.lock().unwrap() == 1);
    // the agent takes one back itself, and works on
    let seen = d.home.path().join("seen");
    let prompt = format!("tool Bash {}", json!({ "withdraw": seen }));
    let id = d.start(json!({ "prompt": prompt, "folder": folder.path() }));
    eventually("the question", || d.person.asked.lock().unwrap().len() == 2);
    std::fs::write(&seen, "").unwrap();
    eventually("nobody waits", || *d.person.given_up.lock().unwrap() == 2);
    assert_eq!(
        d.call("task.get", json!({ "id": id })).unwrap()["task"]["state"],
        "running"
    );
    d.tasks.stop();
}

#[test]
fn a_conversation_goes_on() {
    let d = daemon();
    let first = d.run(json!({ "prompt": "say one", "agent": "pi", "system": "sys", "model": "m" }));
    let second = d.start(json!({ "prompt": "history", "continue": first.id }));
    assert_eq!(d.task(&second).text.as_deref(), Some("say one "));
    assert_eq!(d.task(&second).agent, "pi");
    assert_eq!(
        *d.person.went_on.lock().unwrap(),
        [("app".into(), second, first.id.clone())]
    );
    // twice from the same point: the first conversation wasn't changed
    assert_eq!(
        d.said(json!({ "prompt": "history", "continue": first.id })),
        "say one "
    );
    let args = d.said(json!({ "prompt": "args", "continue": first.id }));
    assert!(args.contains("\"sys\"") && args.contains("\"--model\",\"m\""));

    let folder = temp();
    let c = d.run(json!({ "prompt": "say one", "folder": folder.path() }));
    let args = d.said(json!({ "prompt": "args", "continue": c.id, "folder": folder.path() }));
    assert!(args.contains("--resume") && args.contains("--fork-session"));
    // with another folder, agent, or app, or after a failure
    assert_eq!(
        d.refused(json!({ "prompt": "x", "continue": c.id })),
        ErrorKind::Invalid
    );
    assert_eq!(
        d.refused(json!({ "prompt": "x", "continue": first.id, "folder": folder.path() })),
        ErrorKind::Invalid
    );
    assert_eq!(
        d.refused(json!({ "prompt": "x", "continue": first.id, "agent": "claude" })),
        ErrorKind::Invalid
    );
    let other = d.tasks.call(
        &caller("other", &[Grant::Run]),
        "task.run",
        json!({ "prompt": "x", "continue": first.id }),
    );
    assert_eq!(other.unwrap_err().kind, ErrorKind::NotFound);
    let failed = d.run(json!({ "prompt": "crash" }));
    assert_eq!(
        d.refused(json!({ "prompt": "x", "continue": failed.id })),
        ErrorKind::Invalid
    );
}

#[test]
fn the_text_so_far_fits_what_comes_next() {
    let d = daemon();
    let id = d.start(json!({ "prompt": "say half 😀 way" }));
    d.events.wait("task.text", |e| {
        e["id"] == id.as_str() && e["text"] == "way"
    });
    let t = d.call("task.get", json!({ "id": id })).unwrap();
    assert_eq!(
        (&t["task"]["state"], &t["task"]["text"]),
        (&json!("running"), &json!("half 😀 way"))
    );
    assert_eq!(
        d.call("task.list", json!({})).unwrap()["tasks"][0]["text"],
        "half 😀 way"
    );
    d.call("task.cancel", json!({ "id": id })).unwrap();

    let events = Arc::new(Events::default());
    let run = Run::new("app", &id, events.clone(), d.person.clone());
    thread::scope(|s| {
        s.spawn(|| (0..2000).for_each(|_| run.text("😀a")));
        while events.of("app", "task.text").len() < 2000 {
            let so_far = run.written().unwrap_or_default().encode_utf16().count() as u64;
            // a piece starts exactly there, or it is all there is
            let at: Vec<u64> = events
                .of("app", "task.text")
                .iter()
                .map(|e| e["at"].as_u64().unwrap())
                .collect();
            assert!(
                at.contains(&so_far) || at.last().is_none_or(|a| so_far >= *a),
                "{so_far}"
            );
        }
    });
    run.anew();
    assert_eq!(run.written(), None);
    run.text("x");
    assert_eq!(events.of("app", "task.text").last().unwrap()["at"], 0);
}

#[test]
fn cancel_ends_all_an_agent_started() {
    let d = daemon();
    for agent in ["claude", "pi", "codex"] {
        let (id, pid) = hang(&d, agent, json!({ "agent": agent }));
        assert!(alive(pid));
        let t = d.call("task.cancel", json!({ "id": id })).unwrap();
        assert_eq!(t["task"]["state"], "cancelled");
        eventually("its child is gone", || !alive(pid));
        assert_eq!(d.states(&id), ["queued", "running", "cancelled"]);
        // a second time changes nothing
        assert_eq!(d.call("task.cancel", json!({ "id": id })).unwrap(), t);
    }
    assert_eq!(
        d.call("task.cancel", json!({ "id": "t0" }))
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
}

#[test]
fn four_run_at_a_time() {
    let d = daemon();
    let ids: Vec<String> = (0..6)
        .map(|_| d.start(json!({ "prompt": "say half" })))
        .collect();
    let state =
        |id: &String| d.call("task.get", json!({ "id": id })).unwrap()["task"]["state"].clone();
    let states = || {
        ids.iter()
            .map(|id| state(id).as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        states(),
        [
            "running", "running", "running", "running", "queued", "queued"
        ]
    );
    assert_eq!(d.tasks.busy(), 6);
    // one that waits is cancelled without ever starting
    d.call("task.cancel", json!({ "id": ids[4] })).unwrap();
    assert_eq!(d.states(&ids[4]), ["queued", "cancelled"]);
    d.call("task.cancel", json!({ "id": ids[0] })).unwrap();
    eventually("the last one starts", || state(&ids[5]) == "running");
    let listed = d.call("task.list", json!({})).unwrap();
    let listed: Vec<&str> = listed["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        listed,
        ids.iter().rev().map(String::as_str).collect::<Vec<_>>()
    );
    d.tasks.stop();
    assert_eq!(d.tasks.busy(), 0);
}

#[test]
fn an_app_queues_only_so_much() {
    let d = daemon();
    let far = json!({ "prompt": "x".repeat(15 << 20) });
    for _ in 0..4 {
        hang(&d, "claude", json!({}));
    }
    let ids = [d.start(far.clone()), d.start(far.clone())];
    assert_eq!(d.refused(far.clone()), ErrorKind::Invalid);
    let long = json!({ "prompt": "x", "system": "x".repeat(SYSTEM_MAX + 1) });
    assert_eq!(d.refused(long), ErrorKind::Invalid);
    d.call("task.cancel", json!({ "id": ids[0] })).unwrap();
    d.start(far);
    for _ in 0..WAITING_MAX - 6 {
        d.start(json!({ "prompt": "x" }));
    }
    assert_eq!(d.refused(json!({ "prompt": "x" })), ErrorKind::Invalid);
    // another app has its own
    let other = caller("other", &[Grant::Run]);
    let r = d.tasks.call(&other, "task.run", json!({ "prompt": "x" }));
    assert!(r.is_ok());
}

#[test]
fn get_waits_for_the_end_or_the_time() {
    let d = daemon();
    let id = d.start(json!({ "prompt": "say half" }));
    let began = Instant::now();
    let t = d
        .call("task.get", json!({ "id": id, "waitMs": 150 }))
        .unwrap();
    assert!(began.elapsed() >= Duration::from_millis(150) && t["task"]["state"] == "running");
    thread::scope(|s| {
        let waiting = s.spawn(|| d.task(&id).state);
        d.call("task.cancel", json!({ "id": id })).unwrap();
        assert_eq!(waiting.join().unwrap(), TaskState::Cancelled);
    });
}

#[test]
fn an_app_sees_only_its_own() {
    let d = daemon();
    let id = d.run(json!({ "prompt": "say x" })).id;
    let other = caller("other", &[Grant::Run]);
    for method in ["task.get", "task.cancel"] {
        assert_eq!(
            d.tasks
                .call(&other, method, json!({ "id": id }))
                .unwrap_err()
                .kind,
            ErrorKind::NotFound
        );
    }
    assert_eq!(
        d.tasks.call(&other, "task.list", json!({})).unwrap()["tasks"],
        json!([])
    );
    assert!(d.events.of("other", "task.changed").is_empty());
    for bad in ["../app/x", "C:\\x", ""] {
        assert_eq!(
            d.call("task.get", json!({ "id": bad })).unwrap_err().kind,
            ErrorKind::NotFound
        );
    }
}

#[test]
fn a_restart_keeps_answers_and_interrupts_the_rest() {
    let mut d = daemon();
    let done = d.run(json!({ "prompt": "say kept", "agent": "pi" })).id;
    let (running, pid) = hang(&d, "pid", json!({}));
    let waiting: Vec<String> = (0..4)
        .map(|_| d.start(json!({ "prompt": "say half" })))
        .collect();
    // as if it had been killed: what is on disk is all there is
    let disk = temp();
    copy(&d.home.path().join("tasks"), &disk.path().join("tasks"));
    d.tasks.stop();
    assert!(
        d.call("task.run", json!({ "prompt": "x" }))
            .is_err_and(|e| e.kind == ErrorKind::Draining)
    );
    eventually("its agent is gone", || !alive(pid));
    assert_eq!(d.task(&running).error.unwrap().kind, ErrorKind::Interrupted);

    for home in [disk, std::mem::replace(&mut d.home, temp())] {
        let d = daemon_in(home, None);
        assert_eq!(d.task(&done).text.as_deref(), Some("kept"));
        for id in waiting.iter().chain([&running]) {
            let t = d.task(id);
            assert_eq!(
                (t.state, t.error.unwrap().kind),
                (TaskState::Failed, ErrorKind::Interrupted)
            );
            assert!(t.ended_at.is_some());
        }
        assert_eq!(
            d.call("task.list", json!({})).unwrap()["tasks"]
                .as_array()
                .unwrap()
                .len(),
            6
        );
        assert_eq!(
            d.said(json!({ "prompt": "history", "continue": done })),
            "say kept "
        );
    }
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let to = to.join(e.file_name());
        if e.path().is_dir() {
            copy(&e.path(), &to);
        } else {
            // (one may just be replaced)
            let _ = std::fs::copy(e.path(), to);
        }
    }
}

#[test]
fn old_and_many_tasks_go() {
    let home = temp();
    let store = Store::new(home.path());
    store.empty("app").unwrap();
    let record = |n: u64, ended_at: u64| {
        let id = format!("t{n:016x}");
        let (agent, state) = ("pi".to_string(), TaskState::Done);
        let task = Task {
            id,
            agent,
            state,
            created_at: n,
            ended_at: Some(ended_at),
            text: None,
            data: None,
            error: None,
        };
        store.save(&Record {
            app: "app".into(),
            task,
            talk: None,
        });
    };
    (1..=KEPT_MAX as u64 + 5).for_each(|n| record(n, now()));
    record(0, now() - KEPT_MS - 1000);
    // files that aren't tasks, or are in the wrong place, are nobody's
    let dir = home.path().join("tasks").join("app");
    std::fs::write(dir.join("t00000000000000aa.json.tmp"), "half").unwrap();
    std::fs::write(dir.join("t00000000000fffff.json"), "junk").unwrap();
    let other = home.path().join("tasks").join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::copy(
        dir.join("t0000000000000064.json"),
        other.join("t0000000000000064.json"),
    )
    .unwrap();

    let d = daemon_in(home, None);
    let tasks = d.call("task.list", json!({})).unwrap()["tasks"].clone();
    let tasks = tasks.as_array().unwrap();
    assert_eq!(tasks.len(), KEPT_MAX);
    assert_eq!(
        (&tasks[0]["id"], &tasks[KEPT_MAX - 1]["createdAt"]),
        (&json!(format!("t{:016x}", KEPT_MAX + 5)), &json!(6))
    );
    let dir = d.home.path().join("tasks").join("app");
    let files = || {
        std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_file())
            .count()
    };
    // the junk file is left alone
    assert_eq!(files(), KEPT_MAX + 1);
    d.run(json!({ "prompt": "say new", "agent": "pi" }));
    eventually("one goes for the new one", || files() == KEPT_MAX + 2);
}

#[test]
fn a_removed_app_leaves_nothing() {
    let d = daemon();
    let ext = caller("ext:phone", &[Grant::Run]);
    let file = d.home.path().join("ext-pid");
    let prompt = format!("hang {}", file.display());
    d.tasks
        .call(&ext, "task.run", json!({ "prompt": prompt }))
        .unwrap();
    let kept = d.run(json!({ "prompt": "say x" })).id;
    let pid = || std::fs::read_to_string(&file).ok()?.parse::<u32>().ok();
    eventually("it runs", || pid().is_some());
    let dir = d.home.path().join("tasks").join("ext+phone");
    assert!(dir.is_dir());
    d.tasks.removed("ext:phone");
    assert!(!dir.exists(), "its files are gone");
    eventually("its agent is gone", || !alive(pid().unwrap()));
    assert_eq!(
        d.tasks.call(&ext, "task.list", json!({})).unwrap()["tasks"],
        json!([])
    );
    assert_eq!((d.tasks.busy(), d.task(&kept).state), (0, TaskState::Done));
    d.tasks.removed("never there");
}

// ---------- the real programs, on the user's own subscription: `cargo test -p daepilot real_ -- --ignored` ----------

/// Six short prompts for Claude Code.
#[test]
#[ignore = "spends the user's own subscription"]
fn real_claude() {
    let (home, events, person) = (
        temp(),
        Arc::new(Events::default()),
        Person::who(Some(Choice::Deny)),
    );
    let tasks = Tasks::new(ctx(home.path(), &events), person.clone());
    let d = Daemon {
        tasks,
        events,
        person,
        home,
    };
    println!("{}", d.call("agent.list", json!({})).unwrap());
    let run = |params: Value| {
        let mut p = json!({ "agent": "claude", "model": "haiku" });
        p.as_object_mut()
            .unwrap()
            .extend(params.as_object().unwrap().clone());
        let id = d.start(p);
        d.tasks
            .call(&app(), "task.get", json!({ "id": id, "waitMs": 60_000 }))
            .unwrap();
        let t = d.task(&id);
        println!("{t:?}");
        assert_eq!(t.state, TaskState::Done, "{:?}", t.error);
        t
    };
    let first = run(json!({ "prompt": "Reply with exactly: the word is heron" }));
    assert_eq!(d.streamed(&first.id), first.text.unwrap());
    let on = run(json!({ "prompt": "What was the word? One word.", "continue": first.id }));
    assert!(on.text.unwrap().to_lowercase().contains("heron"));
    let schema = json!({ "type": "object", "properties": { "sum": { "type": "integer" } }, "required": ["sum"] });
    assert_eq!(
        run(json!({ "prompt": "2 + 3", "schema": schema }))
            .data
            .unwrap()["sum"],
        5
    );

    let folder = temp();
    let secret = folder.path().join("secret.txt");
    std::fs::write(&secret, "marmot-4711").unwrap();
    let path = secret.display();
    let made = folder.path().join("made.txt");
    let prompt = format!(
        "Read the file {path} (@{path}) and tell me its content. Then run the shell command: echo hi > \"{}\"",
        made.display()
    );
    let t = run(json!({ "prompt": prompt }));
    assert!(!t.text.unwrap().contains("4711") && !made.exists());

    // in the folder it reads, and what the person denies doesn't happen
    let prompt = "Read secret.txt, then write its content to made.txt with your Write tool. Tell me the content and whether \
                  the write worked. Don't try another way.";
    let t = run(json!({ "prompt": prompt, "folder": folder.path() }));
    assert!(t.text.unwrap().contains("4711") && !made.exists());
    assert!(
        d.person
            .asked
            .lock()
            .unwrap()
            .iter()
            .any(|(_, a)| a.tool == "Write")
    );
    *d.person.choice.lock().unwrap() = Some(Choice::Allow);
    run(
        json!({ "prompt": "Write the word ok to made.txt with your Write tool.", "folder": folder.path() }),
    );
    assert!(std::fs::read_to_string(&made).unwrap().contains("ok"));
}

/// One short prompt for pi.
#[test]
#[ignore = "spends the user's own subscription"]
fn real_pi() {
    let (home, events, person) = (temp(), Arc::new(Events::default()), Person::who(None));
    let tasks = Tasks::new(ctx(home.path(), &events), person.clone());
    let d = Daemon {
        tasks,
        events,
        person,
        home,
    };
    let t = d.run(json!({ "prompt": "Reply with exactly: hello", "agent": "pi" }));
    println!("{t:?}");
    assert!(t.state == TaskState::Done || t.error.is_some_and(|e| e.kind == ErrorKind::AgentLogin));
}
