//! What only Linux and macOS need: a process and everything it starts, ended as one, and the signals that end the
//! daemon.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

/// In the environment of what is started: names the daemon and the tree it belongs to, `<run>.<tree>`.
pub const MARK: &str = "DAEPILOT_TREE";

/// A process that leads a group of its own, and everything it starts: its group and session, the processes below it,
/// and what has its mark, which also finds a program that left all of these (a double fork, `setsid`).
///
/// What still gets away: a program with another user's rights or without its environment, where it also left the rest.
/// macOS doesn't tell the environment of its own programs (`/bin/sh`).
pub struct Tree {
    root: i32,
    /// what the variable begins with
    mark: Option<String>,
    /// the root was waited for and its group and session are empty: its number may be somebody else's by now
    let_go: AtomicBool,
}

/// This daemon, unlike the one before it and after it.
fn run() -> &'static str {
    static RUN: OnceLock<String> = OnceLock::new();
    RUN.get_or_init(crate::safe::id)
}

/// Puts a mark on what `cmd` starts.
pub fn mark(cmd: &mut Command) {
    cmd.env(MARK, format!("{}.{}", run(), crate::safe::id()));
}

/// Ends what the daemon before this one left when it crashed or was killed: nobody can reach that any more, and agents
/// would go on working and paying. Which one that was is in the lock file, so this is for who holds the lock, before it
/// starts anything. True: there was something.
///
/// The file's own number is in it too: in a copy of the home the run may be one that is still there.
pub fn tidy(lock: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let file = std::fs::metadata(lock)?.ino();
    let said = std::fs::read_to_string(lock)?;
    let before = said.strip_suffix(&format!(" {file}"));
    // the same: a daemon in this process, as in tests, that ended in order
    let before = before.filter(|b| b.len() == run().len() && *b != run());
    let there = before.is_some_and(|before| {
        let left = Tree {
            root: 0,
            mark: Some(format!("{MARK}={before}.")),
            let_go: AtomicBool::new(true),
        };
        let there = left.gone() == Some(false);
        if there {
            left.kill();
        }
        there
    });
    // written over, not replaced: it's locked
    std::fs::write(lock, format!("{} {file}", run()))?;
    Ok(there)
}

impl Tree {
    pub fn of(root: u32) -> Tree {
        Tree {
            root: root as i32,
            mark: None,
            let_go: AtomicBool::new(false),
        }
    }

    /// `child` was started by `cmd`, with the mark that is on it. Can fail on Windows only.
    pub fn adopt(cmd: &Command, child: &Child) -> std::io::Result<Tree> {
        let mark = cmd.get_envs().find(|(k, _)| *k == MARK);
        let mark = mark.and_then(|(_, v)| Some(format!("{MARK}={}", v?.to_str()?)));
        Ok(Tree {
            mark,
            ..Tree::of(child.id())
        })
    }

    /// Asks it to end. False: it can't be asked, since it has ended.
    pub fn ask(&self) -> bool {
        if self.root_let_go() {
            return false;
        }
        signal(-self.root, libc::SIGTERM);
        // shells in a terminal, and only they, take no notice of that: this is what a closed window tells them
        if self.mark.is_none() {
            signal(-self.root, libc::SIGHUP);
        }
        // one that is stopped hears it only when it goes on
        signal(-self.root, libc::SIGCONT);
        true
    }

    pub fn kill(&self) {
        let mut found = BTreeSet::new();
        // stopped before they are killed: what can't run starts nothing more while the rest is looked for
        for _ in 0..16 {
            if !self.root_let_go() {
                signal(-self.root, libc::SIGSTOP);
            }
            let new: Vec<i32> = self.members().difference(&found).copied().collect();
            if new.is_empty() {
                break;
            }
            new.iter().for_each(|p| signal(*p, libc::SIGSTOP));
            found.extend(new);
        }
        if !self.root_let_go() {
            signal(-self.root, libc::SIGKILL);
        }
        found.iter().for_each(|p| signal(*p, libc::SIGKILL));
    }

