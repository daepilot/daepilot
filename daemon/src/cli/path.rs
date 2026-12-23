//! The PATH of a daemon that no terminal started. At login, and in an app opened from the desktop, it's a short one: it
//! lacks what `.zshrc` and the like add (nvm, homebrew, npm's own folder), and with that the agents and their `node`.
//!
//! Linux and macOS only. What Windows starts at login has the PATH from the registry.

use crate::safe;
use std::fs::File;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Who starts the daemon waits meanwhile.
const MAX: Duration = Duration::from_secs(5);
/// Around the answer: what else these files print is of no interest.
const AROUND: &str = "daepilot:path:";

/// Puts what the user's shell has first. Called before the daemon has a second thread.
pub fn complete(home: &Path) {
    // in a terminal it's complete
    if !cfg!(unix) || std::env::var_os("TERM").is_some() {
        return;
    }
    let Some(shell) = std::env::var_os("SHELL").map(PathBuf::from) else {
        return;
    };
    let has = std::env::var_os("PATH").unwrap_or_default();
    if let Some(more) = asked(&shell, home, MAX)
        && let Ok(all) = std::env::join_paths(both(&more, &has))
    {
        // SAFETY: there is no other thread
        unsafe { std::env::set_var("PATH", all) };
    }
}

fn both(first: &str, then: &std::ffi::OsStr) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = vec![];
    for dir in std::env::split_paths(first).chain(std::env::split_paths(then)) {
        if dir.is_absolute() && !all.contains(&dir) {
            all.push(dir);
        }
    }
    all
}

/// The PATH a new terminal has. None: the shell didn't say within `max`.
fn asked(shell: &Path, home: &Path, max: Duration) -> Option<String> {
    // a file and not a pipe: what the shell leaves in the background would hold that open
    let name = home.join(format!("daemon.probe-{}", safe::id()));
    drop(safe::create(&name).ok()?);
    let said = File::options().read(true).write(true).open(&name).ok()?;
    let answer = wait(shell, &said, max).then(|| read(said)).flatten();
    let _ = std::fs::remove_file(&name);
    answer
}

fn read(mut said: File) -> Option<String> {
    let mut text = vec![];
    said.rewind().ok()?;
    said.take(1024 * 1024).read_to_end(&mut text).ok()?;
    let text = String::from_utf8(text).ok()?;
    let (_, rest) = text.rsplit_once(&format!("{AROUND}<"))?;
    let (path, _) = rest.split_once(&format!(">{AROUND}"))?;
    Some(path.into())
}

fn wait(shell: &Path, to: &File, max: Duration) -> bool {
    let Ok(out) = to.try_clone() else {
        return false;
    };
    let mut c = Command::new(shell);
    c.args(["-i", "-l", "-c"])
        .arg(format!("printf '{AROUND}<%s>{AROUND}' \"$PATH\""))
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut c, 0);
    let Ok(mut child) = c.spawn() else {
        return false;
    };
    let until = Instant::now() + max;
    while Instant::now() < until {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break,
        }
    }
    end(&mut child);
    false
}

fn end(child: &mut Child) {
    #[cfg(unix)]
    crate::unix::Tree::of(child.id()).kill();
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::server::tests::Home;

    #[test]
    fn the_shells_folders_come_first_and_once() {
        let at = |names: &[&str]| -> Vec<PathBuf> {
            let root = if cfg!(windows) { "C:\\" } else { "/" };
            names.iter().map(|n| Path::new(root).join(n)).collect()
        };
        let join = |v: Vec<PathBuf>| std::env::join_paths(v).unwrap();
        let first = join(at(&["nvm", "bin"])).into_string().unwrap();
        let mut then = at(&["bin", "app"]);
        then.push("not-absolute".into());
        assert_eq!(both(&first, &join(then)), at(&["nvm", "bin", "app"]));
    }

    /// What it prints on the way is passed over, and what it leaves in the background holds nobody up.
    #[cfg(unix)]
    #[test]
    fn what_a_shell_says_is_read() {
        let home = Home::new();
        let sh = |name: &str, text: &str| {
            let path = home.0.join(name);
            // by another process: what a test beside this one starts right now would hold a file of ours open
            let write = r#"printf '%s' "$1" > "$2" && chmod +x "$2""#;
            let mut c = Command::new("/bin/sh");
            c.args(["-c", write, "sh", text]).arg(&path);
            assert!(c.status().unwrap().success());
            path
        };
        let good = "#!/bin/sh\necho hello\nsleep 30 &\nPATH=/nvm/bin:/bin\neval \"$4\"\n";
        let good = sh("good", good);
        let long = Duration::from_secs(20);
        let began = Instant::now();
        assert_eq!(asked(&good, &home.0, long).unwrap(), "/nvm/bin:/bin");
        assert!(began.elapsed() < long);
        let deaf = sh("deaf", "#!/bin/sh\nsleep 30\n");
        assert_eq!(asked(&deaf, &home.0, Duration::from_millis(200)), None);
        assert_eq!(asked(&home.0.join("none"), &home.0, long), None);
        // nothing of it stays
        assert_eq!(std::fs::read_dir(&home.0).unwrap().count(), 2);
    }
}
