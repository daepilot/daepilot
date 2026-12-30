//! Starting a process with pipes or in a pseudo terminal, contained as one tree.

use super::tree::Tree;
use daepilot_protocol::{CMD_QUOTE, Failure, ProcessStart, Terminal, is_env_name, line_for_cmd};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A process just started.
pub struct Started {
    pub pid: Option<u32>,
    /// None: it had ended before it could be contained
    pub tree: Option<Tree>,
    pub input: Box<dyn Write + Send>,
    /// a terminal's output, or stdout and stderr
    pub outs: Vec<Box<dyn Read + Send>>,
    /// blocks until it ends: its exit code, None when a signal killed it
    pub wait: Box<dyn FnOnce() -> Option<i64> + Send>,
    /// a terminal's own end: resized here, closed when dropped
    pub master: Option<Box<dyn MasterPty + Send>>,
}

type Env = Vec<(OsString, OsString)>;

pub fn size(t: &Terminal) -> Result<PtySize, Failure> {
    let ok = 1..=i16::MAX as u16;
    if !ok.contains(&t.cols) || !ok.contains(&t.rows) {
        return Err(Failure::invalid(
            "a terminal needs at least one column and one row",
        ));
    }
    Ok(PtySize {
        rows: t.rows,
        cols: t.cols,
        pixel_width: 0,
        pixel_height: 0,
    })
}

pub fn start(req: &ProcessStart) -> Result<Started, Failure> {
    let nul = |s: &String| s.contains('\0');
    if req.command.first().is_none_or(|p| p.is_empty()) {
        return Err(Failure::invalid("command is empty"));
    }
    if req.command.iter().any(nul) || req.folder.iter().any(nul) {
        return Err(Failure::invalid("command and folder can't hold a NUL"));
    }
    let mut names = req
        .env
        .keys()
        .chain(req.base_env.iter().flat_map(|b| b.keys()));
    let mut values = req
        .env
        .values()
        .flatten()
        .chain(req.base_env.iter().flat_map(|b| b.values()));
    if !names.all(|n| is_env_name(n)) || values.any(nul) {
        return Err(Failure::invalid(
            "env has a name or value the system can't take",
        ));
    }
    let mut env = environment(req);
    let folder = folder(req, &env)?;
    let mut req = req.clone();
    if line_for_cmd(&mut req.command) {
        env.push((CMD_QUOTE.0.into(), CMD_QUOTE.1.into()));
    }
    let req = &req;
    match &req.terminal {
        Some(t) => start_terminal(req, size(t)?, &folder, env),
        None => start_pipes(req, &folder, env),
    }
}

/// The child's environment: `base_env` or the user's own, then the changes. Windows compares names without case.
fn environment(req: &ProcessStart) -> Env {
    let same = |a: &OsString, b: &OsString| {
        if cfg!(windows) {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    };
    let mut env: Env = match &req.base_env {
        Some(b) => b.iter().map(|(k, v)| (k.into(), v.into())).collect(),
        None => {
            let mut env = crate::env::user();
            // the daemon is in no terminal, but this is one
            if cfg!(unix) && req.terminal.is_some() && !env.iter().any(|(k, _)| k == "TERM") {
                env.push(("TERM".into(), "xterm-256color".into()));
            }
            env
        }
    };
    for (k, v) in &req.env {
        let k = OsString::from(k);
        env.retain(|(have, _)| !same(have, &k));
        if let Some(v) = v {
            env.push((k, v.into()));
        }
    }
    env
}

fn lookup<'a>(env: &'a Env, name: &str) -> Option<&'a OsString> {
    env.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v)
}

