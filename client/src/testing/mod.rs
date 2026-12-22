//! A daemon for tests, in a home of its own: a small fake in this process, written from docs/protocol.md, or the real
//! one when `DAEPILOT_BIN` names it. Tests written against this run on both.

mod fake;

use crate::{Client, Error, Link, Options, home};
use daepilot_protocol::Grant;
use fake::Fake;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub struct TestDaemon {
    pub home: PathBuf,
    runs: Runs,
}

enum Runs {
    Fake(Fake),
    /// `daepilot daemon run`, and its binary
    Real(Child, PathBuf),
    No,
}

impl TestDaemon {
    /// `name`: of the test; its home is a temporary folder.
    pub fn start(name: &str) -> TestDaemon {
        let home = std::env::temp_dir().join(format!("daepilot-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let mut d = TestDaemon {
            home,
            runs: Runs::No,
        };
        d.consent(true);
        d.start_again();
        d
    }

    /// After `stop`: a new daemon in the same home.
    pub fn start_again(&mut self) {
        let Some(bin) = std::env::var_os("DAEPILOT_BIN").map(PathBuf::from) else {
            self.runs = Runs::Fake(Fake::serve(&self.home));
            return;
        };
        let mut cmd = command(&bin, &self.home);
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

    pub fn stop(&mut self) {
        match std::mem::replace(&mut self.runs, Runs::No) {
            Runs::Fake(f) => f.stop(),
            Runs::Real(mut child, bin) => {
                let _ = command(&bin, &self.home).args(["daemon", "stop"]).status();
                if !wait(|| child.try_wait().is_ok_and(|s| s.is_some())) {
                    let _ = child.kill();
                }
            }
            Runs::No => {}
        }
    }

    pub fn real(&self) -> bool {
        std::env::var_os("DAEPILOT_BIN").is_some()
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

    /// Options for an app called `app`, holding `process`.
    pub fn options(&self, app: &str) -> Options {
        Options {
            home: self.home.clone(),
            start: false,
            ..Options::new(app, app, "1.0.0", &[Grant::Process])
        }
    }

    /// A client that has connected.
    pub fn client(&self, app: &str) -> Client {
        let c = Client::new(self.options(app), |_, _| {});
        c.wait(Duration::from_secs(20)).unwrap();
        c
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        self.stop();
        // one a client started
        if let (Some(bin), Some(_)) = (std::env::var_os("DAEPILOT_BIN"), home::info(&self.home)) {
            let _ = command(Path::new(&bin), &self.home)
                .args(["daemon", "stop"])
                .status();
        }
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn command(bin: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.env("DAEPILOT_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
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
