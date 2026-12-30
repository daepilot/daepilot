//! What the programs have in their environment that the daemon starts: the user's own, never that of the app that
//! happened to start the daemon first. That may hold the app's secrets, and all apps share one daemon.
//!
//! `daemon start` gives the daemon what belongs to the session (`of_session`). On Linux and macOS the rest is in files
//! only a shell reads (`.zshrc`: nvm, homebrew, the user's keys), so the daemon asks the login shell for it once.

use crate::safe;
use crate::server::files;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub type Env = Vec<(OsString, OsString)>;

/// How long somebody waits for the shell's answer. Long: at login everything starts at once.
const WAIT: Duration = Duration::from_secs(10);
/// How long the shell has: who comes later may still get it.
const MAX: Duration = Duration::from_secs(60);
/// Around the answer: what else these files print is of no interest.
const AROUND: &[u8] = b"daepilot:env:";
/// More than a system lets a program have. The answer is at the end of what the shell prints.
const LONGEST: u64 = 4 << 20;
/// Set for the shell. It's the name that people already look for before their files start tmux or another shell.
const ASKING: &str = "VSCODE_RESOLVING_ENVIRONMENT";

#[derive(Default)]
struct Asked {
    /// None: not yet. Some(None): it didn't say
    said: Mutex<Option<Option<Env>>>,
    done: Condvar,
}

/// Since when a shell is asked, if this daemon does that.
static SHELL: OnceLock<(Instant, Asked)> = OnceLock::new();

/// Asks the user's shell in the background: the daemon doesn't wait for it.
pub fn ask_ahead(home: &Path) {
    // run by hand in a terminal, it has all of it
    if cfg!(windows) || std::env::var_os("TERM").is_some() {
        return;
    }
    let (Some(shell), Ok(me)) = (std::env::var_os("SHELL"), std::env::current_exe()) else {
        return;
    };
    if SHELL.set((Instant::now(), Asked::default())).is_err() {
        return;
    }
    let home = home.to_path_buf();
    std::thread::spawn(move || {
        let said = ask(Path::new(&shell), &me, own(), &home, MAX);
        if said.is_none() {
            let why = format!("{} didn't tell its environment", shell.to_string_lossy());
            files::log(&home, &why);
        }
        if let Some((_, asked)) = SHELL.get() {
            *asked.said.lock().unwrap() = Some(said);
            asked.done.notify_all();
        }
    });
}

/// What a program has that the daemon starts. Waits for the shell's answer if that isn't there yet.
pub fn user() -> Env {
    let said = SHELL.get().and_then(|(since, asked)| {
        let left = WAIT.saturating_sub(since.elapsed());
        let said = asked.said.lock().unwrap();
        let (said, _) = asked
            .done
            .wait_timeout_while(said, left, |s| s.is_none())
            .unwrap();
        said.clone().flatten()
    });
    match said {
        Some(said) => merged(own(), said),
        None => own(),
    }
}

/// Whether nothing is to come any more: before, a program may not be found that is there.
pub fn settled() -> bool {
    let said = |(_, asked): &(Instant, Asked)| asked.said.lock().unwrap().is_some();
    SHELL.get().is_none_or(said)
}

/// One of them that isn't empty.
pub fn var(name: &str) -> Option<OsString> {
    let mut all = user().into_iter();
    all.find(|(k, _)| same(k, name))
        .map(|(_, v)| v)
        .filter(|v| !v.is_empty())
}

/// The PATH to look for programs in.
pub fn path() -> OsString {
    var("PATH").unwrap_or_default()
}

