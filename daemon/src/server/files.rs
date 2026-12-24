//! The daemon's own files in its home, and the lock that keeps it alone there.

use crate::safe;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

const LOG_MAX: u64 = 1024 * 1024;

/// `daemon.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Info {
    pub pid: u32,
    pub port: u16,
    pub version: String,
    pub protocol: u32,
    pub started_at: u64,
}

pub fn info_file(home: &Path) -> PathBuf {
    home.join("daemon.json")
}

pub fn token_file(home: &Path) -> PathBuf {
    home.join("daemon.token")
}

pub fn log_file(home: &Path) -> PathBuf {
    home.join("daemon.log")
}

/// There while no daemon runs because the user stopped it. The daemon tells who is connected; who isn't, reads it here.
pub fn stopped_file(home: &Path) -> PathBuf {
    home.join("daemon.stopped")
}

pub fn read_info(home: &Path) -> Option<Info> {
    serde_json::from_slice(&std::fs::read(info_file(home)).ok()?).ok()
}

pub fn read_token(home: &Path) -> Option<String> {
    let t = std::fs::read_to_string(token_file(home)).ok()?;
    Some(t.trim().to_string()).filter(|t| !t.is_empty())
}

/// One line in `daemon.log`. What comes from apps can't start a line of its own.
pub fn log(home: &Path, line: &str) {
    static ONE: Mutex<()> = Mutex::new(());
    let _g = super::lock(&ONE);
    let line = safe::visible(line);
    append(&log_file(home), &format!("{} {line}\n", safe::now_ms()));
}

/// Adds to a log. Once it's too long it goes on in a new one, and only the one `before` that is kept.
pub fn append(file: &Path, text: &str) {
    if std::fs::metadata(file).is_ok_and(|m| m.len() > LOG_MAX) {
        let _ = std::fs::rename(file, before(file));
    }
    // for this user only, when it's the first line
    let _ = safe::create(file);
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(file) {
        let _ = f.write_all(text.as_bytes());
    }
}

/// `daemon.log.1` of `daemon.log`.
pub fn before(log: &Path) -> PathBuf {
    let mut name = log.as_os_str().to_owned();
    name.push(".1");
    name.into()
}

pub fn lock_file(home: &Path) -> PathBuf {
    home.join("daemon.lock")
}

fn open_lock(home: &Path) -> std::io::Result<File> {
    let file = lock_file(home);
    match safe::create(&file) {
        Err(e) if !file.exists() => Err(e),
        _ => OpenOptions::new().write(true).open(file),
    }
}

/// `daemon.lock`, held while the daemon serves; the OS lets go when the process ends. Tried for a moment: a client
/// looking (`lock_held`) holds it for an instant, and a daemon that is stopping is about to let go. None: another
/// daemon has it.
pub fn take_lock(home: &Path) -> std::io::Result<Option<File>> {
    let f = open_lock(home)?;
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        match f.try_lock() {
            Ok(()) => return Ok(Some(f)),
            Err(TryLockError::Error(e)) => return Err(e),
            Err(TryLockError::WouldBlock) if Instant::now() > until => return Ok(None),
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

pub fn lock_held(home: &Path) -> bool {
    if !lock_file(home).exists() {
        return false;
    }
    open_lock(home).is_ok_and(|f| matches!(f.try_lock(), Err(TryLockError::WouldBlock)))
}
