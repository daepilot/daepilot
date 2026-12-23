//! Starts a daemon that outlives the command, its terminal and the app that ran it.

use super::ALREADY_RUNNING;
use super::link::Link;
use crate::safe;
use crate::server::files::{self, Info};
use serde_json::json;
use std::path::Path;
use std::time::{Duration, Instant};

/// The daemon that answers, if one does, and how much runs in it.
pub fn running(home: &Path) -> Option<(Info, u64)> {
    let info = files::read_info(home)?;
    let status = Link::open(home)
        .ok()?
        .call("daemon.status", json!({}))
        .ok()?;
    (status["pid"] == info.pid).then(|| (info, status["busy"].as_u64().unwrap_or(0)))
}

/// Starts `exe` as the daemon unless one runs, and returns once it answers.
pub fn start(home: &Path, exe: &Path) -> Result<Info, String> {
    if let Some((info, _)) = running(home) {
        return Ok(info);
    }
    safe::create_dir(home).map_err(|e| format!("{}: {e}", home.display()))?;
    // a full disk, a folder of somebody else: the daemon couldn't even log it
    let probe = home.join(format!("daemon.probe-{}", safe::id()));
    safe::write_bytes(&probe, &[0; 4096])
        .and_then(|()| std::fs::remove_file(&probe))
        .map_err(|e| format!("{} can't be written: {e}", home.display()))?;
    let launch = || Child::start(exe, home).map_err(|e| format!("can't start the daemon: {e}"));
    let mut child = launch()?;
    let see = || format!("see {}", files::log_file(home).display());
    let until = Instant::now() + Duration::from_secs(20);
    while Instant::now() < until {
        if let Some((info, _)) = running(home) {
            // another start was faster: ours must not wait for its turn
            if info.pid != child.pid() {
                child.kill();
            }
            return Ok(info);
        }
        match child.ended() {
            // the one that ran was about to end, and took longer than ours waits
            Some(code) if code == ALREADY_RUNNING as i64 && !files::lock_held(home) => {
                child = launch()?;
            }
            Some(code) if code != ALREADY_RUNNING as i64 => {
                return Err(format!("the daemon ended with code {code}, {}", see()));
            }
            _ => std::thread::sleep(Duration::from_millis(30)),
        }
    }
    child.kill();
    Err(format!("the daemon didn't answer, {}", see()))
}

/// Ctrl+C ends the daemon in a terminal. On Windows the daemon may be started with Ctrl+C ignored, which every program
/// it starts would inherit.
pub fn take_ctrl_c() {
    #[cfg(windows)]
    // SAFETY: a null handler with 0 only clears this process's "ignore Ctrl+C"
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 0);
    }
    #[cfg(unix)]
    crate::unix::take_over();
}

#[cfg(windows)]
struct Child {
    process: std::os::windows::io::OwnedHandle,
    pid: u32,
}

#[cfg(windows)]
impl Child {
    /// No console, no inherited handle (std would pass this command's pipes on, and whoever reads them would wait for
    /// the daemon), and outside the job of the app that ran the command, where the job allows it.
    fn start(exe: &Path, home: &Path) -> std::io::Result<Child> {
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::Threading::{
            CREATE_BREAKAWAY_FROM_JOB, CreateProcessW, DETACHED_PROCESS, PROCESS_INFORMATION,
            STARTUPINFOW,
        };
        let wide = |s: &std::ffi::OsStr| s.encode_wide().chain([0]).collect::<Vec<u16>>();
        let (app, folder) = (wide(exe.as_os_str()), wide(home.as_os_str()));
        let mut last = std::io::Error::other("not tried");
        for how in [
            DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB,
            DETACHED_PROCESS,
        ] {
            // CreateProcessW may write into it
            let mut line = wide("daepilot daemon run".as_ref());
            // SAFETY: plain C structs where all zero is valid; the strings end in 0 and outlive the call; the handles
            // it gives are ours and closed once
            unsafe {
                let mut si: STARTUPINFOW = std::mem::zeroed();
                si.cb = size_of::<STARTUPINFOW>() as u32;
                let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
                let (null, env) = (std::ptr::null(), std::ptr::null());
                let ok = CreateProcessW(
                    app.as_ptr(),
                    line.as_mut_ptr(),
                    null,
                    null,
                    0,
                    how,
                    env,
                    folder.as_ptr(),
                    &si,
                    &mut pi,
                );
                if ok != 0 {
                    drop(OwnedHandle::from_raw_handle(pi.hThread));
                    return Ok(Child {
                        process: OwnedHandle::from_raw_handle(pi.hProcess),
                        pid: pi.dwProcessId,
                    });
                }
            }
            last = std::io::Error::last_os_error();
        }
        Err(last)
    }

    fn pid(&self) -> u32 {
        self.pid
    }

    fn ended(&mut self) -> Option<i64> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
        let mut code = 0;
        // SAFETY: the handle is open as long as `self`
        unsafe {
            if WaitForSingleObject(self.process.as_raw_handle(), 0) != WAIT_OBJECT_0 {
                return None;
            }
            GetExitCodeProcess(self.process.as_raw_handle(), &mut code);
        }
        Some(code as i64)
    }

    fn kill(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Threading::{TerminateProcess, WaitForSingleObject};
        // SAFETY: as above
        unsafe {
            TerminateProcess(self.process.as_raw_handle(), ALREADY_RUNNING as u32);
            WaitForSingleObject(self.process.as_raw_handle(), 5000);
        }
    }
}

#[cfg(unix)]
struct Child(std::process::Child);

#[cfg(unix)]
impl Child {
    /// A session of its own: closing the terminal doesn't reach it. Nor does it keep what this command was handed: a
    /// pipe or a lock of the app or script that ran it would stay open as long as the daemon.
    fn start(exe: &Path, home: &Path) -> std::io::Result<Child> {
        use std::os::unix::process::CommandExt;
        use std::process::Stdio;
        let mut c = std::process::Command::new(exe);
        c.args(["daemon", "run"]).current_dir(home);
        c.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // started by a program of another daemon, it doesn't end with that one
        c.env_remove(crate::unix::MARK);
        // SAFETY: only asks
        let files = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) }.clamp(256, 65536) as i32;
        // SAFETY: both may be called between fork and exec. Closed at exec, not now: std still needs one of its own
        unsafe {
            c.pre_exec(move || {
                libc::setsid();
                for f in 3..files {
                    libc::fcntl(f, libc::F_SETFD, libc::FD_CLOEXEC);
                }
                Ok(())
            });
        }
        c.spawn().map(Child)
    }

    fn pid(&self) -> u32 {
        self.0.id()
    }

    fn ended(&mut self) -> Option<i64> {
        let status = self.0.try_wait().ok()??;
        Some(status.code().unwrap_or(-1) as i64)
    }

    fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
