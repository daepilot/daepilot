//! Where an agent's program is and what starts it.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static ONLY: OnceLock<PathBuf> = OnceLock::new();

/// From here on agents are looked for in `dir` and nowhere else. For a test, whose agents are scripted: one of the
/// user's would work for real, and spend their plan.
pub fn only_in(dir: PathBuf) {
    let _ = ONLY.set(dir);
}

pub fn home() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

fn path_dirs() -> Vec<PathBuf> {
    std::env::split_paths(&crate::env::path())
        .filter(|d| d.is_absolute())
        .collect()
}

/// `bin` in `dirs`, in order. Windows: `.exe`, then npm's `.cmd`; the extensionless file npm puts beside it is a shell
/// script.
fn find_in(bin: &str, dirs: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    let ends: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd", ".bat"]
    } else {
        &[""]
    };
    dirs.into_iter().find_map(|d| {
        ends.iter()
            .map(|e| d.join(format!("{bin}{e}")))
            .find(|p| p.is_file() && may_run(p))
    })
}

/// A shell passes over a file that isn't a program, too.
fn may_run(_p: &Path) -> bool {
    #[cfg(unix)]
    return std::fs::metadata(_p)
        .is_ok_and(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0);
    #[cfg(windows)]
    true
}

/// A folder under `home`; one ending in `/*` is each folder in it, the newest first (an app that keeps one per build).
fn expand(home: &Path, dir: &str) -> Vec<PathBuf> {
    let Some(parent) = dir.strip_suffix("/*") else {
        return vec![home.join(dir)];
    };
    let mut subs: Vec<_> = std::fs::read_dir(home.join(parent))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| (e.metadata().and_then(|m| m.modified()).ok(), e.path()))
        .collect();
    subs.sort_by_key(|s| std::cmp::Reverse(s.0));
    subs.into_iter().map(|(_, p)| p).collect()
}

/// What starts `bin`: PATH first (what a terminal would run), then where its installers put it (`dirs`, under the
/// user's home): the daemon may have a PATH from before the install, or a desktop app's short one.
pub fn command(bin: &str, dirs: &[&str]) -> Option<Vec<String>> {
    if let Some(only) = ONLY.get() {
        return find_in(bin, [only.clone()]).map(|p| starter(&p));
    }
    let home = home().unwrap_or_default();
    let usual = [".local/bin", "AppData/Roaming/npm", ".npm-global/bin"];
    let own = dirs.iter().chain(&usual).flat_map(|d| expand(&home, d));
    let system = ["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from);
    find_in(bin, path_dirs().into_iter().chain(own).chain(system)).map(|p| starter(&p))
}

/// The argv prefix for `exe`. An npm `.cmd` only hands its arguments to a program of the package: that one is started
/// directly, so no argument passes through `cmd.exe`. Another `.cmd` is left to std, which quotes for `cmd.exe` or
/// refuses.
fn starter(exe: &Path) -> Vec<String> {
    let text = |p: &Path| p.to_string_lossy().into_owned();
    let batch = exe
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"));
    if let (true, Some(dir)) = (batch, exe.parent())
        && let Some(target) = std::fs::read_to_string(exe)
            .ok()
            .and_then(|s| shim_target(&s))
            .map(|t| dir.join(t))
        && target.is_file()
    {
        if target
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
        {
            return vec![text(&target)];
        }
        let beside = dir.join("node.exe");
        if let Some(node) = Some(beside)
            .filter(|n| n.is_file())
            .or_else(|| find_in("node", path_dirs()))
        {
            return vec![text(&node), text(&target)];
        }
    }
    vec![text(exe)]
}

/// What an npm shim runs, relative to its folder: the last `"%dp0%\…"` in it.
fn shim_target(shim: &str) -> Option<String> {
    let (_, rest) = shim.rsplit_once("%dp0%\\")?;
    let target = rest.split('"').next()?;
    let known = [".exe", ".js", ".cjs", ".mjs"]
        .iter()
        .any(|e| target.ends_with(e));
    (known && target != "node.exe").then(|| target.to_string())
}

/// Whether version `v` (`x.y.z`) came before `oldest`.
pub fn older(v: &str, oldest: &str) -> bool {
    let parts = |s: &str| -> Vec<u64> { s.split('.').map(|p| p.parse().unwrap_or(0)).collect() };
    parts(v) < parts(oldest)
}

/// The first `x.y.z` in what `--version` says.
pub fn version_in(s: &str) -> Option<String> {
    s.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .map(|t| t.split('.').take(3).collect::<Vec<_>>())
        .find(|t| t.len() == 3 && t.iter().all(|p| !p.is_empty()))
        .map(|t| t.join("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn npm_shims_name_their_program() {
        let exe = "@ECHO off\r\n:find_dp0\r\nSET dp0=%~dp0\r\n\"%dp0%\\node_modules\\@a\\b\\bin\\claude.exe\"   %*\r\n";
        assert_eq!(
            shim_target(exe).unwrap(),
            "node_modules\\@a\\b\\bin\\claude.exe"
        );
        let js = "IF EXIST \"%dp0%\\node.exe\" (\r\n) \r\n \"%_prog%\"  \"%dp0%\\node_modules\\pi\\dist\\cli.js\" %*";
        assert_eq!(shim_target(js).unwrap(), "node_modules\\pi\\dist\\cli.js");
        assert_eq!(shim_target("@echo hi"), None);
        assert_eq!(shim_target("\"%dp0%\\node.exe\" x"), None);
    }

    #[test]
    fn a_shim_is_skipped_for_its_program() {
        let dir = crate::tasks::fake::temp();
        let inner = dir.path().join("node_modules").join("x.exe");
        std::fs::create_dir_all(inner.parent().unwrap()).unwrap();
        std::fs::write(&inner, "").unwrap();
        let shim = dir.path().join("x.cmd");
        std::fs::write(&shim, "\"%dp0%\\node_modules\\x.exe\" %*").unwrap();
        if cfg!(windows) {
            assert_eq!(find_in("x", [dir.path().to_path_buf()]), Some(shim.clone()));
            assert_eq!(starter(&shim), [inner.to_string_lossy()]);
        }
        std::fs::remove_file(&inner).unwrap();
        assert_eq!(starter(&shim), [shim.to_string_lossy()]);
    }

    #[test]
    fn versions() {
        assert_eq!(version_in("2.1.327 (Claude Code)").unwrap(), "2.1.327");
        assert_eq!(
            version_in("codex-cli 0.167.0-alpha.3.2").unwrap(),
            "0.167.0"
        );
        assert_eq!(version_in("no version 1.2"), None);
        assert!(
            older("1.9.9", "1.10.0") && !older("1.10.0", "1.10.0") && !older("2.0.0", "1.10.0")
        );
    }
}
