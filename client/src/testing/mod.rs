//! A daemon for an app's own tests, in a home of its own, with an agent that does what the test says and without
//! anybody who is asked. It's a small fake in this process, written from docs/protocol.md, or the real one when
//! `DAEPILOT_BIN` names it: tests written against this run on both.
//!
//! It can't reach the user's daemon, agents or logins, `DAEPILOT_BIN` or not. The fake has no agent but the scripted
//! one, and the real one looks for agents in a folder of the test only, where that is. What runs in either has an
//! environment with nothing of the user's in it; a process that the app gives its own (`base_env`) has that. And from
//! the first `TestDaemon::start` on, a client in this process that would use the user's own home is refused.
//!
//! The fake has no extensions, devices or dashboard: what is about those is `unknown_method`. All its tasks run at once.
//! Of a JSON Schema it checks `type`, `enum`, `required`, `properties` and `items`.

mod apart;
mod fake;
mod real;
mod script;

pub use script::Turn;

use crate::link::lock;
use crate::{Client, Error, Link, Options, home};
use apart::Env;
use daepilot_protocol::{AgentInfo, Failure, Grant, Hold, Way};
use fake::Fake;
use script::Script;
use serde_json::Value;
use std::collections::HashMap;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// A daemon that ends with this value, and its home with it.
pub struct TestDaemon {
    /// its folder, for `Options::home`
    pub home: PathBuf,
    /// an empty one for tasks to work in
    pub folder: PathBuf,
    script: Script,
    /// the fake's
    tasks: fake::Tasks,
    runs: Runs,
}

enum Runs {
    Fake(Fake),
    /// `daepilot daemon run`, and its binary
    Real(Child, PathBuf),
    No,
}

/// The homes of this process's test daemons, and the environment of a real one there.
static HOMES: Mutex<Option<HashMap<PathBuf, Option<Env>>>> = Mutex::new(None);

/// Whether a client may use `home`. Once there was a test daemon: not the user's own.
pub(crate) fn may_use(home: &Path) -> Result<(), Error> {
    let homes = lock(&HOMES);
    let Some(homes) = &*homes else {
        return Ok(());
    };
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.into());
    let mut own = home::usual().into_iter().chain([home::default_home()]);
    if homes.contains_key(home) || !own.any(|own| real(&own) == real(home)) {
        return Ok(());
    }
    let why = "a test can't use the user's own daemon: take the options of its TestDaemon";
    Err(Error::Untrusted(why.into()))
}

/// Before a client starts a daemon in `home`: one of a test's gets the test's environment, not this process's.
pub(crate) fn starts(home: &Path, cmd: &mut Command) -> Result<(), Error> {
    match lock(&HOMES).as_ref().and_then(|h| h.get(home)) {
        Some(Some(env)) => {
            cmd.env_clear().envs(env.iter().map(|(k, v)| (k, v)));
            Ok(())
        }
        Some(None) => Err(Error::NoDaemon("the test's fake daemon was stopped".into())),
        None => Ok(()),
    }
}

