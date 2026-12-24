//! The `daepilot` command.

pub(crate) mod install;
mod link;
mod show;
mod start;
mod uninstall;

use crate::autostart;
use crate::consent::{Dialogs, FromFile};
use crate::env;
use crate::module::Consent;
use crate::remote;
use crate::safe;
use crate::server::{self, Limits, Options, Refused, VERSION, files};
use crate::tasks;
use link::Link;
use serde_json::json;
use show::What;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const HELP: &str = "daepilot: apps run on the agent their user already has

Usage: daepilot <command>

  status                    what runs, for which app
  open                      the same as a page in your browser: the dashboard
  tasks                     what apps gave your agents to do
  tasks stop <id>           stop one of them
  usage                     how much each app had your agents work
  extensions                what apps have daepilot keep running
  extensions log <name>     what one of them wrote, and when it started and ended
  extensions stop <name>    stop one, until it is started again
  extensions start <name>
  apps                      the apps you allowed
  apps remove <id>          take back what you allowed an app
  devices                   the phones and computers that may connect
  devices remove <id>       one of them may not any more
  remote off                no device may, until an app turns it on again
  remote reset              a phone is lost, or a key: turn remote access off,
                            remove all devices and make a new key. The daemon
                            restarts, which ends what it runs

  daemon start              start the daemon, unless it runs
  daemon stop [--when-idle] stop it, now or once nothing is running
  daemon status             whether it runs
  daemon run                run it here, in this terminal
  install                   put this program in the daemon's folder, unless a newer one
                            is there
  autostart on|off|status   whether the daemon starts when you log in
  uninstall [--yes]         remove all of it: the start at login, the daemon and its
                            folder with all that is in it
  --version, --help

With --json, status, tasks, usage, extensions, their log, apps and devices are for
a program to read.
With --watch, status goes on until Ctrl+C. open --url only prints the address.

Its files are in ~/.daepilot, or in the folder DAEPILOT_HOME names.";

/// The exit code of a daemon that found another one.
const ALREADY_RUNNING: u8 = 3;

#[derive(Debug, PartialEq)]
enum Command {
    Help,
    Version,
    Run {
        consent: Option<PathBuf>,
    },
    Start,
    Env,
    #[cfg(windows)]
    Interrupt(u32),
    Agent {
        port: u16,
        args: Vec<String>,
    },
    Stop {
        when_idle: bool,
    },
    Status,
    Install,
    Autostart(Option<bool>),
    Show {
        what: What,
        json: bool,
    },
    Watch {
        json: bool,
    },
    Open {
        url: bool,
    },
    StopTask(String),
    Log {
        name: String,
        json: bool,
    },
    /// starts or stops an extension
    Extension {
        name: String,
        start: bool,
    },
    Remove(String),
    RemoveDevice(String),
    RemoteOff,
    Reset,
    Uninstall {
        yes: bool,
    },
}

