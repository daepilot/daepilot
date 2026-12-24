//! An agent's process: JSON lines out of it, JSON lines into it, and everything it starts ended with it.

use crate::safe;
use serde::de::IgnoredAny;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// How much of what it writes to stderr is kept, from the end.
const STDERR_MAX: usize = 4000;
/// The longest line taken from it: more than any answer, and what one line can cost the daemon.
const LINE_MAX: usize = 64 * 1024 * 1024;

/// A process and all it starts, killable as one, also after the process itself is gone. Windows: a job object, so they
/// also end with the daemon.
#[cfg(windows)]
pub struct Tree(isize);
#[cfg(unix)]
pub use crate::unix::Tree;

#[cfg(windows)]
impl Tree {
    fn adopt(_: &Command, child: &std::process::Child) -> std::io::Result<Tree> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::*;
        // SAFETY: a job of our own and the child's live handle; `Tree` closes the job on every path
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let tree = Tree(job as isize);
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let size = size_of_val(&info) as u32;
            if SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size,
            ) == 0
                || AssignProcessToJobObject(job, child.as_raw_handle().cast()) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(tree)
        }
    }

    pub fn kill(&self) {
        // SAFETY: the handle stays open until drop
        unsafe { windows_sys::Win32::System::JobObjects::TerminateJobObject(self.0 as _, 1) };
    }
}

#[cfg(windows)]
impl Drop for Tree {
    fn drop(&mut self) {
        // SAFETY: closed once
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0 as _) };
    }
}

/// The variables an agent session leaves in what it starts. The daemon may have been started from one: its agents must
/// not take themselves for a part of it. What the user configures stays.
fn leaked(names: impl Iterator<Item = String>) -> Vec<String> {
    const MARKS: [&str; 12] = [
        "CLAUDECODE",
        "CLAUDE_CODE_SESSION_ID",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_PID",
        "AI_AGENT",
        "CODEX_THREAD_ID",
        "CODEX_CI",
        "CODEX_SANDBOX",
        "CODEX_SANDBOX_NETWORK_DISABLED",
        "CODEX_INTERNAL_ORIGINATOR_OVERRIDE",
        "PI_CODING_AGENT",
        "DAEPILOT_TOKEN",
    ];
    const KEEP: [&str; 5] = [
        "CLAUDE_CONFIG_DIR",
        "CLAUDE_CODE_GIT_BASH_PATH",
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ];
    let names: Vec<String> = names.collect();
    let inside = names
        .iter()
        .any(|n| MARKS[..3].contains(&n.to_uppercase().as_str()));
    names
        .into_iter()
        .filter(|name| {
            let n = name.to_uppercase();
            let session = n.starts_with("CLAUDE_") || n.starts_with("MCP_") || n == "NO_COLOR";
            MARKS.contains(&n.as_str()) || (inside && session && !KEEP.contains(&n.as_str()))
        })
        .collect()
}

/// `command` in `folder`, its input and output piped, no window, in a tree of its own.
fn start(command: &[String], args: &[String], folder: &Path) -> Command {
    let mut c = Command::new(&command[0]);
    c.args(&command[1..]).args(args).current_dir(folder);
    c.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let env = crate::env::user();
    let names = env.iter().filter_map(|(k, _)| k.clone().into_string().ok());
    let leaked = leaked(names);
    c.env_clear().envs(env);
    for name in leaked {
        c.env_remove(name);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        // Windows looks for a program in the current folder before `PATH`: a `git.exe` or `node.cmd` in the project
        // would run in place of the user's, and nobody is asked
        c.env("NoDefaultCurrentDirectoryInExePath", "1");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
        crate::unix::mark(&mut c);
        // an npm program starts with `env node`, and node is often only beside it (an app's PATH is short)
        if let Some(dir) = Path::new(&command[0]).parent() {
            let path = crate::env::path();
            let dirs = std::env::split_paths(&path).chain([dir.to_path_buf()]);
            if let Ok(path) = std::env::join_paths(dirs) {
                c.env("PATH", path);
            }
        }
    }
    c
}

/// Where lines go into it. Its end is the end of its input. A thread writes them: one that doesn't read must not hold up
/// who looks whether it still says something.
pub struct Input(Mutex<Option<Sender<Vec<u8>>>>);

impl Input {
    fn new(mut to: ChildStdin) -> Input {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        thread::spawn(move || {
            while let Ok(bytes) = rx.recv()
                && to.write_all(&bytes).and_then(|()| to.flush()).is_ok()
            {}
        });
        Input(Mutex::new(Some(tx)))
    }

    /// False: it's gone.
    pub fn line(&self, v: &Value) -> bool {
        self.write(format!("{v}\n").as_bytes())
    }

    pub fn write(&self, bytes: &[u8]) -> bool {
        let to = self.0.lock().unwrap();
        to.as_ref().is_some_and(|i| i.send(bytes.into()).is_ok())
    }

    pub fn close(&self) {
        self.0.lock().unwrap().take();
    }
}