/// Windows compares names without case.
fn same(a: &OsStr, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// The daemon's own. (Windows keeps each drive's folder in hidden variables called `=C:`.)
fn own() -> Env {
    std::env::vars_os()
        .filter(|(k, _)| !k.to_string_lossy().starts_with('='))
        .collect()
}

fn is_ours(name: &OsStr) -> bool {
    name.to_string_lossy()
        .to_ascii_uppercase()
        .starts_with("DAEPILOT_")
}

/// What the shell said, which had the daemon's own to begin with: what isn't there any more the user took out. The
/// daemon's PATH follows the shell's, and its home stays the one it has.
fn merged(own: Env, said: Env) -> Env {
    const OF_THE_SHELL: [&str; 5] = ["_", "SHLVL", "PWD", "OLDPWD", ASKING];
    let mut all = said;
    all.retain(|(k, _)| !is_ours(k) && !OF_THE_SHELL.iter().any(|n| k == n));
    for (k, v) in own {
        if is_ours(&k) {
            all.push((k, v));
        } else if k == "PATH" {
            match all.iter_mut().find(|(k, _)| k == "PATH") {
                Some((_, first)) => {
                    if let Ok(path) = std::env::join_paths(both(first, &v)) {
                        *first = path;
                    }
                }
                None => all.push((k, v)),
            }
        }
    }
    all
}

fn both(first: &OsStr, then: &OsStr) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = vec![];
    for dir in std::env::split_paths(first).chain(std::env::split_paths(then)) {
        if dir.is_absolute() && !all.contains(&dir) {
            all.push(dir);
        }
    }
    all
}

/// What `daemon start` gives the daemon of its own environment, which is that of an app: what is the same for all
/// programs of the session. PATH is an app's too, but there may be no other: what the shell says comes before it.
#[cfg(unix)]
pub fn of_session() -> Env {
    own().into_iter().filter(|(k, _)| is_session(k)).collect()
}

#[cfg(unix)]
fn is_session(name: &OsStr) -> bool {
    const NAMES: &str = "HOME USER LOGNAME SHELL PATH LANG LANGUAGE TZ TMPDIR DISPLAY WAYLAND_DISPLAY XAUTHORITY \
        ICEAUTHORITY DBUS_SESSION_BUS_ADDRESS SSH_AUTH_SOCK SSH_AGENT_PID DESKTOP_SESSION KDE_FULL_SESSION \
        KDE_SESSION_VERSION GTK_IM_MODULE QT_IM_MODULE QT_IM_MODULES XMODIFIERS HTTP_PROXY HTTPS_PROXY FTP_PROXY \
        ALL_PROXY NO_PROXY http_proxy https_proxy ftp_proxy all_proxy no_proxy WSL_DISTRO_NAME WSL_INTEROP WSLENV \
        __CF_USER_TEXT_ENCODING";
    // an extension's own, and that of one start of an app
    const NOT: [&str; 6] = [
        "DAEPILOT_TREE",
        "DAEPILOT_TOKEN",
        "DAEPILOT_URL",
        "DAEPILOT_EXTENSION",
        "DAEPILOT_DATA",
        "XDG_ACTIVATION_TOKEN",
    ];
    let Some(name) = name.to_str() else {
        return false;
    };
    let starts = ["LC_", "XDG_", "DAEPILOT_"];
    !NOT.contains(&name)
        && (NAMES.split_whitespace().any(|n| n == name)
            || starts.iter().any(|s| name.starts_with(s)))
}

/// The same on Windows, where the system knows the user's: what the registry has, as a program started from the
/// desktop gets it.
#[cfg(windows)]
pub fn of_session() -> std::io::Result<Env> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Security::{TOKEN_DUPLICATE, TOKEN_QUERY};
    use windows_sys::Win32::System::Environment::{
        CreateEnvironmentBlock, DestroyEnvironmentBlock,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let failed = std::io::Error::last_os_error;
    let mut all = vec![];
    // SAFETY: the token is ours and closed once; the block is `name=value` texts, each with a 0 at its end, and one
    // more 0 after the last. It's read up to there and given back
    unsafe {
        let mut token = std::ptr::null_mut();
        let rights = TOKEN_QUERY | TOKEN_DUPLICATE;
        if OpenProcessToken(GetCurrentProcess(), rights, &mut token) == 0 {
            return Err(failed());
        }
        let token = OwnedHandle::from_raw_handle(token);
        let mut block = std::ptr::null_mut();
        if CreateEnvironmentBlock(&mut block, token.as_raw_handle(), 0) == 0 {
            return Err(failed());
        }
        let mut at = block.cast::<u16>().cast_const();
        while *at != 0 {
            let len = (0..).take_while(|i| *at.add(*i) != 0).count();
            let line = std::slice::from_raw_parts(at, len);
            // (one that begins with `=` is a drive's)
            if let Some(eq) = line.iter().skip(1).position(|c| *c == b'=' as u16) {
                let text = |t: &[u16]| OsString::from_wide(t);
                all.push((text(&line[..eq + 1]), text(&line[eq + 2..])));
            }
            at = at.add(len + 1);
        }
        DestroyEnvironmentBlock(block);
    }
    let of_one = [
        "DAEPILOT_TOKEN",
        "DAEPILOT_URL",
        "DAEPILOT_EXTENSION",
        "DAEPILOT_DATA",
    ];
    all.retain(|(k, _)| !is_ours(k));
    all.extend(
        own()
            .into_iter()
            .filter(|(k, _)| is_ours(k) && !of_one.iter().any(|n| same(k, n))),
    );
    Ok(all)
}

