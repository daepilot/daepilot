//! A process and everything it starts, killable as one even after the process itself is gone.
//!
//! Windows: a job object that allows no breakaway. libuv (node, and what is built on it) puts each child in a job of
//! its own whose children may break away silently, and a silent breakaway climbs past every parent job that allows
//! one: here it stops. Unix: see `unix.rs`. A terminal's tree has no mark there: what left the terminal for good, as
//! `tmux` does, outlives it, as it does in any terminal.

#[cfg(windows)]
pub use windows::{Tree, interrupt};

#[cfg(unix)]
pub use crate::unix::Tree;

#[cfg(windows)]
mod windows {
    use std::io::Error;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, CTRL_C_EVENT, FreeConsole, GenerateConsoleCtrlEvent,
        SetConsoleCtrlHandler,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
        TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, GetProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        TerminateProcess, WaitForSingleObject,
    };

    /// For a process to get into its console.
    const BEGINS: Duration = Duration::from_millis(500);

    pub struct Tree {
        job: usize,
        /// the process it began with
        root: u32,
    }

    /// `daepilot daemon interrupt <pid>`: Ctrl+C for everything in that process's console. Whoever does this has to be
    /// in the console too, and a program can only be in one: so it's a program of its own.
    pub fn interrupt(pid: u32) -> std::io::Result<()> {
        // SAFETY: plain calls
        unsafe {
            FreeConsole();
            // one that has just begun isn't in its console yet, which looks the same as having none
            let until = Instant::now() + BEGINS;
            let attached = || loop {
                if AttachConsole(pid) != 0 {
                    return true;
                }
                if Instant::now() >= until {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            let done = pid != ATTACH_PARENT_PROCESS
                && attached()
                && SetConsoleCtrlHandler(None, 1) != 0
                && GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) != 0;
            if done {
                Ok(())
            } else {
                Err(Error::last_os_error())
            }
        }
    }

    impl Tree {
        /// Contains a process just started. With `closing_kills`, what is left of the tree goes when this is dropped,
        /// the daemon's own end included. None: it has already ended. An error: it can't be contained, and was killed.
        ///
        /// # Safety
        /// `process` is a live process handle.
        pub unsafe fn adopt(process: HANDLE, closing_kills: bool) -> Result<Option<Tree>, String> {
            // SAFETY: plain calls on a job made here and the caller's handle; every failure closes the job
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                if closing_kills {
                    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                }
                if !job.is_null()
                    && SetInformationJobObject(
                        job,
                        JobObjectExtendedLimitInformation,
                        (&raw const limits).cast(),
                        size_of_val(&limits) as u32,
                    ) != 0
                    && AssignProcessToJobObject(job, process) != 0
                {
                    let (job, root) = (job as usize, GetProcessId(process));
                    return Ok(Some(Tree { job, root }));
                }
                let why = Error::last_os_error();
                if !job.is_null() {
                    CloseHandle(job);
                }
                if WaitForSingleObject(process, 0) == WAIT_OBJECT_0 {
                    return Ok(None);
                }
                TerminateProcess(process, 1);
                Err(format!("the process can't be contained: {why}"))
            }
        }

        /// Asks it to end, as Ctrl+C does. False: it can't be asked, since it has ended or has no console.
        pub fn ask(&self) -> bool {
            // SAFETY: the job is open until drop. While the process is open here, its number stays its own
            let _its_own = unsafe {
                let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, self.root);
                if process.is_null() {
                    return false;
                }
                let process = OwnedHandle::from_raw_handle(process);
                let mut in_it = 0;
                let known = IsProcessInJob(process.as_raw_handle(), self.job as HANDLE, &mut in_it);
                if known == 0 || in_it == 0 {
                    return false;
                }
                process
            };
            let Ok(me) = std::env::current_exe() else {
                return false;
            };
            let asked = Command::new(me)
                .args(["daemon", "interrupt", &self.root.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .status();
            asked.is_ok_and(|s| s.success())
        }

        pub fn kill(&self) {
            // SAFETY: the job is open until drop
            unsafe { TerminateJobObject(self.job as HANDLE, 1) };
        }

        /// Nothing of it is left. None: can't tell.
        pub fn gone(&self) -> Option<bool> {
            // SAFETY: the job is open until drop; the struct is the class's own
            unsafe {
                let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
                let ok = QueryInformationJobObject(
                    self.job as HANDLE,
                    JobObjectBasicAccountingInformation,
                    (&raw mut info).cast(),
                    size_of_val(&info) as u32,
                    std::ptr::null_mut(),
                );
                (ok != 0).then_some(info.ActiveProcesses == 0)
            }
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            // SAFETY: closed once
            unsafe { CloseHandle(self.job as HANDLE) };
        }
    }
}