    /// Nothing of it is left. Asked as soon as the root was waited for, so its number isn't taken for the tree's later.
    /// None (can't tell) is Windows' only.
    pub fn gone(&self) -> Option<bool> {
        Some(self.root_let_go() && self.members().is_empty())
    }

    fn root_let_go(&self) -> bool {
        if !self.let_go.load(Ordering::SeqCst) {
            // SAFETY: signal 0 only asks whether the group has members, one not waited for included
            let none = unsafe { libc::kill(-self.root, 0) } != 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
            // the kernel doesn't give a number out again while a session has it
            let none = none && !processes().iter().any(|p| p.session == self.root);
            self.let_go.store(none, Ordering::SeqCst);
        }
        self.let_go.load(Ordering::SeqCst)
    }

    /// Never the daemon itself or its group.
    fn members(&self) -> BTreeSet<i32> {
        let root = (!self.root_let_go()).then_some(self.root);
        if root.is_none() && self.mark.is_none() {
            return BTreeSet::new();
        }
        let all = processes();
        // SAFETY: plain calls
        let (me, own) = unsafe { (libc::getpid(), libc::getpgrp()) };
        let marked: BTreeSet<i32> = match &self.mark {
            Some(m) => all.iter().filter(|p| p.has(m)).map(|p| p.pid).collect(),
            None => BTreeSet::new(),
        };
        let mut groups = BTreeSet::from_iter(root);
        let mut in_it = BTreeSet::new();
        loop {
            let before = in_it.len();
            for p in &all {
                let is = p.pid != me
                    && (groups.contains(&p.group)
                        || Some(p.session) == root
                        || in_it.contains(&p.parent)
                        || marked.contains(&p.pid));
                if is && in_it.insert(p.pid) && p.group != own && p.group > 1 {
                    // a shell in a terminal gives each job a group of its own
                    groups.insert(p.group);
                }
            }
            if in_it.len() == before {
                return in_it;
            }
        }
    }
}

fn signal(to: i32, signal: i32) {
    // never 0, 1, -1: this group, init, everything
    if !(-1..=1).contains(&to) {
        // SAFETY: a plain call
        unsafe { libc::kill(to, signal) };
    }
}

struct Process {
    pid: i32,
    parent: i32,
    group: i32,
    session: i32,
}