/// Where it runs: the folder asked for, else the user's home.
fn folder(req: &ProcessStart, env: &Env) -> Result<PathBuf, Failure> {
    let Some(f) = &req.folder else {
        let home =
            lookup(env, if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
        return Ok(home
            .filter(|h| h.is_dir())
            .unwrap_or_else(std::env::temp_dir));
    };
    let path = PathBuf::from(f);
    if !path.is_absolute() {
        return Err(Failure::invalid(format!(
            "folder has to be a full path: {f}"
        )));
    }
    if !path.is_dir() {
        return Err(Failure::invalid(format!("no such folder: {f}")));
    }
    Ok(path)
}

fn cannot_start(program: &str, why: impl std::fmt::Display) -> Failure {
    Failure::invalid(format!("can't start {program}: {why}"))
}

/// Through std. On Windows only for a batch file, which std knows how to quote for.
fn start_std(
    req: &ProcessStart,
    program: &Path,
    folder: &Path,
    env: Env,
) -> Result<Started, Failure> {
    let mut cmd = Command::new(program);
    cmd.args(&req.command[1..])
        .current_dir(folder)
        .env_clear()
        .envs(env);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
        crate::unix::mark(&mut cmd);
    }
    let mut child = cmd.spawn().map_err(|e| cannot_start(&req.command[0], e))?;
    #[cfg(windows)]
    let tree = {
        use std::os::windows::io::AsRawHandle;
        // SAFETY: the child's own handle, open until `child` goes
        unsafe { Tree::adopt(child.as_raw_handle(), true) }.map_err(Failure::internal)?
    };
    #[cfg(unix)]
    let tree = Some(Tree::adopt(&cmd, &child).map_err(Failure::internal)?);
    let missing = || Failure::internal("a pipe is missing");
    Ok(Started {
        pid: Some(child.id()),
        tree,
        input: Box::new(child.stdin.take().ok_or_else(missing)?),
        outs: vec![
            Box::new(child.stdout.take().ok_or_else(missing)?),
            Box::new(child.stderr.take().ok_or_else(missing)?),
        ],
        wait: Box::new(move || child.wait().ok().and_then(|s| s.code()).map(i64::from)),
        master: None,
    })
}

#[cfg(unix)]
fn start_pipes(req: &ProcessStart, folder: &Path, env: Env) -> Result<Started, Failure> {
    start_std(req, Path::new(&req.command[0]), folder, env)
}

#[cfg(windows)]
fn start_pipes(req: &ProcessStart, folder: &Path, env: Env) -> Result<Started, Failure> {
    use std::sync::Mutex;
    // while a child is made its pipe ends are inheritable, and std's `Command` hands a child every such handle:
    // a pipe held by another child would never end
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let program = win::resolve(&req.command[0], &env, folder)
        .ok_or_else(|| cannot_start(&req.command[0], "no such program"))?;
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    if win::is_batch(&program) {
        return start_std(req, &program, folder, env);
    }
    win::start(&program, &req.command[1..], folder, env)
        .map_err(|e| cannot_start(&req.command[0], e))
}

/// The command a terminal starts.
#[cfg(unix)]
fn terminal_command(
    req: &ProcessStart,
    _folder: &Path,
    _env: &Env,
) -> Result<Vec<OsString>, Failure> {
    Ok(req.command.iter().map(OsString::from).collect())
}

#[cfg(windows)]
fn terminal_command(
    req: &ProcessStart,
    folder: &Path,
    env: &Env,
) -> Result<Vec<OsString>, Failure> {
    let program = win::resolve(&req.command[0], env, folder)
        .ok_or_else(|| cannot_start(&req.command[0], "no such program"))?;
    let args = req.command[1..].iter().map(OsString::from);
    if !win::is_batch(&program) {
        return Ok(std::iter::once(program.into()).chain(args).collect());
    }
    // portable-pty quotes for a program, not for cmd.exe: what cmd.exe would read as its own is refused
    let special = |s: &str| s.contains(['"', '&', '|', '<', '>', '^', '%', '!', '\r', '\n']);
    if req.command[1..].iter().any(|a| special(a)) || special(&program.to_string_lossy()) {
        return Err(cannot_start(
            &req.command[0],
            "a batch file in a terminal can't take these arguments",
        ));
    }
    // `call` first: cmd.exe strips the quotes of a line that starts with one
    let shell = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
    Ok([
        shell,
        "/d".into(),
        "/c".into(),
        "call".into(),
        program.into(),
    ]
    .into_iter()
    .chain(args)
    .collect())
}

fn start_terminal(
    req: &ProcessStart,
    size: PtySize,
    folder: &Path,
    env: Env,
) -> Result<Started, Failure> {
    let command = terminal_command(req, folder, &env)?;
    let pair = native_pty_system()
        .openpty(size)
        .map_err(Failure::internal)?;
    let input = pair.master.take_writer().map_err(Failure::internal)?;
    let output = pair.master.try_clone_reader().map_err(Failure::internal)?;
    let mut cmd = CommandBuilder::from_argv(command);
    cmd.cwd(folder);
    cmd.env_clear();
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| cannot_start(&req.command[0], e))?;
    drop(pair.slave);
    // closing the terminal ends what still uses it. A window opened from a shell outlives the shell, as it does in
    // any terminal, unless the terminal is killed
    #[cfg(windows)]
    let tree = match child.as_raw_handle() {
        // SAFETY: the child's own handle, open until `child` goes
        Some(h) => unsafe { Tree::adopt(h, false) }.map_err(Failure::internal)?,
        None => None,
    };
    #[cfg(unix)]
    let tree = child.process_id().map(Tree::of);
    Ok(Started {
        pid: child.process_id(),
        tree,
        input,
        outs: vec![output],
        // signed, as std has it
        wait: Box::new(move || {
            child
                .wait()
                .ok()
                .filter(|s| s.signal().is_none())
                .map(|s| i64::from(s.exit_code() as i32))
        }),
        master: Some(pair.master),
    })
}