/// Passes on each line that is JSON (what isn't is some program's chatter), up to the end, one longer than `max` or one
/// nested too deeply to be read: it may say what the agent did.
fn listen(from: impl Read, max: usize, to: &Sender<Value>) {
    let mut from = BufReader::new(from);
    let mut line = vec![];
    loop {
        line.clear();
        let n = (&mut from)
            .take(max as u64 + 1)
            .read_until(b'\n', &mut line);
        if !n.is_ok_and(|n| 0 < n && n <= max) {
            break;
        }
        let over = match safe::json(&line) {
            Ok(v) => to.send(v).is_err(),
            Err(_) => serde_json::from_slice::<IgnoredAny>(&line).is_ok(),
        };
        if over {
            break;
        }
    }
}

pub enum Next {
    Line(Value),
    /// nothing came in time
    Quiet,
    /// nothing will come any more
    End,
}

pub struct Child {
    pub tree: Arc<Tree>,
    pub input: Arc<Input>,
    lines: Receiver<Value>,
    /// the end of what it wrote to stderr
    tail: Arc<Mutex<Vec<u8>>>,
    stderr: Receiver<()>,
    process: std::process::Child,
}

impl Child {
    pub fn start(
        command: &[String],
        args: &[String],
        folder: &Path,
        env: &[(&str, &str)],
    ) -> std::io::Result<Child> {
        let mut c = start(command, args, folder);
        c.envs(env.iter().copied());
        let mut process = c.spawn()?;
        let tree = match Tree::adopt(&c, &process) {
            Ok(t) => Arc::new(t),
            Err(e) => {
                let _ = process.kill();
                let _ = process.wait();
                return Err(e);
            }
        };
        let (out, err) = (
            process.stdout.take().unwrap(),
            process.stderr.take().unwrap(),
        );
        let input = Arc::new(Input::new(process.stdin.take().unwrap()));
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || listen(out, LINE_MAX, &tx));
        let (tx, stderr) = mpsc::channel();
        let tail: Arc<Mutex<Vec<u8>>> = Arc::default();
        let kept = tail.clone();
        thread::spawn(move || {
            let mut err = err;
            let mut buf = [0; 4096];
            while let Ok(n @ 1..) = err.read(&mut buf) {
                let mut tail = kept.lock().unwrap();
                tail.extend_from_slice(&buf[..n]);
                let over = tail.len().saturating_sub(STDERR_MAX);
                tail.drain(..over);
                if over > 0 {
                    // not from inside a character
                    let inside = |b: &&u8| **b & 0xC0 == 0x80;
                    let half = tail.iter().take(3).take_while(inside).count();
                    tail.drain(..half);
                }
            }
            let _ = tx.send(());
        });
        Ok(Child {
            tree,
            input,
            lines,
            tail,
            stderr,
            process,
        })
    }

    pub fn next(&self, max: Duration) -> Next {
        match self.lines.recv_timeout(max) {
            Ok(v) => Next::Line(v),
            Err(RecvTimeoutError::Timeout) => Next::Quiet,
            Err(RecvTimeoutError::Disconnected) => Next::End,
        }
    }

    /// The end of what it has written to stderr so far.
    pub fn tail(&self) -> String {
        let tail = self.tail.lock().unwrap();
        safe::said(&tail).trim().to_string()
    }

    /// Ends its input, gives it `max` to leave by itself (it may be saving the conversation), then ends the tree.
    pub fn leave(&mut self, max: Duration) -> Option<ExitStatus> {
        self.input.close();
        let until = Instant::now() + max;
        while Instant::now() < until && matches!(self.process.try_wait(), Ok(None)) {
            thread::sleep(Duration::from_millis(20));
        }
        self.tree.kill();
        self.process.wait().ok()
    }

    /// Why it ended without an answer: the end of its stderr, else its exit code.
    pub fn complaint(&mut self) -> String {
        let code = self.leave(Duration::from_secs(3)).and_then(|s| s.code());
        let _ = self.stderr.recv_timeout(Duration::from_secs(2));
        match (self.tail(), code) {
            (s, _) if !s.is_empty() => s,
            (_, Some(c)) => format!("the agent ended without an answer (exit code {c})"),
            (_, None) => "the agent was ended".into(),
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        self.tree.kill();
        let _ = self.process.wait();
    }
}

/// Where an agent runs that has no work to do. It reads settings where it is, and on Linux anybody on the computer may put
/// some in the temporary folder.
fn nowhere() -> PathBuf {
    if cfg!(unix) {
        "/".into()
    } else {
        std::env::temp_dir()
    }
}

/// Runs something short to its end: its exit code and output. None: it didn't start, or took longer than `max`.
pub fn ask(command: &[String], args: &[&str], max: Duration) -> Option<(Option<i32>, String)> {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let mut c = start(command, &args, &nowhere());
    let mut child = c.stdin(Stdio::null()).spawn().ok()?;
    let tree = Tree::adopt(&c, &child).ok();
    let (out, err) = (reads(child.stdout.take()?), reads(child.stderr.take()?));
    let said = out.recv_timeout(max).ok();
    if said.is_none() {
        let _ = child.kill();
        if let Some(t) = &tree {
            t.kill();
        }
    }
    let code = child.wait().ok()?.code();
    // (pi tells its version on stderr)
    let said = said?;
    let other = || err.recv_timeout(Duration::from_secs(1)).unwrap_or_default();
    Some((
        code,
        if said.trim().is_empty() {
            other()
        } else {
            said
        },
    ))
}

