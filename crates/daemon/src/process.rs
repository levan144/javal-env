//! OS process control for supervised services.
//!
//! - Windows: every service runs in its own Job Object with
//!   `KILL_ON_JOB_CLOSE`, so stopping the service (or the daemon dying)
//!   ends the whole process tree, including Nginx workers and php-cgi
//!   children. Services start without a console window.
//! - Unix: every service leads its own process group; stopping sends
//!   SIGTERM to the group, then SIGKILL if it does not exit in time.

#![allow(unsafe_code)]

use std::io;

use tokio::process::{Child, Command};

/// Settings applied to a service command before it is spawned.
pub fn prepare(cmd: &mut Command) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    cmd.kill_on_drop(true);
}

/// Owns whatever is needed to end a service's whole process tree.
#[derive(Debug)]
pub struct Group {
    #[cfg(windows)]
    job: windows::Job,
    #[cfg(unix)]
    pgid: Option<i32>,
}

impl Group {
    /// Take control of a freshly spawned child.
    pub fn adopt(child: &Child) -> io::Result<Self> {
        #[cfg(windows)]
        {
            let job = windows::Job::new()?;
            if let Some(handle) = child.raw_handle() {
                job.assign(handle)?;
            }
            Ok(Self { job })
        }
        #[cfg(unix)]
        {
            Ok(Self {
                pgid: child.id().and_then(|p| i32::try_from(p).ok()),
            })
        }
    }

    /// Ask the tree to stop (Unix: SIGTERM). Windows has no portable
    /// request, so this does nothing there; callers use the service's own
    /// stop command and then [`Group::kill`].
    pub fn terminate(&self) {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            unix::signal_group(pgid, libc::SIGTERM);
        }
    }

    /// End every process in the tree now.
    pub fn kill(&self) {
        #[cfg(windows)]
        self.job.terminate();
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            unix::signal_group(pgid, libc::SIGKILL);
        }
    }
}

#[cfg(unix)]
mod unix {
    pub fn signal_group(pgid: i32, signal: i32) {
        if pgid <= 1 {
            return;
        }
        // SAFETY: kill(2) takes plain integers and has no memory effects.
        // A negative pid addresses the process group that `prepare` created
        // for this service only, never the daemon's own group.
        unsafe {
            libc::kill(-pgid, signal);
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::io;
    use std::os::windows::io::RawHandle;
    use std::ptr;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };

    #[derive(Debug)]
    pub struct Job(HANDLE);

    // SAFETY: a job handle is a kernel object reference that may be used
    // from any thread.
    unsafe impl Send for Job {}
    // SAFETY: as above; the methods only pass the handle to thread-safe
    // kernel calls.
    unsafe impl Sync for Job {}

    impl Job {
        pub fn new() -> io::Result<Self> {
            // SAFETY: null attributes and name create an anonymous job with
            // default security; the handle is checked before use.
            let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Self(handle);
            // SAFETY: zeroed is a valid bit pattern for this plain C struct.
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: `info` lives for the call and its size is passed.
            let ok = unsafe {
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    u32::try_from(std::mem::size_of_val(&info)).unwrap_or(u32::MAX),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }

        pub fn assign(&self, process: RawHandle) -> io::Result<()> {
            // SAFETY: both handles are valid for the duration of the call;
            // `process` comes from a live tokio Child.
            let ok = unsafe { AssignProcessToJobObject(self.0, process as HANDLE) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub fn terminate(&self) {
            // SAFETY: the job handle is valid until Drop.
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle was returned by CreateJobObjectW and is
            // closed exactly once; closing it kills the remaining tree.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}