/// `daepilot daemon env`, which the shell runs: its environment, so that it doesn't matter how that shell would say it.
pub fn say() -> std::io::Result<()> {
    use std::io::Write;
    let mut text = AROUND.to_vec();
    text.push(b'<');
    for (k, v) in std::env::vars_os() {
        for part in [k.as_encoded_bytes(), b"=", v.as_encoded_bytes(), b"\0"] {
            text.extend_from_slice(part);
        }
    }
    text.push(b'>');
    text.extend_from_slice(AROUND);
    std::io::stdout().write_all(&text)
}

/// The environment a new terminal of the user has, `me` being this program and `own` what it's based on. None: the
/// shell didn't say within `max`.
pub fn ask(shell: &Path, me: &Path, own: Env, home: &Path, max: Duration) -> Option<Env> {
    // a file and not a pipe: what the shell leaves in the background would hold that open. Without a name at once: there
    // may be secrets in it
    let name = home.join(format!("daemon.probe-{}", safe::id()));
    drop(safe::create(&name).ok()?);
    let said = File::options().read(true).write(true).open(&name);
    let _ = std::fs::remove_file(&name);
    let mut said = said.ok()?;
    let until = Instant::now() + max;
    let mut child = started(shell, me, own, said.try_clone().ok()?).ok()?;
    while child.try_wait().ok()?.is_none() {
        if Instant::now() > until {
            end(&mut child);
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut text = vec![];
    let len = said.metadata().ok()?.len();
    said.seek(SeekFrom::Start(len.saturating_sub(LONGEST)))
        .ok()?;
    said.take(LONGEST).read_to_end(&mut text).ok()?;
    read(&text)
}

fn started(shell: &Path, me: &Path, own: Env, out: File) -> std::io::Result<Child> {
    // the folders of an app must not come before the user's
    const PLAIN: &str = "/usr/local/bin:/usr/bin:/bin:/usr/local/sbin:/usr/sbin:/sbin";
    // csh takes `-l` only alone
    let csh = shell.to_string_lossy().ends_with("csh");
    let how: &[&str] = if csh {
        &["-i", "-c"]
    } else {
        &["-i", "-l", "-c"]
    };
    let me = me.to_string_lossy().replace('\'', r"'\''");
    let mut c = Command::new(shell);
    c.args(how)
        .arg(format!("'{me}' daemon env"))
        .env_clear()
        .envs(own)
        .env("PATH", PLAIN)
        .env(ASKING, "1")
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(Stdio::null());
    // a session of its own, with no terminal: in the background of one an interactive shell is stopped
    #[cfg(unix)]
    // SAFETY: may be called between fork and exec
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut c, || {
            libc::setsid();
            Ok(())
        });
    }
    c.spawn()
}

