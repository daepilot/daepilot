//! The daemon's files, and starting it.

use crate::Error;
use serde::Deserialize;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long `daepilot daemon start` may take.
const START_MAX: Duration = Duration::from_secs(20);

/// `daemon.json`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonInfo {
    pub pid: u32,
    pub port: u16,
    pub version: String,
    pub protocol: u32,
    pub started_at: u64,
}

/// `DAEPILOT_HOME`, or `~/.daepilot`.
pub fn default_home() -> PathBuf {
    match std::env::var_os("DAEPILOT_HOME").filter(|h| !h.is_empty()) {
        Some(h) => h.into(),
        None => std::env::home_dir().unwrap_or_default().join(".daepilot"),
    }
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

pub fn info(home: &Path) -> Option<DaemonInfo> {
    serde_json::from_str(&std::fs::read_to_string(home.join("daemon.json")).ok()?).ok()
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
        .and_then(|()| std::fs::rename(&tmp, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

/// Runs `daepilot daemon start`, which returns once a daemon answers.
pub fn start(home: &Path) -> Result<(), Error> {
    let bin = binary(home).ok_or_else(|| Error::NoDaemon("daepilot isn't installed".into()))?;
    let failed =
        |e: &dyn std::fmt::Display| Error::NoDaemon(format!("{} daemon start: {e}", bin.display()));
    let mut cmd = Command::new(&bin);
    // no pipes: the daemon would hold them open
    cmd.args(["daemon", "start"])
        .env("DAEPILOT_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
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
            Some(status) if status.success() => return Ok(()),
            Some(status) => return Err(failed(&status)),
            None if began.elapsed() > START_MAX => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(failed(&"no answer"));
            }
            None => std::thread::sleep(Duration::from_millis(30)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
