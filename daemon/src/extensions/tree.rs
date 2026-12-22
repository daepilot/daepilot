//! A child process and everything it starts, ended as one.
//!
//! Windows: a job object nothing breaks away from; closing it, the daemon's own death included, ends them all. What
//! the child starts in the moment before it is put in the job would escape: that is before its first own code ran, in
//! practice. Unix: a process group of its own; a program that makes itself a new session escapes, and the group
//! outlives a daemon that was killed.

use std::io;
use std::process::{Child, Command, ExitStatus};

pub struct Tree {
    #[cfg(windows)]
    job: std::os::windows::io::OwnedHandle,
    #[cfg(unix)]
    group: libc::pid_t,
    /// the child was waited for: its number, and the group's, may be somebody else's
    #[cfg(unix)]
    over: std::sync::Mutex<bool>,
}

/// Starts `cmd` as the root of a tree. Not contained: not started.
pub fn spawn(cmd: &mut Command) -> io::Result<(Child, Tree)> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(cmd, 0);
    let mut child = cmd.spawn()?;
    match Tree::adopt(&child) {
        Ok(tree) => Ok((child, tree)),
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(e)
        }
    }
}

#[cfg(windows)]
impl Tree {
    fn adopt(child: &Child) -> io::Result<Tree> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::*;
        // SAFETY: a job of our own, closed by OwnedHandle on every way out, and the child's live handle
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = OwnedHandle::from_raw_handle(job);
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            // no breakaway of any kind: node puts each child in a job that lets its children leave silently, and
            // they would climb past this one too
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let size = size_of_val(&info) as u32;
            let set = SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size,
            );
            if set == 0 || AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(Tree { job })
        }
    }

    pub fn kill(&self) {
        use std::os::windows::io::AsRawHandle;
        // SAFETY: the job is open as long as `self`
        unsafe {
            windows_sys::Win32::System::JobObjects::TerminateJobObject(self.job.as_raw_handle(), 1);
        }
    }

    /// Nothing of the tree is left. Can't be asked: not empty.
    pub fn empty(&self) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::*;
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: the job is open as long as `self`; the struct is the one of this class
        let ok = unsafe {
            QueryInformationJobObject(
                self.job.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                size_of_val(&info) as u32,
                std::ptr::null_mut(),
            )
        };
        ok != 0 && info.ActiveProcesses == 0
    }

    /// Waits for the root to end, then ends what is left.
    pub fn wait(&self, child: &mut Child) -> io::Result<ExitStatus> {
        let status = child.wait();
        self.kill();
        status
    }
}

#[cfg(unix)]
impl Tree {
    fn adopt(child: &Child) -> io::Result<Tree> {
        Ok(Tree {
            group: child.id() as libc::pid_t,
            over: std::sync::Mutex::new(false),
        })
    }

    pub fn kill(&self) {
        let over = self.over.lock().unwrap();
        if !*over {
            // SAFETY: plain call; the root wasn't waited for, so the group's number is still its own
            unsafe { libc::kill(-self.group, libc::SIGKILL) };
        }
    }

    /// Nothing of the tree is left. Can't be asked: not empty.
    pub fn empty(&self) -> bool {
        // SAFETY: signal 0 only asks
        let gone = unsafe { libc::kill(-self.group, 0) } != 0;
        gone && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }

    /// Waits for the root to end, then ends what is left: before the root is reaped, while its number is taken.
    pub fn wait(&self, child: &mut Child) -> io::Result<ExitStatus> {
        loop {
            // SAFETY: `info` is only written to
            let ended = unsafe {
                let mut info: libc::siginfo_t = std::mem::zeroed();
                libc::waitid(
                    libc::P_PID,
                    self.group as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if ended == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
        self.kill();
        let mut over = self.over.lock().unwrap();
        *over = true;
        child.wait()
    }
}
