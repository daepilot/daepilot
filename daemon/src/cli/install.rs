//! `daepilot install`: puts this program where every app finds it, and has it take the place of an older daemon.

use super::link::Link;
use super::start;
use crate::safe;
use crate::server::files::{self, Info};
use semver::Version;
use serde_json::json;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Error, ErrorKind, Read, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub const NAME: &str = if cfg!(windows) {
    "daepilot.exe"
} else {
    "daepilot"
};
/// How long another install may take.
const TURN: Duration = Duration::from_secs(30);
/// How long a daemon with nothing to do may take to make room.
const HAND_OVER: Duration = Duration::from_secs(20);

/// Where the program is installed.
pub fn place(home: &Path) -> PathBuf {
    home.join("bin").join(NAME)
}

/// Whether `exe` is the installed program.
pub fn is_place(home: &Path, exe: &Path) -> bool {
    let real = |p: &Path| std::fs::canonicalize(p).ok();
    real(exe).is_some_and(|exe| real(&place(home)) == Some(exe))
}

/// For the installed program, which found this daemon at work. An older one that was just starting when this was
/// installed hasn't heard of it. Returns the daemon that is there then.
pub fn renew(home: &Path, found: Info) -> Info {
    if parse(&found.version) >= mine() || hand_over(home, &place(home), &mine()).is_err() {
        return found;
    }
    start::running(home).map_or(found, |(now, _)| now)
}

/// The command: installs, then sees to the daemon. Returns the path.
pub fn install(home: &Path) -> std::result::Result<String, String> {
    let (to, version) =
        put(home).map_err(|e| format!("can't install in {}: {e}", home.display()))?;
    // the program is there: whoever starts the daemon next gets it
    if let Err(e) = hand_over(home, &to, &version) {
        eprintln!("the daemon that runs stays for now: {e}");
    }
    Ok(to.display().to_string())
}

/// Copies this program there, unless that version or a newer one is there. Whole or not at all. Returns what is there.
pub fn put(home: &Path) -> Result<(PathBuf, Version)> {
    let to = place(home);
    let bin = home.join("bin");
    safe::create_dir(home)?;
    safe::create_dir(&bin)?;
    let kind = |p: &Path| std::fs::symlink_metadata(p).map(|m| m.file_type());
    if !kind(&bin)?.is_dir() {
        return Err(Error::other("bin is a link, not a folder"));
    }
    let _turn = turn(home)?;
    clean(&bin);
    match kind(&to) {
        Ok(k) if k.is_dir() => return Err(Error::other(format!("{NAME} is a folder"))),
        Ok(k) if k.is_file() => {
            if let Some(there) = version(&to)?.filter(|v| *v >= mine()) {
                return Ok((to, there));
            }
        }
        // a link isn't followed, it's replaced
        _ => {}
    }
    let draft = bin.join(format!("{NAME}.{}.new", safe::id()));
    let done = copy(&draft).and_then(|()| swap(&draft, &to));
    if done.is_err() {
        let _ = std::fs::remove_file(&draft);
    }
    done.map(|()| (to, mine()))
}

/// Removes what earlier installs left behind, unless one is at work.
pub fn tidy(home: &Path) {
    let bin = home.join("bin");
    if bin.is_dir()
        && let Ok(lock) = open_lock(home)
        && lock.try_lock().is_ok()
    {
        clean(&bin);
    }
}