/// All of a stream, once it ends.
fn reads(mut from: impl Read + Send + 'static) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut s = vec![];
        let _ = from.read_to_end(&mut s);
        let _ = tx.send(safe::said(&s));
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An agent's `.cmd` names its interpreter, or the agent `git`, and Windows looks in the current folder first: that
    /// is the project.
    #[cfg(windows)]
    #[test]
    fn a_program_in_the_folder_is_not_taken_for_one_of_the_system() {
        let dir = crate::tasks::fake::temp();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let agent = dir.path().join("agent.cmd");
        std::fs::write(&agent, "@daepilot-test-node %*\r\n").unwrap();
        let theirs = project.join("daepilot-test-node.cmd");
        std::fs::write(theirs, "@echo the project's\r\n").unwrap();
        let mut c = start(&[agent.to_string_lossy().into()], &[], &project);
        let out = c.output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    }

    #[cfg(unix)]
    #[test]
    fn a_question_is_asked_where_only_the_system_writes() {
        use std::os::unix::fs::MetadataExt;
        let (_, said) = ask(&["pwd".into()], &[], Duration::from_secs(10)).unwrap();
        let folder = std::fs::metadata(said.trim()).unwrap();
        assert_eq!((folder.uid(), folder.mode() & 0o002), (0, 0), "{said}");
    }

    #[test]
    fn a_line_without_an_end_is_the_end() {
        let (tx, rx) = mpsc::channel();
        listen(&b"1\nchatter\n22\n[3,3,3,3,3]\n4\n"[..], 8, &tx);
        drop(tx);
        assert_eq!(rx.iter().collect::<Vec<_>>(), [1, 22]);
    }

    #[test]
    fn no_line_is_passed_over_because_of_what_is_in_it() {
        let (tx, rx) = mpsc::channel();
        let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
        listen(format!("\"a\\ud83d\"\n{deep}\n2\n").as_bytes(), 1000, &tx);
        drop(tx);
        assert_eq!(rx.iter().collect::<Vec<_>>(), ["a\u{fffd}"]);
    }

    #[test]
    fn one_that_doesnt_read_holds_nobody_up() {
        let dir = crate::tasks::fake::temp();
        let pid = dir.path().join("pid").to_string_lossy().into_owned();
        let command = crate::tasks::fake::program();
        let env = [("DAEPILOT_FAKE_PID", pid.as_str())];
        let child = Child::start(&command, &["sleeper".into()], dir.path(), &env).unwrap();
        let (tx, rx) = mpsc::channel();
        let input = child.input.clone();
        thread::spawn(move || {
            input.line(&Value::from("x".repeat(4 << 20)));
            let _ = tx.send(());
        });
        assert!(rx.recv_timeout(Duration::from_secs(20)).is_ok());
    }

    /// It says so in the user's language and in the code page of the console, as when `node` isn't in the PATH of an npm
    /// program.
    #[cfg(windows)]
    #[test]
    fn what_cmd_complains_of_can_be_read() {
        let dir = crate::tasks::fake::temp();
        let command = ["cmd.exe", "/d", "/c", "no-such-program"].map(String::from);
        let said = Child::start(&command, &[], dir.path(), &[])
            .unwrap()
            .complaint();
        assert!(
            said.contains("no-such-program") && !said.contains('\u{fffd}'),
            "{said}"
        );
    }

    fn names(v: &[&str]) -> impl Iterator<Item = String> {
        v.iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn a_surrounding_session_does_not_leak() {
        let vars = [
            "Path",
            "CLAUDECODE",
            "CLAUDE_CODE_SIMPLE",
            "CLAUDE_EFFORT",
            "CLAUDE_AGENT_SDK_VERSION",
            "MCP_CONNECTION_NONBLOCKING",
            "NO_COLOR",
            "CLAUDE_CONFIG_DIR",
            "CLAUDE_CODE_USE_VERTEX",
            "CODEX_THREAD_ID",
            "CODEX_HOME",
            "ANTHROPIC_API_KEY",
        ];
        let gone = leaked(names(&vars));
        assert_eq!(
            gone,
            [
                "CLAUDECODE",
                "CLAUDE_CODE_SIMPLE",
                "CLAUDE_EFFORT",
                "CLAUDE_AGENT_SDK_VERSION",
                "MCP_CONNECTION_NONBLOCKING",
                "NO_COLOR",
                "CODEX_THREAD_ID"
            ]
        );
        // outside a session the same names are the user's own settings
        assert!(
            leaked(names(&[
                "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
                "NO_COLOR",
                "MCP_TIMEOUT"
            ]))
            .is_empty()
        );
    }
}