/// A process with its three pipe ends and nothing else of the daemon's. std's `Command` hands a child every
/// inheritable handle, a socket just accepted among them: the child would hold that connection open for its whole
/// life.
#[cfg(windows)]
mod win {
    use super::super::tree::Tree;
    use super::{Env, Started, lookup};
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::io::Error;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::{Path, PathBuf};
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{
        HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE,
        InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION,
        ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
        WaitForSingleObject,
    };

    const PROGRAMS: [&str; 4] = ["exe", "com", "cmd", "bat"];

    fn extension(p: &Path) -> String {
        p.extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase()
    }

    pub fn is_batch(program: &Path) -> bool {
        matches!(extension(program).as_str(), "cmd" | "bat")
    }

    /// `program` as a full path: from `folder` when it names a directory, else from the child's `PATH`. The usual
    /// extensions are tried before the bare name, which next to an npm `.cmd` is a script for a Unix shell.
    pub fn resolve(program: &str, env: &Env, folder: &Path) -> Option<PathBuf> {
        let mut names = vec![];
        if !PROGRAMS.contains(&extension(Path::new(program)).as_str()) {
            names.extend(PROGRAMS.map(|e| format!("{program}.{e}")));
        }
        names.push(program.into());
        let dirs: Vec<PathBuf> = if Path::new(program).components().count() > 1 {
            vec![folder.into()]
        } else {
            std::env::split_paths(lookup(env, "PATH")?)
                .filter(|d| d.is_absolute())
                .collect()
        };
        dirs.iter()
            .flat_map(|d| names.iter().map(move |n| d.join(n)))
            .find(|p| p.is_file())
    }