impl TestDaemon {
    /// `name`: of the test; its home is a temporary folder.
    pub fn start(name: &str) -> TestDaemon {
        // tests run at once, and more than one may use the name
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let (pid, n) = (std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let home = std::env::temp_dir().join(format!("daepilot-{name}-{pid}-{n}"));
        let _ = std::fs::remove_dir_all(&home);
        let folder = home.with_extension("folder");
        let _ = std::fs::remove_dir_all(&folder);
        for dir in [&home, &folder] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let script = Script::default();
        let env = binary().map(|bin| real::prepare(&bin, &home, script.clone()));
        lock(&HOMES)
            .get_or_insert_default()
            .insert(home.clone(), env);
        let mut d = TestDaemon {
            home,
            folder,
            tasks: fake::Tasks::new(script.clone()),
            script,
            runs: Runs::No,
        };
        d.consent(true);
        d.start_again();
        d
    }

    /// After `stop`: a new daemon in the same home.
    pub fn start_again(&mut self) {
        let Some(bin) = binary() else {
            self.runs = Runs::Fake(Fake::serve(&self.home, self.tasks.clone()));
            return;
        };
        let mut cmd = self.command(&bin);
        // no dialog: the answer is in a file
        cmd.args(["daemon", "run", "--consent"]).arg(self.answer());
        let child = cmd
            .spawn()
            .unwrap_or_else(|e| panic!("{}: {e}", bin.display()));
        let pid = child.id();
        self.runs = Runs::Real(child, bin);
        let answers = || {
            let info = home::info(&self.home).filter(|i| i.pid == pid);
            info.is_some_and(|i| TcpStream::connect(("127.0.0.1", i.port)).is_ok())
        };
        assert!(wait(answers), "the daemon doesn't answer");
    }

    /// As when the user stops it.
    pub fn stop(&mut self) {
        match std::mem::replace(&mut self.runs, Runs::No) {
            Runs::Fake(f) => f.stop(),
            Runs::Real(mut child, bin) => {
                let _ = self.command(&bin).args(["daemon", "stop"]).status();
                if !wait(|| child.try_wait().is_ok_and(|s| s.is_some())) {
                    let _ = child.kill();
                }
            }
            Runs::No => {}
        }
    }

    /// As when the user removes the app: its connections end, and it isn't let in before they say yes again.
    pub fn remove(&self, app: &str) {
        match &self.runs {
            Runs::Fake(f) => f.remove(app),
            Runs::Real(_, bin) => {
                let done = self.command(bin).args(["apps", "remove", app]).status();
                assert!(done.unwrap().success(), "{app} wasn't removed");
            }
            Runs::No => panic!("no daemon runs"),
        }
    }

    /// Whether it is the real one, which `DAEPILOT_BIN` names.
    pub fn real(&self) -> bool {
        binary().is_some()
    }

    /// What plays the user's agent from the next turn on: it gives its answer, a text or data for a task with a
    /// schema, or `Value::Null` when it has said it all. `ErrorKind::AgentLogin`, `AgentLimit` and `AgentFailed` are
    /// how it can fail. Without this it answers with the prompt.
    pub fn agent<R: Into<Value>>(
        &self,
        f: impl Fn(&mut Turn) -> Result<R, Failure> + Send + Sync + 'static,
    ) {
        self.script.set(f);
    }

    /// The agents of this computer from now on, made with `agent`; none is a computer without one. Whichever takes a
    /// task, the script plays it. Only for the fake: a real daemon has the scripted one and no other.
    pub fn agents(&self, all: Vec<AgentInfo>) {
        assert!(!self.real(), "the agents of a real daemon can't be changed");
        self.tasks.agents(all);
    }

    /// How long a process without `keep` outlives its last connection.
    pub fn lease(&self) -> Duration {
        if self.real() {
            Duration::from_secs(10)
        } else {
            fake::LEASE
        }
    }

    fn answer(&self) -> PathBuf {
        self.home.join("consent")
    }

    /// What the person at the computer says from now on.
    pub fn consent(&self, yes: bool) {
        std::fs::write(self.answer(), if yes { "allow" } else { "deny" }).unwrap();
    }

    /// How often the person was asked, over all daemons of this home.
    pub fn asked(&self) -> usize {
        let log = std::fs::read_to_string(self.home.join("daemon.log")).unwrap_or_default();
        log.lines()
            .filter(|l| l.contains("NOBODY WAS ASKED"))
            .count()
    }

    /// Options for an app called `app`, with the grants to give tasks, in folders too, and to run processes. For the
    /// grants of your app: `Options { grants, ..d.options("app") }`.
    pub fn options(&self, app: &str) -> Options {
        let grants = [Grant::Run, Grant::Folder, Grant::Process];
        Options {
            home: self.home.clone(),
            start: false,
            ..Options::new(app, app, "1.0.0", &grants)
        }
    }

    /// A client that has connected.
    pub fn client(&self, app: &str) -> Client {
        let c = Client::new(self.options(app), |_, _| {});
        c.wait(Duration::from_secs(20)).unwrap();
        c
    }

    /// For a program that the test starts, your app itself for one: with these variables its client uses this daemon,
    /// and can't start another.
    pub fn env(&self) -> [(&'static str, PathBuf); 2] {
        [
            ("DAEPILOT_HOME", self.home.clone()),
            ("DAEPILOT_BIN", self.home.join("only the test starts it")),
        ]
    }

    fn command(&self, bin: &Path) -> Command {
        let homes = lock(&HOMES);
        let env = homes.as_ref().and_then(|h| h.get(&self.home)?.as_ref());
        let mut cmd = real::command(bin, env.expect("a home of a real daemon"));
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
        cmd
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        self.stop();
        // one a client started
        if let (Some(bin), Some(_)) = (binary(), home::info(&self.home)) {
            let _ = self.command(&bin).args(["daemon", "stop"]).status();
        }
        for dir in [&self.home, &self.folder] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn binary() -> Option<PathBuf> {
    let bin = std::env::var_os("DAEPILOT_BIN").filter(|b| !b.is_empty());
    bin.map(PathBuf::from)
}

/// An agent for `TestDaemon::agents`, installed and logged in, that can be held to a task as far as `hold` says.
pub fn agent(id: &str, hold: Hold) -> AgentInfo {
    let way = Way {
        hold,
        why: (hold != Hold::Strict).then(|| "It can't be held to it.".into()),
    };
    AgentInfo {
        id: id.into(),
        name: id.into(),
        installed: true,
        version: Some("1.0.0".into()),
        logged_in: Some(true),
        answers: way.clone(),
        folder: way.clone(),
        read_only: way,
        forks: true,
    }
}

/// Until `what` holds, at most 20 s: whether it did.
pub fn wait(mut what: impl FnMut() -> bool) -> bool {
    let began = Instant::now();
    while !what() {
        if began.elapsed() > Duration::from_secs(20) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    true
}

/// Whether a link is down because of `kind`.
pub fn refused(link: &Link, kind: daepilot_protocol::ErrorKind) -> bool {
    matches!(link, Link::Down(e) if Error::kind(e) == Some(kind))
}
