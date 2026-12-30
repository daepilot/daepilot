//! What a test starts has nothing of the user's: no variable that may be a key or lead to their things, no program of
//! theirs in `PATH`, and an empty folder as its home.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub type Env = Vec<(OsString, OsString)>;

/// What a program can't do without.
const KEPT: [&str; 14] = [
    "SystemRoot",
    "SystemDrive",
    "windir",
    "ComSpec",
    "PATHEXT",
    "OS",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "TEMP",
    "TMP",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "TZ",
];

/// What takes the place of the user's home.
pub fn user(home: &Path) -> PathBuf {
    let user = home.join("test-user");
    std::fs::create_dir_all(&user).unwrap();
    user
}

/// The environment for what runs in the daemon's `home`.
pub fn environment(home: &Path) -> Env {
    let user = user(home);
    let mut env: Env = std::env::vars_os()
        .filter(|(k, _)| KEPT.iter().any(|kept| k.eq_ignore_ascii_case(kept)))
        .collect();
    let system: Vec<PathBuf> = if cfg!(windows) {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let root = PathBuf::from(root);
        vec![root.join("System32"), root]
    } else {
        let dirs = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"];
        dirs.map(PathBuf::from).into()
    };
    env.push(("PATH".into(), std::env::join_paths(system).unwrap()));
    for name in ["HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA"] {
        env.push((name.into(), user.clone().into()));
    }
    env
}

/// Where `path` has the program `name`. One that is found by the system could be the user's: Windows looks in the `PATH`
/// of this process too.
pub fn find(name: &str, path: &str) -> Option<PathBuf> {
    if Path::new(name).components().count() > 1 {
        return Some(name.into());
    }
    let ends: &[&str] = if cfg!(windows) {
        &["", ".com", ".exe", ".bat", ".cmd"]
    } else {
        &[""]
    };
    std::env::split_paths(path)
        .flat_map(|dir| ends.iter().map(move |end| dir.join(format!("{name}{end}"))))
        .find(|p| p.is_file())
}