fn parse(args: &[String]) -> Result<Command, String> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    Ok(match args.as_slice() {
        [] | ["--help" | "-h" | "help"] => Command::Help,
        ["--version" | "-V"] => Command::Version,
        ["daemon", "run"] => Command::Run { consent: None },
        // for automated runs, so not in the help
        ["daemon", "run", "--consent", file] => Command::Run {
            consent: Some(file.into()),
        },
        ["daemon", "start"] => Command::Start,
        // for the daemon's own use, see `env`
        ["daemon", "env"] => Command::Env,
        // the same, see `process::interrupt`
        #[cfg(windows)]
        ["daemon", "interrupt", pid] => {
            Command::Interrupt(pid.parse().map_err(|_| format!("not a process: {pid}"))?)
        }
        // for tests, see `agent`
        ["daemon", "agent", port, args @ ..] => Command::Agent {
            port: port.parse().map_err(|_| format!("not a port: {port}"))?,
            args: args.iter().map(|a| a.to_string()).collect(),
        },
        ["daemon", "stop"] => Command::Stop { when_idle: false },
        ["daemon", "stop", "--when-idle"] => Command::Stop { when_idle: true },
        ["daemon", "status"] => Command::Status,
        ["install"] => Command::Install,
        ["autostart", "on"] => Command::Autostart(Some(true)),
        ["autostart", "off"] => Command::Autostart(Some(false)),
        ["autostart", "status"] => Command::Autostart(None),
        ["open"] => Command::Open { url: false },
        ["open", "--url"] => Command::Open { url: true },
        ["status", "--watch"] => Command::Watch { json: false },
        ["status", "--watch", "--json"] | ["status", "--json", "--watch"] => {
            Command::Watch { json: true }
        }
        [
            what @ ("status" | "apps" | "tasks" | "usage" | "devices" | "extensions"),
            json @ ..,
        ] if matches!(json, [] | ["--json"]) => Command::Show {
            what: match *what {
                "status" => What::Status,
                "apps" => What::Apps,
                "tasks" => What::Tasks,
                "usage" => What::Usage,
                "extensions" => What::Extensions,
                _ => What::Devices,
            },
            json: !json.is_empty(),
        },
        ["extensions", "log", name, json @ ..] if matches!(json, [] | ["--json"]) => Command::Log {
            name: name.to_string(),
            json: !json.is_empty(),
        },
        ["extensions", what @ ("start" | "stop"), name] => Command::Extension {
            name: name.to_string(),
            start: *what == "start",
        },
        ["tasks", "stop", id] => Command::StopTask(id.to_string()),
        ["devices", "remove", id] => Command::RemoveDevice(id.to_string()),
        ["remote", "off"] => Command::RemoteOff,
        ["apps", "remove", id] => Command::Remove(id.to_string()),
        ["remote", "reset"] => Command::Reset,
        ["uninstall"] => Command::Uninstall { yes: false },
        ["uninstall", "--yes"] => Command::Uninstall { yes: true },
        other => return Err(format!("unknown command: {}\n\n{HELP}", other.join(" "))),
    })
}

/// Runs a command, prints what it says and returns its exit code.
pub fn run(args: &[String]) -> u8 {
    let result = parse(args).map_err(|e| (2, e)).and_then(|c| match c {
        Command::Help => Ok(HELP.into()),
        Command::Version => Ok(format!("daepilot {VERSION}")),
        Command::Env => env::say()
            .map(|()| String::new())
            .map_err(|e| (1, e.to_string())),
        #[cfg(windows)]
        Command::Interrupt(pid) => crate::process::interrupt(pid)
            .map(|()| String::new())
            .map_err(|e| (1, e.to_string())),
        Command::Agent { port, args } => agent(port, &args)
            .map(|()| String::new())
            .map_err(|e| (1, e.to_string())),
        c => home()
            .and_then(|(home, named)| on_home(c, &home, named))
            .map_err(|e| (1, e)),
    });
    match result {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err((code, text)) if text == RUNNING => {
            eprintln!("{text}");
            if code == 1 { ALREADY_RUNNING } else { code }
        }
        Err((code, text)) => {
            eprintln!("{text}");
            code
        }
    }
}

const RUNNING: &str = "a daemon already runs here";
const NOT_RUNNING: &str = "the daemon isn't running";

/// The daemon's folder, and whether `DAEPILOT_HOME` names it.
fn home() -> Result<(PathBuf, bool), String> {
    if let Some(h) = std::env::var_os("DAEPILOT_HOME").filter(|h| !h.is_empty()) {
        let h = PathBuf::from(h);
        // the daemon has another working folder than who starts it
        return if h.is_absolute() {
            Ok((h, true))
        } else {
            Err("DAEPILOT_HOME must be a full path".into())
        };
    }
    Ok((usual_home().ok_or("no home folder")?, false))
}

pub(crate) fn usual_home() -> Option<PathBuf> {
    std::env::home_dir().map(|h| h.join(".daepilot"))
}

