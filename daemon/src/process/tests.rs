//! Real processes, a fake server. The processes are this test binary again (`child`), told by `CHILD` what to do.

use super::*;
use crate::module::{Consent, Kind, Outbox, Question};
use std::io::{Read as _, Write as _};
use std::sync::Condvar;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

const CHILD: &str = "DAEPILOT_TEST_CHILD";
/// a variable the daemon has
const OWN: &str = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
const LINES: usize = 1_200_000; // 9 bytes each: more than a pipe keeps

/// a little more than is read while a connection has no room: the last of it stays in the pipe
const HELD: usize = 30_000;

fn sleeper() -> std::process::Command {
    let mut c = std::process::Command::new(std::env::current_exe().unwrap());
    c.args(["--exact", "process::tests::child", "--nocapture"])
        .env(CHILD, "sleep");
    c.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    c
}

/// Not a test: what the started processes run.
#[test]
fn child() {
    let Ok(what) = std::env::var(CHILD) else {
        return;
    };
    let mut out = std::io::stdout();
    let mut say = |s: &str| {
        out.write_all(s.as_bytes()).unwrap();
        out.flush().unwrap();
    };
    let sleep = || thread::sleep(Duration::from_secs(50));
    say("BEGIN\n");
    match what.as_str() {
        "count" => {
            let all = counted(LINES);
            all.chunks(50_000)
                .for_each(|c| std::io::stdout().write_all(c).unwrap());
            std::io::stdout().flush().unwrap();
            std::process::exit(7);
        }
        "count and wait" => {
            counted(LINES)
                .chunks(50_000)
                .for_each(|c| std::io::stdout().write_all(c).unwrap());
            sleep();
        }
        "count what waits" => {
            std::io::stdout().write_all(&counted(HELD)).unwrap();
        }
        "count a little" => {
            for i in 0..3000 {
                say(&format!("{i:08}\n"));
            }
            eprintln!("to stderr");
            say("the end\n");
            std::process::exit(3);
        }
        "echo" => {
            for line in std::io::stdin().lines() {
                say(&format!("got {}\n", line.unwrap()));
            }
            say("input ended\n");
        }
        "count input" => {
            let mut all = vec![];
            std::io::stdin().read_to_end(&mut all).unwrap();
            say(&format!(
                "read {}, in order: {}\n",
                all.len(),
                all == counted(all.len() / 9)
            ));
        }
        "env" => {
            for k in ["A_SET", "A_GONE", "A_BASE", OWN] {
                say(&format!("{k}={}\n", std::env::var(k).unwrap_or("-".into())));
            }
            say(&format!(
                "folder={}\n",
                std::env::current_dir().unwrap().display()
            ));
        }
        "family" => {
            let mut c = sleeper().spawn().unwrap();
            say(&format!("grandchild {}.\n", c.id()));
            c.wait().unwrap();
        }
        "orphan" => {
            #[expect(clippy::zombie_processes, reason = "it has to outlive this process")]
            let c = sleeper().spawn().unwrap();
            say(&format!("grandchild {}.\n", c.id()));
        }
        "sleep" => sleep(),
        other => panic!("{other}"),
    }
    std::process::exit(0);
}

fn counted(lines: usize) -> Vec<u8> {
    (0..lines)
        .flat_map(|i| format!("{i:08}\n").into_bytes())
        .collect()
}

/// What each connection was sent, in order, answers included.
#[derive(Default)]
struct Sent {
    log: Mutex<Vec<(u64, String, Value)>>,
    /// for all of an app's connections
    told: Mutex<Vec<(String, Value)>>,
    changed: Condvar,
    /// a connection that is gone without the module having been told
    dead: AtomicU64,
    /// how long a send takes
    slow: Duration,
    /// what is on its way to every connection
    waiting: AtomicUsize,
    /// a connection that has no room, whatever the others have
    full: AtomicU64,
    /// what an app may do, where that isn't all; None: it was removed
    apps: Mutex<BTreeMap<String, Option<Vec<Grant>>>>,
}

impl Sent {
    fn push(&self, conn: u64, event: &str, params: Value) {
        self.log.lock().unwrap().push((conn, event.into(), params));
        self.changed.notify_all();
    }
}

impl Outbox for Sent {
    fn to_conn(&self, conn: u64, event: &str, params: Value) -> bool {
        thread::sleep(self.slow);
        if self.dead.load(Ordering::SeqCst) == conn {
            return false;
        }
        self.push(conn, event, params);
        true
    }
    fn waiting(&self, conn: u64) -> usize {
        if self.full.load(Ordering::SeqCst) == conn {
            return usize::MAX;
        }
        self.waiting.load(Ordering::SeqCst)
    }
    fn to_app(&self, app: &str, needs: Option<Grant>, event: &str, params: Value) -> usize {
        assert_eq!((needs, event), (Some(Grant::Process), "process.changed"));
        let process = params["process"].clone();
        self.told.lock().unwrap().push((app.into(), process));
        1
    }
    fn request(&self, _: u64, _: &str, _: Value, _: Duration) -> Result<Value, Failure> {
        unreachable!()
    }
    fn close(&self, _: u64) {}
    fn connections(&self, _: &str) -> usize {
        0
    }
    fn app(&self, app: &str) -> Option<(String, Vec<Grant>)> {
        let apps = self.apps.lock().unwrap();
        let grants = apps.get(app).cloned();
        Some((
            app.into(),
            grants.unwrap_or_else(|| Some(vec![Grant::Process]))?,
        ))
    }
}

struct Nobody;
impl Consent for Nobody {
    fn ask(&self, _: &Question, _: &dyn Fn() -> bool) -> bool {
        unreachable!()
    }
}

struct Daemon {
    all: Arc<Processes>,
    sent: Arc<Sent>,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.all.stop();
    }
}

const LONG: Times = Times {
    lease: Duration::from_secs(60),
    ended: Duration::from_secs(60),
    kept: Duration::from_secs(60),
};

fn who(conn: u64, app: &str) -> Caller {
    Caller {
        conn,
        app: app.into(),
        kind: Kind::App,
        grants: vec![Grant::Process],
    }
}

