//! The daemon's files, and starting it.

use crate::Error;
use semver::Version;
use serde::Deserialize;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long `daepilot daemon start` may take.
const START_MAX: Duration = Duration::from_secs(20);
/// `daepilot install`: another one may be at work, a virus scanner looks at the new program, the old daemon ends.
const INSTALL_MAX: Duration = Duration::from_secs(60);

/// `daemon.json`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonInfo {
    /// its process
    pub pid: u32,
    /// where it listens, on 127.0.0.1
    pub port: u16,
    /// its own, such as `0.1.0`
    pub version: String,
    /// the newest version of the protocol it speaks
    pub protocol: u32,
    /// in ms since 1970
    pub started_at: u64,
}

/// `DAEPILOT_HOME`, or `~/.daepilot`.
pub fn default_home() -> PathBuf {
    match std::env::var_os("DAEPILOT_HOME").filter(|h| !h.is_empty()) {
        Some(h) => h.into(),
        None => usual().unwrap_or_else(|| ".daepilot".into()),
    }
}

/// `~/.daepilot`, the user's own.
pub fn usual() -> Option<PathBuf> {
    Some(std::env::home_dir()?.join(".daepilot"))
}

/// The daemon's binary: `DAEPILOT_BIN`, then the one installed in `home`, then `PATH`.
pub fn binary(home: &Path) -> Option<PathBuf> {
    if let Some(bin) = std::env::var_os("DAEPILOT_BIN").filter(|b| !b.is_empty()) {
        return Some(bin.into());
    }
    let name = if cfg!(windows) {
        "daepilot.exe"
    } else {
        "daepilot"
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::iter::once(home.join("bin"))
        .chain(std::env::split_paths(&path).filter(|d| d.is_absolute()))
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}

/// What the daemon wrote when it started. It may have ended since without taking this away.
pub fn info(home: &Path) -> Option<DaemonInfo> {
    serde_json::from_str(&std::fs::read_to_string(home.join("daemon.json")).ok()?).ok()
}

/// Whether the user stopped the daemon. It tells who is connected; who isn't, reads it here.
pub fn stopped(home: &Path) -> bool {
    home.join("daemon.stopped").exists()
}

pub fn read_token(path: &Path) -> Option<String> {
    let token = std::fs::read_to_string(path).ok()?.trim().to_string();
    (!token.is_empty()).then_some(token)
}

pub fn app_token(home: &Path, app: &str) -> PathBuf {
    home.join("clients").join(format!("{app}.token"))
}

/// Keeps a token for this user only, never half written.
pub fn write_token(path: &Path, token: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut make = std::fs::DirBuilder::new();
    make.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut make, 0o700);
    make.create(dir)?;
    let tmp = path.with_extension(format!(
        "{}.{:x}.tmp",
        std::process::id(),
        crate::ws::random()
    ));
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create_new(true);
    // Windows: the user's profile is the user's own already
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
    let done = open
        .open(&tmp)
        .and_then(|mut f| f.write_all(token.as_bytes()))
        .and_then(|()| replace(&tmp, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

/// Runs `daepilot daemon start`, which returns once a daemon answers.
pub fn start(home: &Path) -> Result<(), Error> {
    let bin = binary(home).ok_or_else(|| Error::NoDaemon("daepilot isn't installed".into()))?;
    run(&bin, &["daemon", "start"], home, START_MAX).map(drop)
}

/// Windows refuses while the app's other copy or a virus scanner has the old one open.
fn replace(new: &Path, old: &Path) -> std::io::Result<()> {
    for _ in 0..20 {
        match std::fs::rename(new, old) {
            Err(e) if cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied => {
                std::thread::sleep(Duration::from_millis(10));
            }
            done => return done,
        }
    }
    std::fs::rename(new, old)
}

/// Runs the `install` of a program the app brought: afterwards it's in `home`, or a newer one is.
pub fn install(program: &Path, home: &Path) -> Result<(), Error> {
    run(program, &["install"], home, INSTALL_MAX).map(drop)
}

/// The version of a program the app brought.
pub fn version(program: &Path, home: &Path) -> Option<Version> {
    let said = run(program, &["--version"], home, INSTALL_MAX).ok()?;
    Some(parse(said.trim().strip_prefix("daepilot ")?))
}

/// One that can't be read is older than any.
pub fn parse(version: &str) -> Version {
    Version::parse(version).unwrap_or(Version::new(0, 0, 0))
}

fn run(bin: &Path, args: &[&str], home: &Path, max: Duration) -> Result<String, Error> {
    let failed = |e: &dyn std::fmt::Display| {
        Error::NoDaemon(format!("{} {}: {e}", bin.display(), args.join(" ")))
    };
    // a daemon must not hold a pipe of ours open; one that says its version starts none
    let says = args == ["--version"];
    let mut cmd = Command::new(bin);
    #[cfg(feature = "testing")]
    crate::testing::starts(home, &mut cmd)?;
    cmd.args(args)
        .env("DAEPILOT_HOME", home)
        .stdin(Stdio::null())
        .stdout(if says { Stdio::piped() } else { Stdio::null() })
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd.spawn().map_err(|e| failed(&e))?;
    let began = Instant::now();
    loop {
        match child.try_wait().map_err(|e| failed(&e))? {
            Some(status) if status.success() => break,
            Some(status) => return Err(failed(&status)),
            None if began.elapsed() > max => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(failed(&"no answer"));
            }
            None => std::thread::sleep(Duration::from_millis(30)),
        }
    }
    let mut said = String::new();
    if let Some(out) = child.stdout.take() {
        let _ = out.take(200).read_to_string(&mut said);
    }
    Ok(said)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As a virus scanner does.
    #[cfg(windows)]
    #[test]
    fn a_token_that_is_being_read_is_replaced() {
        use std::os::windows::fs::OpenOptionsExt;
        let home = std::env::temp_dir().join(format!("daepilot-read-{}", std::process::id()));
        let path = app_token(&home, "a");
        write_token(&path, "one").unwrap();
        // for others to read, not to replace
        let mut open = std::fs::OpenOptions::new();
        let held = open.read(true).share_mode(1).open(&path).unwrap();
        assert!(std::fs::rename(&path, home.join("x")).is_err());
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                drop(held);
            });
            write_token(&path, "two").unwrap();
        });
        assert_eq!(read_token(&path).as_deref(), Some("two"));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_token_is_kept_and_replaced() {
        let home = std::env::temp_dir().join(format!("daepilot-token-{}", std::process::id()));
        let path = app_token(&home, "a.b");
        assert_eq!(read_token(&path), None);
        write_token(&path, "one").unwrap();
        write_token(&path, "two").unwrap();
        assert_eq!(read_token(&path).as_deref(), Some("two"));
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::remove_dir_all(home).unwrap();
    }
}