fn on_home(c: Command, home: &Path, named: bool) -> Result<String, String> {
    match c {
        Command::Run { consent } => serve(home, named, consent),
        Command::Start => {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let mut info = start::start(home, &exe)?;
            if install::is_place(home, &exe) {
                info = install::renew(home, info);
            }
            Ok(format!(
                "the daemon runs: pid {}, port {}",
                info.pid, info.port
            ))
        }
        Command::Stop { when_idle } => stop(home, when_idle),
        Command::Status => {
            let s = Link::open(home)?.call("daemon.status", json!({}))?;
            let draining = if s["draining"] == true {
                ", stops when idle"
            } else {
                ""
            };
            let nobody = match s["cannotAsk"].as_str() {
                Some(why) => format!("\nnobody can be asked, so every app is refused: {why}"),
                None => String::new(),
            };
            Ok(format!(
                "the daemon runs: version {}, pid {}, {} connected, {} busy{draining}{nobody}",
                s["version"].as_str().unwrap_or("?"),
                s["pid"],
                // not this command itself
                s["connections"].as_u64().unwrap_or(1).saturating_sub(1),
                s["busy"]
            ))
        }
        Command::Install => install::install(home),
        Command::Autostart(set) => {
            entries_of(home);
            if let Some(on) = set {
                autostart::set(on).map_err(|e| format!("can't change it: {e}"))?;
                autostart::forget(home);
            }
            if !autostart::is_on().map_err(|e| e.to_string())? {
                return Ok("the daemon doesn't start when you log in".into());
            }
            let parts = autostart::parts(home).join(" and ");
            let why = if parts.is_empty() { "" } else { ", for " };
            Ok(format!("the daemon starts when you log in{why}{parts}"))
        }
        Command::Show { what, json } => show::show(home, what, json),
        Command::Watch { json } => show::watch(home, json),
        Command::Open { url } => show::open(home, url),
        Command::Log { name, json } => show::log(home, &name, json),
        Command::Extension { name, start } => {
            let (method, is) = if start {
                ("extension.start", "started")
            } else {
                ("extension.stop", "stopped")
            };
            Link::open(home)?.call(method, json!({ "name": name }))?;
            Ok(format!("{name} is {is}"))
        }
        Command::StopTask(id) => {
            let id = show::task_id(home, &id)?;
            Link::open(home)?.call("task.stop", json!({ "id": id }))?;
            Ok(format!("{id} is stopped"))
        }
        Command::RemoveDevice(id) => {
            let id = show::device_id(home, &id)?;
            Link::open(home)?.call("device.remove", json!({ "id": id }))?;
            Ok("it is removed".into())
        }
        Command::RemoteOff => {
            Link::open(home)?.call("remote.disable", json!({}))?;
            Ok("remote access is off".into())
        }
        Command::Remove(id) => {
            Link::open(home)?.call("app.remove", json!({ "app": id }))?;
            Ok(format!("{id} is removed"))
        }
        Command::Reset => reset(home),
        Command::Uninstall { yes } => uninstall::uninstall(home, yes),
        Command::Help | Command::Version | Command::Env | Command::Agent { .. } => {
            Ok(String::new())
        }
        #[cfg(windows)]
        Command::Interrupt(_) => Ok(String::new()),
    }
}

/// `--consent`, for an automated run whose daemon somebody else starts: a client, or the daemon it takes the place of.
fn answers_from() -> Option<PathBuf> {
    std::env::var_os("DAEPILOT_CONSENT").map(PathBuf::from)
}

/// An agent's program for a test: it does nothing itself, but passes its arguments, its folder and its input on to the
/// test, which listens at `port`, and says what comes back.
fn agent(port: u16, args: &[String]) -> std::io::Result<()> {
    use std::io::Write;
    let mut test = std::net::TcpStream::connect(("127.0.0.1", port))?;
    let started = json!({ "args": args, "cwd": std::env::current_dir()? });
    test.write_all(format!("{started}\n").as_bytes())?;
    let mut to = test.try_clone()?;
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin(), &mut to);
        let _ = to.shutdown(std::net::Shutdown::Write);
    });
    std::io::copy(&mut test, &mut std::io::stdout()).map(drop)
}

/// Lets this command change what starts with the computer. Not in an automated run: the entries are the user's.
fn entries_of(home: &Path) {
    if answers_from().is_none() {
        autostart::serves(home);
    }
}