    /// One argument, quoted so the usual parsing of a command line gives it back.
    pub fn quote(arg: &str) -> String {
        if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\u{b}', '"']) {
            return arg.into();
        }
        let mut out = String::from('"');
        let mut slashes = 0;
        for c in arg.chars() {
            if c == '\\' {
                slashes += 1;
                continue;
            }
            // backslashes count double only before a quote
            let n = if c == '"' { slashes * 2 + 1 } else { slashes };
            out.extend(std::iter::repeat_n('\\', n));
            out.push(c);
            slashes = 0;
        }
        out.extend(std::iter::repeat_n('\\', slashes * 2));
        out.push('"');
        out
    }

    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain([0]).collect()
    }

    fn block(mut env: Env) -> Vec<u16> {
        env.sort_by_key(|(k, _)| k.to_ascii_uppercase());
        let mut out = vec![];
        for (k, v) in env {
            out.extend(
                k.encode_wide()
                    .chain([u16::from(b'=')])
                    .chain(v.encode_wide())
                    .chain([0]),
            );
        }
        if out.is_empty() {
            out.push(0);
        }
        out.push(0);
        out
    }

    /// (the child's end, inheritable; ours)
    fn pipe(child_reads: bool) -> Result<(OwnedHandle, OwnedHandle), String> {
        let attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: null_mut(),
            bInheritHandle: 1,
        };
        let (mut read, mut write): (HANDLE, HANDLE) = (null_mut(), null_mut());
        // SAFETY: both handles are new and owned from here on
        unsafe {
            if CreatePipe(&mut read, &mut write, &attrs, 0) == 0 {
                return Err(Error::last_os_error().to_string());
            }
            let (read, write) = (
                OwnedHandle::from_raw_handle(read),
                OwnedHandle::from_raw_handle(write),
            );
            let (child, ours) = if child_reads {
                (read, write)
            } else {
                (write, read)
            };
            SetHandleInformation(ours.as_raw_handle(), HANDLE_FLAG_INHERIT, 0);
            Ok((child, ours))
        }
    }

    pub fn start(
        program: &Path,
        args: &[String],
        folder: &Path,
        env: Env,
    ) -> Result<Started, String> {
        let mut line = OsString::from(quote(&program.to_string_lossy()));
        for a in args {
            line.push(" ");
            line.push(quote(a));
        }
        let (app, mut line, folder, env) = (
            wide(program.as_os_str()),
            wide(&line),
            wide(folder.as_os_str()),
            block(env),
        );
        let (in_child, in_ours) = pipe(true)?;
        let (out_child, out_ours) = pipe(false)?;
        let (err_child, err_ours) = pipe(false)?;
        let inherit = [
            in_child.as_raw_handle(),
            out_child.as_raw_handle(),
            err_child.as_raw_handle(),
        ];
        // SAFETY: every buffer outlives the call that reads it; the handles made by CreateProcessW are owned at once
        unsafe {
            let mut size = 0;
            InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size);
            // u64: the list wants its alignment
            let mut list = vec![0u64; size.div_ceil(8)];
            let attrs = list.as_mut_ptr().cast();
            if InitializeProcThreadAttributeList(attrs, 1, 0, &mut size) == 0 {
                return Err(Error::last_os_error().to_string());
            }
            let listed = UpdateProcThreadAttribute(
                attrs,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                inherit.as_ptr().cast(),
                size_of_val(&inherit),
                null_mut(),
                null(),
            );
            let mut info: STARTUPINFOEXW = std::mem::zeroed();
            info.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            [
                info.StartupInfo.hStdInput,
                info.StartupInfo.hStdOutput,
                info.StartupInfo.hStdError,
            ] = inherit;
            info.lpAttributeList = attrs;
            let mut made: PROCESS_INFORMATION = std::mem::zeroed();
            // suspended, so it starts nothing before it is contained
            let ok = listed != 0
                && CreateProcessW(
                    app.as_ptr(),
                    line.as_mut_ptr(),
                    null(),
                    null(),
                    1,
                    EXTENDED_STARTUPINFO_PRESENT
                        | CREATE_NO_WINDOW
                        | CREATE_UNICODE_ENVIRONMENT
                        | CREATE_SUSPENDED,
                    env.as_ptr().cast(),
                    folder.as_ptr(),
                    &info.StartupInfo,
                    &mut made,
                ) != 0;
            let why = Error::last_os_error();
            DeleteProcThreadAttributeList(attrs);
            if !ok {
                return Err(why.to_string());
            }
            let process = OwnedHandle::from_raw_handle(made.hProcess);
            let thread = OwnedHandle::from_raw_handle(made.hThread);
            let tree = Tree::adopt(process.as_raw_handle(), true)?;
            ResumeThread(thread.as_raw_handle());
            Ok(Started {
                pid: Some(made.dwProcessId),
                tree,
                input: Box::new(File::from(in_ours)),
                outs: vec![
                    Box::new(File::from(out_ours)),
                    Box::new(File::from(err_ours)),
                ],
                wait: Box::new(move || {
                    let mut code = 0;
                    let ended = WaitForSingleObject(process.as_raw_handle(), INFINITE)
                        == WAIT_OBJECT_0
                        && GetExitCodeProcess(process.as_raw_handle(), &mut code) != 0;
                    ended.then_some(i64::from(code as i32))
                }),
                master: None,
            })
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn arguments_are_quoted_for_a_command_line() {
            assert_eq!(quote("plain"), "plain");
            assert_eq!(quote("a b"), r#""a b""#);
            assert_eq!(quote(r#"say "hi""#), r#""say \"hi\"""#);
            assert_eq!(quote(r"C:\dir with space\"), r#""C:\dir with space\\""#);
            assert_eq!(quote(r"C:\plain\"), r"C:\plain\");
            assert_eq!(quote(""), r#""""#);
        }

        #[test]
        fn a_program_is_found_on_the_childs_path() {
            let system = std::env::var("SystemRoot").unwrap() + r"\System32";
            let env = vec![("Path".into(), OsString::from(&system))];
            let here = Path::new(r"C:\");
            assert!(resolve("cmd", &env, here).unwrap().ends_with("cmd.exe"));
            assert!(
                resolve(&format!(r"{system}\cmd"), &vec![], here)
                    .unwrap()
                    .ends_with("cmd.exe")
            );
            assert_eq!(resolve("no-such-program-daepilot", &env, here), None);
            assert_eq!(resolve("cmd", &vec![], here), None);
            assert!(is_batch(Path::new(r"C:\x\codex.CMD")));
        }
    }
}
