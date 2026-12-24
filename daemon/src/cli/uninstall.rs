//! Gets rid of all of it: the start at login, the daemon and its folder.

use super::install;
use crate::autostart;
use crate::server::files;
use std::io::{ErrorKind, IsTerminal, Result, Write};
use std::path::Path;
use std::time::Duration;

/// What daepilot has in its folder (docs/protocol.md, "Files"), without `bin` and the lock. The folder may have been
/// there before and have something else in it.
const FILES: [&str; 13] = [
    "daemon.json",
    "daemon.token",
    "daemon.log",
    "daemon.log.1",
    "daemon.stopped",
    "install.lock",
    "apps.json",
    "apps.json.bad",
    "autostart.json",
    "devices.json",
    "remote.key",
    // of an automated run
    "asked",
    "browsed",
];
const FOLDERS: [&str; 3] = ["clients", "tasks", "extensions"];

pub fn uninstall(home: &Path, yes: bool) -> std::result::Result<String, String> {
    let there = ["daemon.token", "daemon.log", "install.lock"];
    if !there.iter().any(|f| home.join(f).is_file()) {
        return Ok(format!("there is no daepilot in {}", home.display()));
    }
    if !yes && !agreed(home)? {
        return Err("nothing is removed".into());
    }
    let nothing = |e: String| format!("nothing is removed: {e}");
    // the entries are the user's, not a test's
    if super::answers_from().is_none() {
        autostart::serves(home);
        autostart::set(false)
            .map_err(|e| nothing(format!("it still starts when you log in: {e}")))?;
    }
    let lock = super::alone(home).map_err(nothing)?;
    let mut left = vec![];
    let mut note = |name: &str, done: Result<()>| match done {
        Err(e) if e.kind() != ErrorKind::NotFound => left.push(format!("{name}: {e}")),
        _ => {}
    };
    for name in FOLDERS {
        note(name, again(|| std::fs::remove_dir_all(home.join(name))));
    }
    for e in std::fs::read_dir(home).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        // drafts: those of a write are `<name>.<id>.tmp`
        let draft = name.starts_with("daemon.probe-")
            || name.ends_with(".tmp") && FILES.iter().any(|f| name.starts_with(stem(f)));
        if draft || FILES.contains(&name.as_str()) {
            note(&name, again(|| std::fs::remove_file(e.path())));
        }
    }
    let bin = home.join("bin");
    for e in std::fs::read_dir(&bin).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with("daepilot") {
            note(&name, again(|| remove_program(&e.path())));
        }
    }
    let _ = remove_emptied(&bin, |name| name.starts_with("daepilot"));
    drop(lock);
    note(
        "daemon.lock",
        again(|| std::fs::remove_file(files::lock_file(home))),
    );
    if !left.is_empty() {
        return Err(format!(
            "not all of it could be removed:\n{}",
            left.join("\n")
        ));
    }
    let _ = remove_emptied(home, |name| {
        FILES.contains(&name) || FOLDERS.contains(&name) || ["bin", "daemon.lock"].contains(&name)
    });
    let rest = if home.exists() {
        format!(". What else is in {} stays", home.display())
    } else {
        String::new()
    };
    Ok(format!(
        "daepilot is removed{rest}. An app that uses it installs it again when it's opened"
    ))
}

fn stem(file: &str) -> &str {
    file.split('.').next().unwrap_or(file)
}

fn agreed(home: &Path) -> std::result::Result<bool, String> {
    if !std::io::stdin().is_terminal() {
        return Err("nothing is removed: say --yes".into());
    }
    print!(
        "This ends all that runs in daepilot, and deletes {}: the apps you allowed, their tasks and answers, extensions and paired devices. Your agents stay as they are.\nRemove it? [y/N] ",
        home.display()
    );
    let _ = std::io::stdout().flush();
    let mut said = String::new();
    std::io::stdin()
        .read_line(&mut said)
        .map_err(|e| e.to_string())?;
    Ok(["y", "yes"].contains(&said.trim().to_lowercase().as_str()))
}

/// Windows doesn't delete a program that runs, as this one may, but lets it be moved.
fn remove_program(file: &Path) -> Result<()> {
    match std::fs::remove_file(file) {
        Err(e) if cfg!(windows) && e.kind() == ErrorKind::PermissionDenied => {
            let aside = format!("{}.{}.old", install::NAME, crate::safe::id());
            std::fs::rename(file, std::env::temp_dir().join(aside)).map_err(|_| e)
        }
        r => r,
    }
}

/// Removes a folder unless something is in it that isn't `ours`. What was just deleted may be listed until the last
/// who has it open lets go.
fn remove_emptied(dir: &Path, ours: impl Fn(&str) -> bool) -> Result<()> {
    again(|| {
        let done = std::fs::remove_dir(dir);
        let mut in_it = std::fs::read_dir(dir).into_iter().flatten().flatten();
        if done.is_err() && in_it.any(|e| !ours(&e.file_name().to_string_lossy())) {
            return Ok(());
        }
        done
    })
}

/// What just ended, or a virus scanner, may have a file open for a moment.
fn again(f: impl Fn() -> Result<()>) -> Result<()> {
    for _ in 0..50 {
        match f() {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                std::thread::sleep(Duration::from_millis(40));
            }
            r => return r,
        }
    }
    f()
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_folder_somebody_still_looks_at_goes_a_moment_later() {
        use std::os::windows::fs::OpenOptionsExt;
        let home = std::env::temp_dir().join(format!("daepilot-t{}", crate::safe::id()));
        let bin = home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // as a virus scanner has it open: all shared but deleting
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let open = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&bin)
            .unwrap();
        let looks = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(open);
        });
        remove_emptied(&bin, |_| false).unwrap();
        remove_emptied(&home, |name| name == "bin").unwrap();
        looks.join().unwrap();
        assert!(!home.exists());

        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join("mine.txt"), "").unwrap();
        remove_emptied(&home, |name| name == "bin").unwrap();
        assert!(home.join("mine.txt").exists());
        std::fs::remove_dir_all(&home).unwrap();
    }
}