fn serve(home: &Path, named: bool, file: Option<PathBuf>) -> Result<String, String> {
    // a new one wouldn't know of it, and would ask in a dialog
    let alone = file.is_some();
    let file = file.or_else(answers_from);
    let answered = file.is_some();
    let consent: Arc<dyn Consent> = match file {
        None => {
            autostart::serves(home);
            Arc::new(Dialogs::default())
        }
        Some(file) => {
            // the user's own daemon always asks
            let same = |a: &Path, b: &Path| {
                a == b
                    || std::fs::canonicalize(a)
                        .is_ok_and(|a| std::fs::canonicalize(b).is_ok_and(|b| a == b))
            };
            let own = || usual_home().is_none_or(|u| same(&u, home));
            let refused = "--consent needs a DAEPILOT_HOME of its own";
            if !named || own() {
                return Err(refused.into());
            }
            safe::create_dir(home).map_err(|e| e.to_string())?;
            // spelled in another way, it's known only once it's there
            if own() {
                return Err(refused.into());
            }
            let warning = format!(
                "CONSENT COMES FROM A FILE, NOBODY IS ASKED: {}",
                file.display()
            );
            eprintln!("{warning}");
            files::log(home, &warning);
            if let Some(dir) = std::env::var_os("DAEPILOT_AGENTS") {
                tasks::only_in(dir.into());
            }
            Arc::new(FromFile {
                file,
                home: home.into(),
            })
        }
    };
    start::take_ctrl_c();
    let nobody = consent.cannot();
    let options = Options {
        consent,
        modules: Box::new(crate::wiring::modules),
        limits: Limits::default(),
    };
    // before the extensions start. Never in a test: it runs the user's own files
    if !answered {
        env::ask_ahead(home);
    }
    match server::serve(home, options) {
        Ok(daemon) => {
            install::tidy(home);
            if let Some(why) = nobody {
                let line = format!("nobody can be asked, so every app is refused: {why}");
                eprintln!("{line}");
                files::log(home, &line);
            }
            #[cfg(unix)]
            crate::unix::on_end(daemon.stopper()).map_err(|e| e.to_string())?;
            if daemon.wait() && !alone {
                files::log(home, "a newer daemon takes over");
                if let Err(e) = start::start(home, &install::place(home)) {
                    files::log(home, &format!("it can't be started: {e}"));
                }
            }
            Ok("stopped".into())
        }
        Err(Refused::Running) => Err(RUNNING.into()),
        Err(Refused::Failed(e)) => {
            files::log(home, &format!("can't start: {e}"));
            Err(e)
        }
    }
}