/// Until `f` gives something.
fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(t) = f() {
            return t;
        }
        assert!(Instant::now() < until, "waited too long for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

impl Daemon {
    fn new(times: Times) -> Daemon {
        Daemon::with(times, Sent::default())
    }

    fn with(times: Times, sent: Sent) -> Daemon {
        let sent = Arc::new(sent);
        let ctx = Ctx {
            home: std::env::temp_dir(),
            out: sent.clone(),
            consent: Arc::new(Nobody),
        };
        Daemon {
            all: Processes::with(ctx, times),
            sent,
        }
    }

    /// As the server does it: the call, its answer, then `answered`.
    fn ask(&self, who: &Caller, method: &str, params: Value) -> Result<Value, Failure> {
        let result = self.all.call(who, method, params)?;
        self.sent.push(
            who.conn,
            "answer",
            json!({ "method": method, "result": result }),
        );
        self.all.answered(who, method, &result);
        Ok(result)
    }

    fn app(&self, conn: u64, method: &str, params: Value) -> Value {
        self.ask(&who(conn, "app"), method, params).unwrap()
    }

    fn kind(&self, conn: u64, method: &str, params: Value) -> ErrorKind {
        self.ask(&who(conn, "app"), method, params)
            .unwrap_err()
            .kind
    }

    /// Starts `child` doing `what`, as process `name` of "app".
    fn start(&self, conn: u64, name: &str, what: &str, more: Value) -> Value {
        let exe = std::env::current_exe().unwrap();
        let mut req = json!({ "name": name, "command": [exe, "--exact", "process::tests::child", "--nocapture"], "env": { CHILD: what } });
        for (k, v) in more.as_object().unwrap() {
            if k == "env" {
                req["env"]
                    .as_object_mut()
                    .unwrap()
                    .extend(v.as_object().unwrap().clone());
            } else {
                req[k] = v.clone();
            }
        }
        self.app(conn, "process.start", req)["process"].clone()
    }

    fn get(&self, name: &str) -> Value {
        self.app(99, "process.get", json!({ "name": name }))["process"].clone()
    }

    /// What `conn` was sent since its last `open` or `start`: each stream's first offset and bytes, and its exit.
    /// Checks that nothing is missing, twice, too long or after the exit.
    fn got(&self, conn: u64) -> Run {
        let log = self.sent.log.lock().unwrap();
        let mut runs = runs(&log, conn);
        runs.pop().unwrap_or_default()
    }

    fn text(&self, conn: u64) -> String {
        String::from_utf8_lossy(&self.got(conn).0[0].1).into_owned()
    }

    fn wait_text(&self, conn: u64, text: &str) -> String {
        wait_for(text, || Some(self.text(conn)).filter(|t| t.contains(text)))
    }

    fn wait_exit(&self, conn: u64) -> Value {
        wait_for("the exit", || {
            let log = self.sent.log.lock().unwrap();
            let attaches =
                |p: &Value| p["result"]["process"].is_object() && p["method"] != "process.get";
            let answer = log
                .iter()
                .rposition(|(c, event, p)| *c == conn && event == "answer" && attaches(p))?;
            let id = &log[answer].2["result"]["process"]["id"];
            // (one of the name's earlier process may still come)
            let exit = log[answer..]
                .iter()
                .find(|(c, event, p)| *c == conn && event == "process.exit" && p["id"] == *id)?;
            Some(exit.2["code"].clone())
        })
    }

    /// Why the process ended whose exit `conn` was sent last.
    fn end(&self, conn: u64) -> Value {
        let log = self.sent.log.lock().unwrap();
        let mut exits = log
            .iter()
            .filter(|(c, event, _)| *c == conn && event == "process.exit");
        exits.next_back().expect("an exit").2["end"].clone()
    }

    fn grandchild(&self, conn: u64) -> u32 {
        wait_for("the grandchild", || {
            let text = self.text(conn);
            let (pid, _) = text.split_once("grandchild ")?.1.split_once('.')?;
            pid.parse().ok()
        })
    }
}

type Run = ([(Option<u64>, Vec<u8>); 2], Option<Value>);

fn runs(log: &[(u64, String, Value)], conn: u64) -> Vec<Run> {
    let mut runs: Vec<(Value, Run)> = vec![];
    for (_, event, p) in log.iter().filter(|(c, ..)| *c == conn) {
        if event == "answer" {
            if ["process.open", "process.start"].contains(&p["method"].as_str().unwrap()) {
                let id = p["result"]["process"]["id"].clone();
                runs.push((id, Run::default()));
            }
            continue;
        }
        // what is left of the name's earlier process may come after the answer for the next one
        let of = runs.iter_mut().rfind(|(id, _)| p["id"] == *id);
        let (_, (streams, exit)) = of.expect("an event before the answer");
        assert!(exit.is_none(), "{event} after the exit");
        if event == "process.exit" {
            *exit = Some(p["code"].clone());
            continue;
        }
        let (first, have) = &mut streams[p["stream"].as_u64().unwrap() as usize];
        let data = B64.decode(p["b64"].as_str().unwrap()).unwrap();
        let at = p["at"].as_u64().unwrap();
        assert_eq!(
            at,
            *first.get_or_insert(at) + have.len() as u64,
            "a gap or an overlap"
        );
        assert!(!data.is_empty() && data.len() <= proc::PIECE);
        have.extend(data);
    }
    runs.into_iter().map(|(_, run)| run).collect()
}

/// What "count" prints after the test harness's own lines.
fn check_count(out: &[u8]) {
    let begin = out.windows(6).position(|w| w == b"BEGIN\n").unwrap() + 6;
    assert!(
        out[begin..] == counted(LINES),
        "{} bytes",
        out.len() - begin
    );
}

fn alive(pid: u32) -> bool {
    #[cfg(windows)]
    // SAFETY: the handle is closed here
    unsafe {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() {
            return false;
        }
        let alive = WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
        CloseHandle(h);
        alive
    }
    #[cfg(unix)]
    // SAFETY: signal 0 only asks
    unsafe {
        libc::kill(pid as i32, 0) == 0
    }
}

/// A killed process stops running at once; the system may take a moment more to say so.
fn ended(pid: u32) {
    wait_for("a killed process to go", || (!alive(pid)).then_some(()));
}

#[test]
fn heavy_output_arrives_whole_even_when_sending_is_slow() {
    for slow in [Duration::ZERO, Duration::from_millis(1)] {
        let d = Daemon::with(
            LONG,
            Sent {
                slow,
                ..Sent::default()
            },
        );
        let p = d.start(1, "a", "count", json!({}));
        assert_eq!((&p["running"], &p["attached"]), (&json!(true), &json!(1)));
        assert_eq!(d.wait_exit(1), 7);
        let ([out, err], _) = d.got(1);
        assert_eq!(out.0, Some(0));
        check_count(&out.1);
        assert!(err.1.is_empty());
        let p = d.get("a");
        let end = out.1.len() as u64;
        assert_eq!(
            p["kept"],
            json!([[end - proc::KEEP_PIPE as u64, end], [0, 0]])
        );
        assert_eq!(
            (&p["running"], &p["exitCode"], &p["treeGone"]),
            (&json!(false), &json!(7), &json!(true))
        );
    }
}

#[test]
fn opening_again_in_the_middle_of_heavy_output_has_no_gap_and_no_overlap() {
    let d = Daemon::new(LONG);
    d.start(1, "a", "count", json!({}));
    // where a client that lost its connection would go on: a little before what it has
    let mut asked = vec![];
    while d.get("a")["running"] == true {
        let from = d.get("a")["kept"][0][1]
            .as_u64()
            .unwrap()
            .saturating_sub(100_000 * (asked.len() as u64 % 5));
        d.app(2, "process.open", json!({ "name": "a", "from": [from] }));
        asked.push(from);
        if asked.len() % 3 == 0 {
            wait_for("some of it", || {
                let log = d.sent.log.lock().unwrap();
                let (_, event, _) = log.iter().rfind(|(c, ..)| *c == 2)?;
                (event != "answer").then_some(())
            });
        }
    }
    assert!(asked.len() > 5, "opened only {} times", asked.len());
    let late = d.get("a")["kept"][0][0].as_u64().unwrap() + 1000;
    d.app(3, "process.open", json!({ "name": "a", "from": [late] }));
    for conn in [1, 2, 3] {
        assert_eq!(d.wait_exit(conn), 7);
    }
    let whole = d.got(1).0[0].1.clone();
    check_count(&whole);
    let log = d.sent.log.lock().unwrap();
    let opened = runs(&log, 2);
    assert_eq!(opened.len(), asked.len());
    let mut with_data = 0;
    for (i, (([(at, data), _], _), from)) in opened.iter().zip(&asked).enumerate() {
        with_data += usize::from(at.is_some());
        if let Some(at) = at {
            assert_eq!(at, from);
            assert!(whole[*at as usize..].starts_with(data));
        }
        if i + 1 == asked.len() {
            assert_eq!(from + data.len() as u64, whole.len() as u64);
        }
    }
    assert!(with_data > 2, "{with_data} of {}", asked.len());
    let ([(at, data), _], _) = runs(&log, 3).pop().unwrap();
    assert_eq!(at, Some(late));
    assert!(whole[late as usize..] == data);
}

#[test]
fn every_attached_connection_gets_it_and_a_detached_one_no_more() {
    let d = Daemon::new(LONG);
    let p = d.start(1, "a", "echo", json!({}));
    d.wait_text(1, "BEGIN");
    let opened = d.app(2, "process.open", json!({ "name": "a" }));
    assert_eq!(
        (&opened["process"]["id"], &opened["process"]["attached"]),
        (&p["id"], &json!(2))
    );
    d.app(
        2,
        "process.write",
        json!({ "name": "a", "b64": B64.encode("one\n") }),
    );
    d.wait_text(1, "got one\n");
    d.wait_text(2, "got one\n");
    assert_eq!(d.got(1).0, d.got(2).0);
    d.app(1, "process.detach", json!({ "name": "a" }));
    d.app(
        1,
        "process.write",
        json!({ "name": "a", "b64": B64.encode("two\n") }),
    );
    d.app(1, "process.closeInput", json!({ "name": "a" }));
    assert_eq!(d.wait_exit(2), 0);
    assert!(d.text(2).ends_with("got two\ninput ended\n"));
    assert!(d.text(1).ends_with("got one\n") && d.got(1).1.is_none());
    assert_eq!(
        d.kind(1, "process.write", json!({ "name": "a", "b64": "" })),
        ErrorKind::Invalid
    );
}

#[test]
fn a_process_nobody_is_attached_to_ends_unless_it_is_kept() {
    let d = Daemon::new(Times {
        lease: Duration::from_millis(400),
        ..LONG
    });
    for (name, keep) in [
        ("left", false),
        ("kept", true),
        ("taken", false),
        ("cut", false),
    ] {
        d.start(1, name, "sleep", json!({ "keep": keep }));
        d.start(2, &format!("{name} 2"), "sleep", json!({ "keep": keep }));
    }
    let began = Instant::now();
    d.all.gone(&who(1, "app"));
    d.app(3, "process.open", json!({ "name": "taken" }));
    let running = |name: &str| d.get(name)["running"] == true;
    wait_for("the ones left to end", || {
        (!running("left") && !running("cut")).then_some(())
    });
    assert!(began.elapsed() >= Duration::from_millis(400));
    assert!(running("kept") && running("taken"));
    // the other connection's are untouched
    assert!(
        ["left 2", "kept 2", "taken 2", "cut 2"]
            .into_iter()
            .all(running)
    );
    assert_eq!(d.all.busy(), 6);
}

#[test]
fn a_connection_that_turns_out_dead_no_longer_counts() {
    let d = Daemon::new(Times {
        lease: Duration::from_millis(100),
        ..LONG
    });
    d.sent.dead.store(1, Ordering::SeqCst);
    d.start(1, "a", "sleep", json!({}));
    wait_for("the end", || (d.get("a")["running"] == false).then_some(()));
    assert_eq!(d.get("a")["attached"], 0);
}

#[test]
fn kill_takes_everything_it_started() {
    let d = Daemon::new(LONG);
    for (name, more) in [
        ("pipes", json!({})),
        (
            "terminal",
            json!({ "terminal": { "cols": 80, "rows": 24 } }),
        ),
    ] {
        d.start(1, name, "family", more);
        let pid = d.grandchild(1);
        assert!(alive(pid));
        d.app(1, "process.kill", json!({ "name": name }));
        ended(pid);
        let p = d.get(name);
        assert_eq!(
            (&p["running"], &p["treeGone"]),
            (&json!(false), &json!(true))
        );
        d.wait_exit(1);
        // once more is no error
        d.app(1, "process.kill", json!({ "name": name }));
    }
}

#[test]
fn an_exit_says_who_ended_it() {
    let d = Daemon::new(Times {
        lease: Duration::from_millis(100),
        ..LONG
    });
    d.start(1, "itself", "count a little", json!({}));
    assert_eq!(d.wait_exit(1), 3);
    // what is asked of one that has ended changes nothing
    d.app(1, "process.kill", json!({ "name": "itself" }));
    assert_eq!(
        (d.end(1), &d.get("itself")["end"]),
        (json!("exited"), &json!("exited"))
    );

    let p = d.start(1, "killed", "sleep", json!({}));
    assert_eq!(p["end"], json!(null));
    d.app(1, "process.kill", json!({ "name": "killed" }));
    d.wait_exit(1);
    assert_eq!(
        (d.end(1), &d.get("killed")["end"]),
        (json!("killed"), &json!("killed"))
    );

    d.start(1, "alone", "sleep", json!({}));
    d.app(1, "process.detach", json!({ "name": "alone" }));
    wait_for("its end", || {
        (d.get("alone")["running"] == false).then_some(())
    });
    assert_eq!(d.get("alone")["end"], "killed");

    d.start(1, "last", "sleep", json!({}));
    d.all.stop();
    // told before the daemon goes on to close the connection
    assert_eq!(d.end(1), "daemon");
}

#[test]
fn every_connection_of_the_app_hears_what_starts_changes_size_and_ends() {
    let d = Daemon::new(LONG);
    let told = || {
        let mut told = d.sent.told.lock().unwrap();
        std::mem::take(&mut *told)
    };
    let p = d.start(
        1,
        "t",
        "sleep",
        json!({ "terminal": { "cols": 80, "rows": 24 } }),
    );
    assert_eq!(told(), [("app".into(), p.clone())]);
    let resize = json!({ "name": "t", "cols": 100, "rows": 30 });
    d.app(1, "process.resize", resize.clone());
    let [(_, now)] = &told()[..] else { panic!() };
    assert_eq!(
        (&now["id"], &now["terminal"]),
        (&p["id"], &json!({ "cols": 100, "rows": 30 }))
    );
    // the size it has already
    d.app(1, "process.resize", resize);
    assert_eq!(told(), []);
    d.app(1, "process.kill", json!({ "name": "t" }));
    let [(_, end)] = &wait_for("the end", || Some(told()).filter(|t| !t.is_empty()))[..] else {
        panic!()
    };
    assert_eq!(
        (&end["running"], &end["end"]),
        (&json!(false), &json!("killed"))
    );
}

/// Two windows that resize it at once: what is told last is how it is.
#[test]
fn changes_are_told_in_their_order() {
    let d = Daemon::new(LONG);
    let size = |cols: usize| json!({ "cols": cols, "rows": 24 });
    d.start(1, "t", "sleep", json!({ "terminal": size(80) }));
    for round in 0..200 {
        thread::scope(|s| {
            for window in 1..=4 {
                let mut to = size(round * 4 + window);
                to["name"] = json!("t");
                let d = &d;
                s.spawn(move || d.all.call(&who(1, "app"), "process.resize", to).unwrap());
            }
        });
        let told = d.sent.told.lock().unwrap().last().unwrap().1.clone();
        assert_eq!(told["terminal"], d.get("t")["terminal"], "round {round}");
    }
}

#[test]
fn what_outlives_the_process_is_told_and_killed() {
    let d = Daemon::new(LONG);
    d.start(1, "a", "orphan", json!({}));
    let pid = d.grandchild(1);
    assert_eq!(d.wait_exit(1), 0);
    assert!(alive(pid));
    assert_eq!(d.get("a")["treeGone"], false);
    d.app(1, "process.kill", json!({ "name": "a" }));
    ended(pid);
    assert_eq!(d.get("a")["treeGone"], true);
}

#[test]
fn a_kept_process_that_ended_can_be_read_much_longer() {
    let d = Daemon::new(Times {
        ended: Duration::from_millis(100),
        kept: Duration::from_millis(1500),
        ..LONG
    });
    d.start(1, "night", "count", json!({ "keep": true }));
    d.start(1, "short", "sleep", json!({}));
    d.app(1, "process.kill", json!({ "name": "short" }));
    wait_for("the other to be forgotten", || {
        let all = d.app(1, "process.list", json!({}));
        (all["processes"].as_array().unwrap().len() == 1).then_some(())
    });
    let end = wait_for("only the last of it to be left", || {
        let [start, end] = [0, 1].map(|i| d.get("night")["kept"][0][i].as_u64().unwrap());
        (end - start == proc::KEEP_ENDED as u64).then_some(end)
    });
    d.app(2, "process.open", json!({ "name": "night" }));
    assert_eq!(d.wait_exit(2), 7);
    let ([(at, last), _], _) = d.got(2);
    assert_eq!(at.unwrap() + last.len() as u64, end);
    assert!(counted(LINES).ends_with(&last));
    wait_for("its end too", || {
        let gone = d.ask(&who(1, "app"), "process.get", json!({ "name": "night" }));
        gone.is_err().then_some(())
    });
}

#[test]
fn what_ended_goes_by_itself_when_it_holds_too_much() {
    let d = Daemon::new(LONG);
    // each keeps 8 MB
    for i in 0..10 {
        d.start(
            1,
            &format!("p{i}"),
            "count and wait",
            json!({ "keep": true }),
        );
    }
    let list = || d.app(9, "process.list", json!({}))["processes"].clone();
    wait_for("all of their output", || {
        let full = |p: &Value| p["kept"][0][0] != 0;
        list().as_array().unwrap().iter().all(full).then_some(())
    });
    for i in 0..10 {
        d.app(1, "process.kill", json!({ "name": format!("p{i}") }));
    }
    // nothing is started any more that would make room
    wait_for("the oldest to go", || {
        (list().as_array().unwrap().len() == 7).then_some(())
    });
    assert_eq!(list()[0]["name"], "p3");
}

#[cfg(windows)]
#[test]
fn a_line_for_cmd_is_run_as_it_is_typed() {
    let d = Daemon::new(LONG);
    let exe = std::env::current_exe().unwrap();
    let line = format!(
        r#""{}" --exact "process::tests::child" --nocapture && echo "x  &  y" 5% %A_SET%"z"&& exit 9"#,
        exe.display()
    );
    for terminal in [Value::Null, json!({ "cols": 200, "rows": 24 })] {
        let req = json!({ "name": "a", "command": ["cmd", "/d", "/c", line], "terminal": terminal,
            "env": { CHILD: "env", "A_SET": "set" } });
        d.app(1, "process.start", req);
        assert_eq!(d.wait_exit(1), 9, "{}", d.text(1));
        let text = d.text(1);
        assert!(text.contains("A_SET=set"), "{text}");
        assert!(text.contains(r#""x  &  y" 5% set"z""#), "{text}");
    }
}

#[test]
fn an_ended_process_is_replayed_then_forgotten() {
    let d = Daemon::new(Times {
        ended: Duration::from_millis(1500),
        ..LONG
    });
    d.start(1, "a", "count a little", json!({}));
    assert_eq!(d.wait_exit(1), 3);
    let whole = d.got(1).0;
    assert!(whole[0].1.ends_with(b"00002999\nthe end\n") && whole[1].1.ends_with(b"to stderr\n"));
    // 3000 small writes don't make 3000 events
    let events = d
        .sent
        .log
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, e, _)| e == "process.output")
        .count();
    assert!(events < 1000, "{events}");
    d.app(2, "process.open", json!({ "name": "a" }));
    assert_eq!(d.wait_exit(2), 3);
    assert_eq!(d.got(2).0, whole);
    // from an offset, and from beyond the end
    d.app(
        3,
        "process.open",
        json!({ "name": "a", "from": [1000, 1u64 << 40] }),
    );
    assert_eq!(d.wait_exit(3), 3);
    let ([out, err], _) = d.got(3);
    assert_eq!((out.0, &out.1[..]), (Some(1000), &whole[0].1[1000..]));
    assert_eq!(err.0, None);
    wait_for("its time to be up", || {
        d.app(1, "process.list", json!({}))["processes"]
            .as_array()
            .unwrap()
            .is_empty()
            .then_some(())
    });
    assert_eq!(
        d.kind(1, "process.open", json!({ "name": "a" })),
        ErrorKind::NotFound
    );
}

#[test]
fn a_name_can_be_used_again_once_its_process_has_ended() {
    // so slow that the first one's exit is told after the second has started
    let slow = Duration::from_millis(100);
    let d = Daemon::with(
        LONG,
        Sent {
            slow,
            ..Sent::default()
        },
    );
    let first = d.start(1, "a", "echo", json!({}));
    let again =
        || json!({ "name": "a", "command": [std::env::current_exe().unwrap(), "--version"] });
    assert_eq!(d.kind(1, "process.start", again()), ErrorKind::Exists);
    assert_eq!(
        d.kind(1, "process.forget", json!({ "name": "a" })),
        ErrorKind::Invalid
    );
    // another app's name is its own
    d.ask(&who(5, "other"), "process.start", again()).unwrap();
    d.app(1, "process.kill", json!({ "name": "a" }));
    let second = d.start(1, "a", "echo", json!({}));
    assert_ne!(first["id"], second["id"]);
    d.wait_text(1, "BEGIN");
    assert_eq!(d.got(1).0[0].0, Some(0));
    d.app(1, "process.kill", json!({ "name": "a" }));
    d.app(1, "process.forget", json!({ "name": "a" }));
    assert_eq!(
        d.kind(1, "process.get", json!({ "name": "a" })),
        ErrorKind::NotFound
    );
}

#[test]
fn the_environment_and_folder_are_what_was_asked_for() {
    let d = Daemon::new(LONG);
    let folder = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_string();
    let base: serde_json::Map<String, Value> = std::env::vars()
        .filter(|(k, _)| ["SYSTEMROOT", "PATH"].contains(&k.to_uppercase().as_str()))
        .map(|(k, v)| (k, v.into()))
        .chain([
            ("A_GONE".into(), "1".into()),
            ("A_BASE".into(), "from base".into()),
        ])
        .collect();
    for terminal in [Value::Null, json!({ "cols": 200, "rows": 24 })] {
        let more = json!({ "env": { "A_SET": "x y", "A_GONE": null }, "baseEnv": base, "folder": folder, "terminal": terminal });
        d.start(1, "a", "env", more);
        assert_eq!(d.wait_exit(1), 0);
        let text = d.text(1);
        for want in [
            "A_SET=x y",
            "A_GONE=-",
            "A_BASE=from base",
            &format!("{OWN}=-"),
            &format!("folder={folder}"),
        ] {
            assert!(text.contains(want), "{want} in {text}");
        }
        // without a base: the daemon's own
        d.start(
            1,
            "a",
            "env",
            json!({ "terminal": terminal, "env": { "A_GONE": null } }),
        );
        assert_eq!(d.wait_exit(1), 0);
        assert!(
            d.text(1)
                .contains(&format!("{OWN}={}", std::env::var(OWN).unwrap())),
            "{}",
            d.text(1)
        );
    }
}

#[test]
fn output_says_which_size_of_the_terminal_it_was_written_for() {
    let d = Daemon::new(LONG);
    let size = |cols: u16, rows: u16| json!({ "cols": cols, "rows": rows });
    d.start(1, "t", "echo", json!({ "terminal": size(80, 24) }));
    let write = |text: &str| {
        let b64 = B64.encode(format!("{text}\r"));
        d.app(1, "process.write", json!({ "name": "t", "b64": b64 }));
        d.wait_text(1, &format!("got {text}"));
    };
    let resize = |cols, rows| {
        let to = json!({ "name": "t", "cols": cols, "rows": rows });
        d.app(1, "process.resize", to);
    };
    write("one");
    resize(100, 30);
    write("two");
    resize(60, 20);
    write("three");
    d.app(1, "process.kill", json!({ "name": "t" }));
    d.wait_exit(1);
    d.app(2, "process.open", json!({ "name": "t" }));
    d.wait_exit(2);
    // where each size begins, for who was there and for who comes later: in one piece each, however much there is
    let sizes = |conn: u64| {
        let log = d.sent.log.lock().unwrap();
        let mut sizes: Vec<(Value, Value)> = vec![];
        for (_, _, p) in log
            .iter()
            .filter(|(c, event, _)| *c == conn && event == "process.output")
        {
            if sizes.last().is_none_or(|(_, last)| *last != p["size"]) {
                sizes.push((p["at"].clone(), p["size"].clone()));
            }
        }
        sizes
    };
    let seen = sizes(1);
    let only: Vec<_> = seen.iter().map(|(_, size)| size.clone()).collect();
    assert_eq!(only, [size(80, 24), size(100, 30), size(60, 20)]);
    assert_eq!(sizes(2), seen);
    // each says where the text of its time is
    let text = d.text(2);
    let at = |i: usize| seen[i].0.as_u64().unwrap() as usize;
    assert!(text.find("got one").unwrap() < at(1) && text.rfind("got two").unwrap() > at(1));
    assert!(text.rfind("got three").unwrap() > at(2));

    d.start(1, "p", "count a little", json!({}));
    d.wait_exit(1);
    let log = d.sent.log.lock().unwrap();
    let piped = |p: &Value| p["name"] == "p" && p["b64"].is_string();
    assert!(log.iter().any(|(.., p)| piped(p)));
    assert!(!log.iter().any(|(.., p)| piped(p) && p["size"].is_object()));
}

#[test]
fn a_terminal_starts_by_itself_echoes_and_tells_its_exit_last() {
    let d = Daemon::new(LONG);
    d.start(
        1,
        "t",
        "echo",
        json!({ "terminal": { "cols": 80, "rows": 24 } }),
    );
    d.wait_text(1, "BEGIN");
    d.app(2, "process.open", json!({ "name": "t" }));
    d.app(
        1,
        "process.resize",
        json!({ "name": "t", "cols": 100, "rows": 30 }),
    );
    assert_eq!(d.get("t")["terminal"], json!({ "cols": 100, "rows": 30 }));
    d.app(
        1,
        "process.write",
        json!({ "name": "t", "b64": B64.encode("hello\r") }),
    );
    d.wait_text(1, "got hello");
    assert!(!d.text(1).contains("\x1b[6n"));
    assert_eq!(
        d.kind(1, "process.closeInput", json!({ "name": "t" })),
        ErrorKind::Invalid
    );
    assert_eq!(
        d.kind(
            1,
            "process.resize",
            json!({ "name": "t", "cols": 0, "rows": 30 })
        ),
        ErrorKind::Invalid
    );
    assert_eq!(
        d.kind(1, "process.open", json!({ "name": "t", "from": [0, 0] })),
        ErrorKind::Invalid
    );
    // Ctrl+Z at the start of a line, or Ctrl+D
    d.app(
        1,
        "process.write",
        json!({ "name": "t", "b64": B64.encode(if cfg!(windows) { "\x1a\r" } else { "\x04" }) }),
    );
    assert_eq!(d.wait_exit(1), 0);
    assert_eq!(d.wait_exit(2), 0);
    assert!(d.text(1).contains("input ended"), "{}", d.text(1));
    assert_eq!(d.got(1).0, d.got(2).0);
}

#[test]
fn a_terminals_heavy_output_is_whole_too() {
    let d = Daemon::new(LONG);
    d.start(
        1,
        "t",
        "count a little",
        json!({ "terminal": { "cols": 80, "rows": 24 } }),
    );
    let mut opened = 0;
    while d.get("t")["running"] == true {
        let from = d.get("t")["kept"][0][1].as_u64().unwrap() / 2;
        d.app(2, "process.open", json!({ "name": "t", "from": [from] }));
        opened += 1;
    }
    assert!(opened > 0);
    d.app(2, "process.open", json!({ "name": "t" }));
    assert_eq!(d.wait_exit(1), 3);
    assert_eq!(d.wait_exit(2), 3);
    let whole = d.got(1).0[0].1.clone();
    assert!(String::from_utf8_lossy(&whole).contains("the end"));
    let log = d.sent.log.lock().unwrap();
    for ([(at, data), _], _) in runs(&log, 2) {
        assert!(whole[at.unwrap_or(0) as usize..].starts_with(&data));
    }
}

#[test]
fn a_process_that_doesnt_read_holds_up_nobody() {
    let d = Daemon::new(LONG);
    d.start(1, "deaf", "sleep", json!({}));
    d.start(
        1,
        "deaf terminal",
        "sleep",
        json!({ "terminal": { "cols": 80, "rows": 24 } }),
    );
    d.start(2, "a", "echo", json!({}));
    let mb = json!({ "name": "deaf", "b64": B64.encode(vec![b'x'; 1 << 20]) });
    let began = Instant::now();
    let refused = (0..40).find_map(|_| d.ask(&who(1, "app"), "process.write", mb.clone()).err());
    assert_eq!(refused.unwrap().kind, ErrorKind::Timeout);
    let mb = json!({ "name": "deaf terminal", "b64": B64.encode(vec![b'x'; 1 << 20]) });
    for i in 0..5 {
        let _ = d.ask(&who(1, "app"), "process.write", mb.clone());
        d.app(
            1,
            "process.resize",
            json!({ "name": "deaf terminal", "cols": 80 + i, "rows": 24 }),
        );
    }
    d.app(
        1,
        "process.write",
        json!({ "name": "a", "b64": B64.encode("still here\n") }),
    );
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
    d.wait_text(2, "got still here");
    d.app(1, "process.kill", json!({ "name": "deaf" }));
    d.app(1, "process.kill", json!({ "name": "deaf terminal" }));
}

#[test]
fn a_lot_of_input_arrives_in_order() {
    let d = Daemon::new(LONG);
    d.start(1, "a", "count input", json!({}));
    let all = counted(500_000);
    for part in all.chunks(300_000) {
        d.app(
            1,
            "process.write",
            json!({ "name": "a", "b64": B64.encode(part) }),
        );
    }
    d.app(1, "process.closeInput", json!({ "name": "a" }));
    d.wait_text(1, &format!("read {}, in order: true", all.len()));
    assert_eq!(d.wait_exit(1), 0);
}

#[test]
fn another_apps_process_is_the_same_as_none() {
    let d = Daemon::new(LONG);
    d.start(1, "a", "sleep", json!({}));
    let other = Caller {
        kind: Kind::Extension("x".into()),
        ..who(7, "ext:x")
    };
    for (method, _) in d.all.methods() {
        if ["process.start", "process.list"].contains(method) {
            continue;
        }
        if *method == "process.count" {
            // for the command line only
            let no = d.ask(&who(1, "app"), method, json!({})).unwrap_err();
            assert_eq!(no.kind, ErrorKind::Forbidden);
            let cli = crate::safe::fakes::cli(9);
            let all = d.ask(&cli, method, json!({})).unwrap();
            assert_eq!(all, json!({ "running": { "app": 1 } }));
            continue;
        }
        let mut params = json!({ "name": "a", "b64": "", "cols": 1, "rows": 1 });
        let theirs = d.ask(&other, method, params.clone()).unwrap_err();
        assert_eq!(theirs.kind, ErrorKind::NotFound, "{method}");
        params["name"] = json!("b");
        let none = d.ask(&who(1, "app"), method, params).unwrap_err();
        assert_eq!(
            theirs.message.replace('a', "b"),
            none.message.replace('a', "b")
        );
    }
    assert_eq!(
        d.ask(&other, "process.list", json!({})).unwrap()["processes"],
        json!([])
    );
    // the app's own phone does find it
    let phone = Caller {
        kind: Kind::Device("p".into()),
        ..who(8, "app")
    };
    assert_eq!(
        d.ask(&phone, "process.open", json!({ "name": "a" }))
            .unwrap()["process"]["attached"],
        2
    );
}

#[test]
fn a_removed_app_and_a_stopping_daemon_leave_nothing() {
    let d = Daemon::new(LONG);
    d.start(1, "a", "family", json!({ "keep": true }));
    let mine = d.grandchild(1);
    let other = who(2, "other");
    let exe = std::env::current_exe().unwrap();
    let req = json!({ "name": "a", "command": [exe, "--exact", "process::tests::child", "--nocapture"], "env": { CHILD: "family" }, "keep": true });
    d.ask(&other, "process.start", req.clone()).unwrap();
    let theirs = d.grandchild(2);
    assert_eq!(d.all.busy(), 2);
    d.all.removed("app");
    assert_eq!(
        d.kind(1, "process.get", json!({ "name": "a" })),
        ErrorKind::NotFound
    );
    ended(mine);
    assert_eq!(d.all.busy(), 1);
    assert!(alive(theirs));
    d.all.stop();
    ended(theirs);
    assert_eq!(d.all.busy(), 0);
    assert_eq!(
        d.ask(&other, "process.start", req).unwrap_err().kind,
        ErrorKind::Draining
    );
}

/// It registered again with less, or another program did in its place: the user agreed to no process any more.
#[test]
fn an_app_that_lost_the_grant_has_no_process_left() {
    let d = Daemon::new(LONG);
    d.start(1, "a", "family", json!({ "keep": true }));
    let mine = d.grandchild(1);
    let now = |grants| d.sent.apps.lock().unwrap().insert("app".into(), grants);
    // what it still may do goes on
    d.all.changed("app", &[Grant::Process]);
    assert!(alive(mine));
    now(Some(vec![Grant::Run]));
    d.all.changed("app", &[Grant::Run]);
    ended(mine);
    assert_eq!((d.all.busy(), d.all.of("app").len()), (0, 0));
    // a call that was on its way
    let exe = std::env::current_exe().unwrap();
    let req = json!({ "name": "b", "command": [exe, "--list"], "keep": true });
    assert_eq!(
        d.kind(1, "process.start", req.clone()),
        ErrorKind::Forbidden
    );
    now(None);
    d.all.removed("app");
    assert_eq!(d.kind(1, "process.start", req), ErrorKind::Forbidden);
}

#[test]
fn what_cant_be_started_is_refused() {
    let d = Daemon::new(LONG);
    let bad = [
        json!({ "name": "a", "command": [] }),
        json!({ "name": "", "command": ["x"] }),
        json!({ "name": "a" }),
        json!({ "name": "a", "command": ["no-such-program-daepilot"] }),
        json!({ "name": "a", "command": ["no-such-program-daepilot"], "terminal": { "cols": 80, "rows": 24 } }),
        json!({ "name": "a", "command": [std::env::current_exe().unwrap()], "folder": "relative" }),
        json!({ "name": "a", "command": [std::env::current_exe().unwrap()], "env": { "A=B": "1" } }),
        json!({ "name": "a", "command": [std::env::current_exe().unwrap(), "a\0b"] }),
        json!({ "name": "a", "command": [std::env::current_exe().unwrap()], "terminal": { "cols": 0, "rows": 24 } }),
    ];
    for params in bad {
        assert_eq!(
            d.kind(1, "process.start", params.clone()),
            ErrorKind::Invalid,
            "{params}"
        );
    }
    assert_eq!(d.all.busy(), 0);
    assert_eq!(d.app(1, "process.list", json!({}))["processes"], json!([]));
}

#[cfg(windows)]
#[test]
fn a_batch_file_runs_with_its_arguments() {
    let d = Daemon::new(LONG);
    let folder = std::env::temp_dir().join(format!("daepilot batch {}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("shim.cmd"),
        "@echo one %1 two %2\r\n@exit /b 5\r\n",
    )
    .unwrap();
    // the script for a Unix shell npm puts beside it
    std::fs::write(folder.join("shim"), "#!/bin/sh\n").unwrap();
    let path = format!("{};{}", folder.display(), std::env::var("PATH").unwrap());
    for terminal in [Value::Null, json!({ "cols": 80, "rows": 24 })] {
        let req = |arg: &str| json!({ "name": "b", "command": ["shim", arg, "c"], "env": { "PATH": path }, "terminal": terminal });
        d.app(1, "process.start", req("a b"));
        assert_eq!(d.wait_exit(1), 5);
        let text = d.text(1);
        assert!(
            text.contains(r#"one "a b" two "#) && text.contains('c'),
            "{text}"
        );
        if terminal.is_null() {
            d.app(1, "process.start", req("a&echo no"));
            d.wait_exit(1);
            assert!(
                d.text(1).contains(r#"one "a&echo no" two"#),
                "{}",
                d.text(1)
            );
        } else {
            assert_eq!(
                d.kind(1, "process.start", req("a&echo no")),
                ErrorKind::Invalid
            );
        }
    }
    std::fs::remove_dir_all(folder).unwrap();
}

/// Run alone (`cargo test a_child_inherits -- --ignored`): it makes a socket inheritable, which a child another test
/// starts through std meanwhile would take.
#[cfg(windows)]
#[test]
#[ignore]
fn a_child_inherits_only_its_pipes() {
    use std::net::{TcpListener, TcpStream};
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    let d = Daemon::new(LONG);
    for terminal in [Value::Null, json!({ "cols": 80, "rows": 24 })] {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let handle = socket.as_raw_socket() as usize as _;
        // SAFETY: a flag of our own live socket
        assert_ne!(
            unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) },
            0
        );
        d.start(1, "a", "sleep", json!({ "terminal": terminal }));
        d.wait_text(1, "BEGIN");
        let at = socket.local_addr().unwrap();
        drop(socket);
        let still = TcpStream::connect_timeout(&at, Duration::from_millis(500));
        assert!(still.is_err(), "the child holds our socket");
        d.app(1, "process.kill", json!({ "name": "a" }));
    }
}

#[test]
fn the_last_output_waits_for_a_connection_without_room() {
    let d = Daemon::new(LONG);
    d.sent.waiting.store(usize::MAX, Ordering::SeqCst);
    let pid = d.start(1, "a", "count what waits", json!({}))["pid"].clone();
    wait_for("its end", || {
        (!alive(pid.as_u64().unwrap() as u32)).then_some(())
    });
    // longer than what holds a pipe open is waited for
    thread::sleep(Duration::from_millis(2500));
    assert!(d.got(1).0[0].1.is_empty());
    d.sent.waiting.store(0, Ordering::SeqCst);
    assert_eq!(d.wait_exit(1), 0);
    assert!(d.got(1).0[0].1.ends_with(&counted(HELD)));
}

#[test]
fn who_has_no_room_holds_up_nobody_and_catches_up() {
    let d = Daemon::new(LONG);
    d.sent.full.store(2, Ordering::SeqCst);
    d.start(1, "a", "count", json!({}));
    d.app(2, "process.open", json!({ "name": "a" }));
    assert_eq!(d.wait_exit(1), 7);
    let whole = d.got(1).0[0].1.clone();
    check_count(&whole);
    assert_eq!(d.got(2), Run::default());
    d.sent.full.store(0, Ordering::SeqCst);
    assert_eq!(d.wait_exit(2), 7);
    let ([(at, data), _], _) = d.got(2);
    assert!(whole[at.unwrap() as usize..] == data);
}

#[test]
fn two_that_read_get_their_output_at_the_same_pace() {
    let slow = Duration::from_millis(1);
    let d = Daemon::with(
        LONG,
        Sent {
            slow,
            ..Sent::default()
        },
    );
    d.start(1, "a", "count", json!({}));
    d.app(2, "process.open", json!({ "name": "a" }));
    assert_eq!((d.wait_exit(1), d.wait_exit(2)), (json!(7), json!(7)));
    let log = d.sent.log.lock().unwrap();
    let opened = log.iter().position(|(c, ..)| *c == 2).unwrap();
    let exit = log.iter().position(|(_, e, _)| e == "process.exit");
    let bytes = |conn: u64| -> usize {
        let both = log[opened..exit.unwrap()].iter();
        both.filter(|(c, e, _)| *c == conn && e == "process.output")
            .map(|(.., p)| p["b64"].as_str().unwrap().len())
            .sum()
    };
    let (one, two) = (bytes(1), bytes(2));
    assert!(one.min(two) > one.max(two) / 2, "{one} and {two}");
}

#[test]
fn what_ended_processes_hold_has_an_end() {
    let d = Daemon::new(LONG);
    for i in 0..9 {
        d.start(1, &format!("p{i}"), "count", json!({}));
        d.wait_exit(1);
    }
    // 8 MB each: with the ninth there is one too many
    let names = || -> Vec<String> {
        let all = d.app(1, "process.list", json!({}));
        let all = all["processes"].as_array().unwrap();
        all.iter()
            .map(|p| p["name"].as_str().unwrap().into())
            .collect()
    };
    d.start(1, "running", "sleep", json!({}));
    let left = names();
    assert_eq!(left.len(), 8, "{left:?}");
    assert!(!left.contains(&"p0".into()) && !left.contains(&"p1".into()));
}