fn read(text: &[u8]) -> Option<Env> {
    let find = |all: &[u8], what: &[u8]| all.windows(what.len()).rposition(|w| w == what);
    let to = find(text, &[b">", AROUND].concat())?;
    let from = find(&text[..to], &[AROUND, b"<"].concat())? + AROUND.len() + 1;
    let line = |l: &[u8]| {
        let eq = l.iter().position(|c| *c == b'=')?;
        Some((text_of(&l[..eq]), text_of(&l[eq + 1..])))
    };
    Some(text[from..to].split(|c| *c == 0).filter_map(line).collect())
}

fn text_of(bytes: &[u8]) -> OsString {
    #[cfg(unix)]
    return <OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(bytes).to_os_string();
    #[cfg(windows)]
    String::from_utf8_lossy(bytes).into_owned().into()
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

    fn env(all: &[(&str, &str)]) -> Env {
        all.iter().map(|(k, v)| (k.into(), v.into())).collect()
    }

    #[test]
    fn the_shells_folders_come_first_and_once() {
        let at = |names: &[&str]| -> Vec<PathBuf> {
            let root = if cfg!(windows) { "C:\\" } else { "/" };
            names.iter().map(|n| Path::new(root).join(n)).collect()
        };
        let join = |v: Vec<PathBuf>| std::env::join_paths(v).unwrap();
        let mut then = at(&["bin", "app"]);
        then.push("not-absolute".into());
        let first = join(at(&["nvm", "bin"]));
        assert_eq!(both(&first, &join(then)), at(&["nvm", "bin", "app"]));
    }

    #[test]
    fn what_the_shell_says_is_the_users() {
        let own = env(&[
            ("LANG", "C"),
            ("TAKEN_OUT", "x"),
            ("DAEPILOT_HOME", "/this"),
            ("DAEPILOT_CONSENT", "/file"),
        ]);
        let said = env(&[
            ("LANG", "ko_KR.UTF-8"),
            ("ANTHROPIC_API_KEY", "mine"),
            ("DAEPILOT_HOME", "/another"),
            ("SHLVL", "1"),
            ("PWD", "/"),
            ("_", "/bin/x"),
            (ASKING, "1"),
        ]);
        let all = env(&[
            ("LANG", "ko_KR.UTF-8"),
            ("ANTHROPIC_API_KEY", "mine"),
            ("DAEPILOT_HOME", "/this"),
            ("DAEPILOT_CONSENT", "/file"),
        ]);
        assert_eq!(merged(own, said), all);
    }

    #[test]
    fn the_answer_is_found_in_what_a_shell_prints() {
        let text = b"hello\ndaepilot:env:<A=1\0B=two\nlines=2\0C=\0>daepilot:env:bye";
        let all = env(&[("A", "1"), ("B", "two\nlines=2"), ("C", "")]);
        assert_eq!(read(text), Some(all));
        for no in ["", "hello", "daepilot:env:<A=1", ">daepilot:env:<"] {
            assert_eq!(read(no.as_bytes()), None, "{no}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn what_is_an_apps_stays_with_it() {
        for yes in [
            "HOME",
            "LC_ALL",
            "XDG_RUNTIME_DIR",
            "https_proxy",
            "DAEPILOT_HOME",
        ] {
            assert!(is_session(yes.as_ref()), "{yes}");
        }
        for no in [
            "ANTHROPIC_API_KEY",
            "NODE_OPTIONS",
            "TERM",
            "LD_LIBRARY_PATH",
            "DAEPILOT_TOKEN",
            "HOMEBREW",
            "",
        ] {
            assert!(!is_session(no.as_ref()), "{no}");
        }
    }

    /// What this test has and the system doesn't know isn't there; what the daemon needs is.
    #[cfg(windows)]
    #[test]
    fn windows_knows_the_users() {
        let all = of_session().unwrap();
        let has = |n: &str| all.iter().any(|(k, v)| same(k, n) && !v.is_empty());
        for name in [
            "PATH",
            "USERPROFILE",
            "APPDATA",
            "SystemRoot",
            "ComSpec",
            "TEMP",
        ] {
            assert!(has(name), "{name}");
        }
        // cargo set this one for the test
        assert!(std::env::var_os("CARGO_PKG_NAME").is_some() && !has("CARGO_PKG_NAME"));
    }
}
