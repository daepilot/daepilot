//! A process and everything it starts, killable as one even after the process itself is gone.
//!
//! Windows: a job object that allows no breakaway. libuv (node, and what is built on it) puts each child in a job of
//! its own whose children may break away silently, and a silent breakaway climbs past every parent job that allows
//! one: here it stops. Unix: see `unix.rs`. A terminal's tree has no mark there: what left the terminal for good, as
//! `tmux` does, outlives it, as it does in any terminal.

#[cfg(windows)]
pub use windows::Tree;

#[cfg(unix)]
pub use crate::unix::Tree;

#[cfg(windows)]
mod windows {
    use std::io::Error;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
        QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{TerminateProcess, WaitForSingleObject};

    pub struct Tree {
        job: usize,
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
                    return Ok(Some(Tree { job: job as usize }));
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