/// Drafts of installs that were cut off, and replaced programs. One that still runs can't be removed: next time.
fn clean(bin: &Path) {
    for e in std::fs::read_dir(bin).into_iter().flatten().flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(NAME) && (name.ends_with(".new") || name.ends_with(".old")) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn open_lock(home: &Path) -> Result<File> {
    let file = home.join("install.lock");
    let _ = safe::create(&file);
    OpenOptions::new().write(true).open(file)
}

/// One install at a time; the OS lets go when the process ends.
fn turn(home: &Path) -> Result<File> {
    let lock = open_lock(home)?;
    let until = Instant::now() + TURN;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(TryLockError::Error(e)) => return Err(e),
            Err(TryLockError::WouldBlock) if Instant::now() > until => {
                return Err(Error::new(
                    ErrorKind::TimedOut,
                    "another install is at work",
                ));
            }
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

fn copy(draft: &Path) -> Result<()> {
    let mut from = File::open(std::env::current_exe()?)?;
    let mut to = safe::create(draft)?;
    std::io::copy(&mut from, &mut to)?;
    #[cfg(unix)]
    to.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    to.sync_all()
}

fn swap(draft: &Path, to: &Path) -> Result<()> {
    let done = std::fs::rename(draft, to);
    if cfg!(unix) || done.is_ok() || std::fs::symlink_metadata(to).is_err() {
        return done;
    }
    // Windows doesn't replace a program that runs, but lets it be renamed
    let aside = to.with_file_name(format!("{NAME}.{}.old", safe::id()));
    rename(to, &aside)?;
    rename(draft, to).inspect_err(|_| drop(std::fs::rename(&aside, to)))
}

/// Windows refuses while a virus scanner looks at the file.
fn rename(from: &Path, to: &Path) -> Result<()> {
    let mut tries = 0;
    loop {
        match std::fs::rename(from, to) {
            Err(e) if e.kind() == ErrorKind::PermissionDenied && tries < 50 => tries += 1,
            r => return r,
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn mine() -> Version {
    parse(crate::server::VERSION)
}

/// One that can't be read is older than any.
fn parse(v: &str) -> Version {
    Version::parse(v.trim()).unwrap_or(Version::new(0, 0, 0))
}

/// What a daepilot program says it is. None: it isn't one that runs. An error: can't tell, it takes too long.
fn version(program: &Path) -> Result<Option<Version>> {
    let mut c = Command::new(program);
    c.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(
        &mut c,
        windows_sys::Win32::System::Threading::CREATE_NO_WINDOW,
    );
    let Ok(mut child) = c.spawn() else {
        return Ok(None);
    };
    // long: a virus scanner may look at it first
    let until = Instant::now() + Duration::from_secs(20);
    while child.try_wait()?.is_none() {
        if Instant::now() > until {
            let _ = child.kill();
            let _ = child.wait();
            let why = format!("{} doesn't answer", program.display());
            return Err(Error::new(ErrorKind::TimedOut, why));
        }
        thread::sleep(Duration::from_millis(5));
    }
    let mut said = String::new();
    if let Some(out) = child.stdout.take() {
        let _ = out.take(200).read_to_string(&mut said);
    }
    Ok(said.trim().strip_prefix("daepilot ").map(parse))
}

/// Tells an older daemon to make room once nothing runs. Waits for that only when nothing does: another app's work
/// may take hours.
fn hand_over(home: &Path, program: &Path, version: &Version) -> std::result::Result<(), String> {
    let Some(old) = files::read_info(home).filter(|_| files::lock_held(home)) else {
        return Ok(());
    };
    if parse(&old.version) >= *version {
        return Ok(());
    }
    // `whenIdle` is for a daemon that doesn't know `restart`
    let how = json!({ "whenIdle": true, "restart": true });
    Link::open(home)?.call("daemon.stop", how)?;
    let until = Instant::now() + HAND_OVER;
    while Instant::now() < until {
        if !files::lock_held(home) {
            // the user stopped it meanwhile
            if files::stopped_file(home).exists() {
                return Ok(());
            }
            // it starts the new one itself, unless it was ended before it could
            return start::start(home, program).map(drop);
        }
        match start::running(home) {
            Some((now, _)) if now.started_at != old.started_at => return Ok(()),
            Some((_, busy)) if busy > 0 => return Ok(()),
            _ => thread::sleep(Duration::from_millis(30)),
        }
    }
    Err("it doesn't stop".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::tests::Home;

    fn names(home: &Path) -> Vec<String> {
        let all = std::fs::read_dir(home.join("bin")).unwrap();
        let mut all: Vec<String> = all
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        all.sort();
        all
    }

    #[test]
    fn versions_are_compared_as_semver() {
        assert!(parse("0.10.0") > parse("0.9.1"));
        assert!(parse("1.0.0-rc.1") < parse("1.0.0"));
        assert!(parse("what") < parse("0.0.1"));
    }

    /// This test program stands in for `daepilot`: it doesn't say `daepilot x.y.z`, as a broken one.
    #[test]
    fn a_broken_one_is_replaced_and_leftovers_go() {
        let home = Home::new();
        let (to, _) = put(&home.0).unwrap();
        let whole = std::fs::metadata(std::env::current_exe().unwrap()).unwrap();
        assert_eq!(std::fs::metadata(&to).unwrap().len(), whole.len());
        std::fs::write(&to, "half").unwrap();
        let bin = home.0.join("bin");
        for left in ["1.new", "2.old"] {
            std::fs::write(bin.join(format!("{NAME}.{left}")), "x").unwrap();
        }
        std::fs::write(bin.join("something-else"), "x").unwrap();
        put(&home.0).unwrap();
        assert_eq!(std::fs::metadata(&to).unwrap().len(), whole.len());
        assert_eq!(names(&home.0), [NAME, "something-else"]);
    }

    #[test]
    fn a_folder_in_the_way_is_an_error() {
        let home = Home::new();
        std::fs::create_dir_all(place(&home.0).join("x")).unwrap();
        assert!(put(&home.0).unwrap_err().to_string().contains("folder"));
        assert_eq!(names(&home.0), [NAME]);
    }

    /// Links as an attacker, or the user, may have put them.
    #[test]
    fn links_are_not_followed() {
        let (home, other) = (Home::new(), Home::new());
        let target = other.0.join("target");
        std::fs::write(&target, "untouched").unwrap();
        #[cfg(unix)]
        let file = std::os::unix::fs::symlink::<&Path, &Path>;
        #[cfg(windows)]
        let file = std::os::windows::fs::symlink_file::<&Path, &Path>;
        std::fs::create_dir(home.0.join("bin")).unwrap();
        // Windows lets only administrators and developers make one
        if file(&target, &place(&home.0)).is_ok() {
            put(&home.0).unwrap();
            let there = std::fs::symlink_metadata(place(&home.0)).unwrap();
            assert!(there.is_file());
            assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
        }
        std::fs::remove_dir_all(home.0.join("bin")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&other.0, home.0.join("bin")).unwrap();
        // a junction needs no rights
        #[cfg(windows)]
        assert!(
            Command::new("cmd")
                .args(["/q", "/c", "mklink", "/J"])
                .args([&home.0.join("bin"), &other.0])
                .stdout(Stdio::null())
                .status()
                .unwrap()
                .success()
        );
        assert!(put(&home.0).unwrap_err().to_string().contains("link"));
        assert_eq!(std::fs::read_dir(&other.0).unwrap().count(), 1);
    }
}