fn stop(home: &Path, when_idle: bool) -> Result<String, String> {
    if !files::lock_held(home) {
        // after a crash an app is about to start it again
        if home.is_dir()
            && let Ok(Some(_alone)) = files::take_lock(home)
        {
            let _ = safe::create(&files::stopped_file(home));
        }
        return Err(NOT_RUNNING.into());
    }
    let mut link = Link::open(home)?;
    let busy = link.call("daemon.status", json!({}))?["busy"]
        .as_u64()
        .unwrap_or(0);
    link.call("daemon.stop", json!({ "whenIdle": when_idle }))?;
    if when_idle && busy > 0 {
        return Ok(format!("{busy} still running: the daemon stops after that"));
    }
    let until = Instant::now() + Duration::from_secs(20);
    while files::lock_held(home) {
        if Instant::now() > until {
            return Err("the daemon was asked to stop but still runs".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok("the daemon stopped".into())
}

/// Not a method of the daemon: an app has no business here, and it works when the daemon doesn't. The daemon has it all
/// in its memory, so it's stopped, and its lock keeps out the one an app may start meanwhile.
fn reset(home: &Path) -> Result<String, String> {
    if !home.is_dir() {
        return Ok("there is nothing to reset".into());
    }
    let ran = files::lock_held(home);
    // those that are connected hear it. When it doesn't answer it goes without
    let told = remove_devices(home).unwrap_or(0);
    let lock = alone(home).map_err(|e| format!("it isn't reset, try again: {e}"))?;
    entries_of(home);
    let done = remote::reset(home, autostart::Part::system());
    drop(lock);
    let again = if ran {
        std::env::current_exe()
            .map_err(|e| e.to_string())
            .and_then(|exe| start::start(home, &exe))
            .map(drop)
    } else {
        Ok(())
    };
    let n = told + done.map_err(|e| e.to_string())?;
    again.map_err(|e| format!("it is reset, but the daemon doesn't start again: {e}"))?;
    let devices = if n == 1 {
        "1 device is"
    } else {
        &format!("{n} devices are")
    };
    Ok(format!(
        "remote access is off, {devices} removed, and there is a new key. To use a device again, turn it on in the app and pair it"
    ))
}

/// Has the daemon remove every device. How many there were.
fn remove_devices(home: &Path) -> Result<usize, String> {
    let mut link = Link::open(home)?;
    let all = link.call("device.list", json!({}))?;
    let ids = all["devices"].as_array().into_iter().flatten();
    let mut n = 0;
    for d in ids {
        link.call("device.remove", json!({ "id": d["id"] }))?;
        n += 1;
    }
    Ok(n)
}

/// Stops the daemon, and keeps another from starting for as long as the lock is held.
fn alone(home: &Path) -> Result<File, String> {
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        // it may end by itself meanwhile
        if files::lock_held(home)
            && let Err(e) = stop(home, false)
            && files::lock_held(home)
        {
            return Err(e);
        }
        match files::take_lock(home).map_err(|e| e.to_string())? {
            Some(lock) => return Ok(lock),
            None if Instant::now() > until => return Err("a daemon keeps running".into()),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(line: &str) -> Result<Command, String> {
        parse(
            &line
                .split_whitespace()
                .map(String::from)
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn commands() {
        assert_eq!(p(""), Ok(Command::Help));
        assert_eq!(p("-V"), Ok(Command::Version));
        assert_eq!(
            p("daemon stop --when-idle"),
            Ok(Command::Stop { when_idle: true })
        );
        assert_eq!(
            p("daemon run --consent f"),
            Ok(Command::Run {
                consent: Some("f".into())
            })
        );
        // what an agent is given is its own business
        assert_eq!(
            p("daemon agent 80 --version -p"),
            Ok(Command::Agent {
                port: 80,
                args: vec!["--version".into(), "-p".into()]
            })
        );
        assert_eq!(p("install"), Ok(Command::Install));
        assert_eq!(p("autostart off"), Ok(Command::Autostart(Some(false))));
        assert_eq!(p("autostart status"), Ok(Command::Autostart(None)));
        assert_eq!(p("uninstall"), Ok(Command::Uninstall { yes: false }));
        assert_eq!(p("uninstall --yes"), Ok(Command::Uninstall { yes: true }));
        let show = |what, json| Ok(Command::Show { what, json });
        assert_eq!(p("status"), show(What::Status, false));
        assert_eq!(p("usage --json"), show(What::Usage, true));
        assert_eq!(
            p("status --json --watch"),
            Ok(Command::Watch { json: true })
        );
        assert_eq!(p("open --url"), Ok(Command::Open { url: true }));
        assert_eq!(p("tasks stop t1"), Ok(Command::StopTask("t1".into())));
        let name = || "x".to_string();
        assert_eq!(p("extensions"), show(What::Extensions, false));
        assert_eq!(
            p("extensions log x --json"),
            Ok(Command::Log {
                name: name(),
                json: true
            })
        );
        assert_eq!(
            p("extensions stop x"),
            Ok(Command::Extension {
                name: name(),
                start: false
            })
        );
        assert_eq!(p("remote off"), Ok(Command::RemoteOff));
        assert_eq!(p("apps remove a.b"), Ok(Command::Remove("a.b".into())));
        for bad in [
            "fly",
            "daemon",
            "daemon stop now",
            "apps remove",
            "daemon start --consent f",
            "install here",
            "autostart",
            "tasks --watch",
            "tasks stop",
            "extensions log",
        ] {
            assert!(
                p(bad)
                    .unwrap_err()
                    .starts_with(&format!("unknown command: {bad}")),
                "{bad}"
            );
        }
        assert!(!HELP.contains("--consent"));
    }

    #[test]
    fn a_file_never_answers_for_the_usual_home() {
        let home = crate::server::tests::Home::new();
        let file = Some(PathBuf::from("x"));
        assert!(
            serve(&home.0, false, file.clone())
                .unwrap_err()
                .contains("--consent")
        );
        assert!(
            serve(&usual_home().unwrap(), true, file)
                .unwrap_err()
                .contains("--consent")
        );
    }
}