impl Process {
    /// Only this user's can be read. Empty means none, or a moment too early: while another program takes the process
    /// over (`exec`), its environment and its command line read as empty.
    #[cfg(target_os = "linux")]
    fn has(&self, mark: &str) -> bool {
        // in one go: between two reads the program may have changed, and then the rest is missing
        let mut buf = vec![0; 256 * 1024];
        let mut read = |what| {
            std::fs::File::open(format!("/proc/{}/{what}", self.pid))
                .and_then(|mut f| std::io::Read::read(&mut f, &mut buf))
                .map(|n| buf[..n].to_vec())
        };
        for n in 0..200 {
            match read("environ") {
                Ok(env) if !env.is_empty() => {
                    return env
                        .split(|b| *b == 0)
                        .any(|v| v.starts_with(mark.as_bytes()));
                }
                Ok(_) if n < 20 || read("cmdline").is_ok_and(|c| c.is_empty()) => {}
                _ => return false,
            }
            // it has ended
            if std::fs::read_link(format!("/proc/{}/exe", self.pid)).is_err() {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        false
    }

    /// The kernel tells a process's arguments and environment in one piece, each ending in 0: this user's only, and
    /// without the environment for some programs.
    #[cfg(target_os = "macos")]
    fn has(&self, mark: &str) -> bool {
        // as much as there can be (ARG_MAX), and a little more
        let mut buf = vec![0u8; 1024 * 1024 + 4096];
        let mut len = buf.len();
        let mut what = [libc::CTL_KERN, libc::KERN_PROCARGS2, self.pid];
        // SAFETY: `what` has three numbers, and `len` is as long as the buffer
        let done = unsafe {
            libc::sysctl(
                what.as_mut_ptr(),
                3,
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        done == 0
            && buf[..len]
                .split(|b| *b == 0)
                .any(|v| v.starts_with(mark.as_bytes()))
    }
}

/// Every process there is, without those that only wait to be waited for.
#[cfg(target_os = "linux")]
fn processes() -> Vec<Process> {
    let pids = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    pids.filter_map(|p| {
        let pid = p.file_name().to_str()?.parse().ok()?;
        let stat = std::fs::read(p.path().join("stat")).ok()?;
        // "pid (name) state ppid pgrp session …", where the name can hold anything, a ")" too
        let end = stat.iter().rposition(|b| *b == b')')?;
        let rest = std::str::from_utf8(&stat[end + 1..]).ok()?;
        let mut rest = rest.split_ascii_whitespace();
        let dead = matches!(rest.next()?, "Z" | "X");
        let mut n = rest.map_while(|n| n.parse().ok());
        let (parent, group, session) = (n.next()?, n.next()?, n.next()?);
        (!dead).then_some(Process {
            pid,
            parent,
            group,
            session,
        })
    })
    .collect()
}

#[cfg(target_os = "macos")]
fn processes() -> Vec<Process> {
    let said = Command::new("/bin/ps")
        .args(["-A", "-o", "pid=,ppid=,pgid=,stat="])
        .output();
    let said = said.map(|o| o.stdout).unwrap_or_default();
    String::from_utf8_lossy(&said)
        .lines()
        .filter_map(|l| {
            let mut l = l.split_whitespace();
            let mut n = || l.next()?.parse().ok();
            let (pid, parent, group) = (n()?, n()?, n()?);
            let dead = l.next()?.starts_with('Z');
            // `ps` tells a session's address, not its number
            // SAFETY: only asks; -1 when it has gone
            let session = unsafe { libc::getsid(pid) };
            (!dead).then_some(Process {
                pid,
                parent,
                group,
                session,
            })
        })
        .collect()
}

/// Where a signal is noted for the thread that waits: hardly anything else may be done in a handler.
static NOTE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn note(_: libc::c_int) {
    // SAFETY: `write` may be called here; the pipe is never closed
    unsafe { libc::write(NOTE.load(Ordering::SeqCst), b"!".as_ptr().cast(), 1) };
}

/// Takes back what whoever started the daemon left behind. A script's background jobs have Ctrl+C ignored, and every
/// program started here would inherit that; with SIGCHLD ignored, no exit code is ever told. And a process may have few
/// files open at first (256 on macOS): fewer than the connections and terminals of a busy day.
pub fn take_over() {
    // SAFETY: back to what is usual, and a limit raised no further than this user may
    unsafe {
        for s in [libc::SIGINT, libc::SIGQUIT, libc::SIGCHLD] {
            libc::signal(s, libc::SIG_DFL);
        }
        let mut files: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut files) == 0 {
            // macOS takes no more than this, whatever it says
            files.rlim_cur = files.rlim_max.min(10240).max(files.rlim_cur);
            libc::setrlimit(libc::RLIMIT_NOFILE, &files);
        }
    }
}

/// Ctrl+C, `kill`, the end of the session and a closed terminal: `stop` is called, since what the daemon started would
/// go on without it. The second one of a kind ends it at once.
pub fn on_end(stop: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    use std::io::Read;
    use std::os::fd::IntoRawFd;
    let (mut noted, to) = std::io::pipe()?;
    NOTE.store(to.into_raw_fd(), Ordering::SeqCst);
    std::thread::Builder::new().spawn(move || {
        if noted.read_exact(&mut [0]).is_ok() {
            stop();
        }
    })?;
    for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: both are filled before they are read, and `note` does only what a handler may
        unsafe {
            let mut new: libc::sigaction = std::mem::zeroed();
            let mut old: libc::sigaction = std::mem::zeroed();
            libc::sigaction(s, std::ptr::null(), &mut old);
            // under `nohup` it stays
            if s == libc::SIGHUP && old.sa_sigaction == libc::SIG_IGN {
                continue;
            }
            new.sa_sigaction = note as extern "C" fn(libc::c_int) as usize;
            new.sa_flags = libc::SA_RESTART | libc::SA_RESETHAND;
            libc::sigemptyset(&mut new.sa_mask);
            libc::sigaction(s, &new, std::ptr::null_mut());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    /// Runs `script`, in which `say` tells the number of a process, until `n` of them are told.
    fn run(script: &str, n: usize) -> (Child, Tree, Vec<i32>) {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .process_group(0);
        mark(&mut c);
        let mut child = c.spawn().unwrap();
        let tree = Tree::adopt(&c, &child).unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let pids = lines
            .take(n)
            .map(|l| l.unwrap().trim().parse().unwrap())
            .collect();
        (child, tree, pids)
    }

    fn soon(what: &str, is: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(10);
        while !is() {
            assert!(Instant::now() < until, "waited too long for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn runs(pid: i32) -> bool {
        processes().iter().any(|p| p.pid == pid)
    }

    #[test]
    fn a_child_and_deaf_ones_are_ended() {
        let deaf = "trap '' TERM HUP INT; echo $$; while :; do sleep 60; done";
        let script = format!("sh -c \"{}\" & {deaf}", deaf.replace('$', "\\$"));
        let (mut child, tree, pids) = run(&script, 2);
        assert!(pids.iter().all(|p| runs(*p)) && tree.gone() == Some(false));
        tree.kill();
        child.wait().unwrap();
        soon("the tree's end", || tree.gone() == Some(true));
        assert!(!pids.iter().any(|p| runs(*p)));
        // its number may be another's from here on: nothing is looked for or ended by it
        assert!(tree.let_go.load(Ordering::SeqCst));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn what_left_its_group_session_or_parent_is_ended() {
        let own = "setsid sh -c 'echo $$; exec sleep 60' &";
        // below the root; what daemons do, its parent ended too; the root ended as well
        for (script, below, ends) in [
            (format!("{own} sleep 60"), true, false),
            (format!("({own}) ; sleep 60"), false, false),
            (format!("({own})"), false, true),
        ] {
            let (mut child, tree, pids) = run(&script, 1);
            if ends {
                child.wait().unwrap();
            }
            soon("it to be on its own", || {
                let all = processes();
                let it = all.iter().find(|p| p.pid == pids[0]).unwrap();
                it.session == pids[0] && below == (it.parent == child.id() as i32)
            });
            assert_eq!(tree.gone(), Some(false));
            tree.kill();
            child.wait().unwrap();
            soon("the tree's end", || tree.gone() == Some(true));
            // (one that is dying has no environment any more, and is there for a moment longer)
            soon("its end", || !runs(pids[0]));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_mark_is_seen_while_a_program_takes_over() {
        let again = r#"echo $$; exec sh -c 'exec sh -c "$0" "$0"' 'exec sh -c "$0" "$0"'"#;
        let (mut child, tree, pids) = run(again, 1);
        let mark = tree.mark.clone().unwrap();
        let it = processes().into_iter().find(|p| p.pid == pids[0]).unwrap();
        let seen = (0..500).filter(|_| it.has(&mark)).count();
        tree.kill();
        child.wait().unwrap();
        assert_eq!(seen, 500);
    }

    #[test]
    fn another_tree_and_the_daemon_stay() {
        let script = "echo $$; exec sleep 60";
        let (mut one, tree, _) = run(script, 1);
        let (mut other, others, pids) = run(script, 1);
        tree.kill();
        one.wait().unwrap();
        assert!(runs(pids[0]) && others.gone() == Some(false));
        others.kill();
        other.wait().unwrap();
        soon("the other's end", || others.gone() == Some(true));
    }

    #[test]
    fn this_process_is_found() {
        let me = std::process::id() as i32;
        let all = processes();
        let it = all.iter().find(|p| p.pid == me).unwrap();
        // SAFETY: plain calls
        let is = unsafe { (libc::getppid(), libc::getpgrp(), libc::getsid(0)) };
        assert_eq!((it.parent, it.group, it.session), is);
    }
}
