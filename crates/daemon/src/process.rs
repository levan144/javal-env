//! OS process control for supervised services.
//!
//! - Windows: every service runs in its own Job Object with
//!   `KILL_ON_JOB_CLOSE`, so stopping the service (or the daemon dying)
//!   ends the whole process tree, including Nginx workers and php-cgi
//!   children. The process starts suspended and is resumed only after it
//!   is in the job, so no child can escape. No console window is shown.
//! - Unix: every service leads its own process group; stopping sends
//!   SIGTERM to the group, then SIGKILL if it does not exit in time.
//! - Services that outlive the daemon (databases) use a *named* job
//!   without `KILL_ON_JOB_CLOSE` on Windows, so a new daemon can open it
//!   again with [`Group::reattach`] and watch the process with
//!   [`watch_exit`].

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
    cmd.kill_on_drop(true);
}

/// Like [`prepare`], for long-running services that [`Group::adopt`]
/// takes over (on Windows they start suspended until then).
pub fn prepare_service(cmd: &mut Command) {
    prepare(cmd);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_SUSPENDED: u32 = 0x0000_0004;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED);
    }
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    cmd.kill_on_drop(true);
}

/// Set a named event a process waits on (to stop or reload). Only
/// Windows has these; elsewhere this returns `Unsupported` so the caller
/// falls back to a signal or command.
pub fn set_named_event(name: &str) -> io::Result<()> {
    #[cfg(windows)]
    {
        windows::set_event(name)
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// Whether the daemon runs as root (Unix). Some servers refuse to run as
/// root unless told so explicitly.
pub fn is_root() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: geteuid(2) takes no arguments, cannot fail and has no
        // memory effects.
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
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
    /// Take control of a child spawned with [`prepare_service`]. On
    /// Windows the child is resumed here, after it joined the job; on
    /// failure it is resumed anyway so it can be killed normally. With
    /// `outlive`, the tree keeps running when the daemon exits.
    pub fn adopt(child: &Child, outlive: bool) -> io::Result<Self> {
        #[cfg(windows)]
        {
            let pid = child.id().unwrap_or_default();
            let job = if outlive {
                windows::Job::create(Some(&job_name(pid)), false)
            } else {
                windows::Job::new()
            };
            let joined = job.and_then(|job| {
                if let Some(handle) = child.raw_handle() {
                    job.assign(handle)?;
                }
                Ok(job)
            });
            let resumed = windows::resume(pid);
            let job = joined?;
            resumed?;
            Ok(Self { job })
        }
        #[cfg(unix)]
        {
            let _ = outlive;
            Ok(Self {
                pgid: child.id().and_then(|p| i32::try_from(p).ok()),
            })
        }
    }

    /// Take control again of a tree started with `outlive` by an earlier
    /// daemon, whose first process is `pid`.
    pub fn reattach(pid: u32) -> io::Result<Self> {
        #[cfg(windows)]
        {
            // The old job's name went away with the old daemon's handle (a
            // process in a job holds none), so make the job again and put
            // the process in it; jobs nest since Windows 8. Its children from
            // before stay only in the old job, but they end with it.
            let job = windows::Job::create(Some(&job_name(pid)), false)?;
            job.assign_pid(pid)?;
            Ok(Self { job })
        }
        #[cfg(unix)]
        {
            let pgid = i32::try_from(pid).map_err(io::Error::other)?;
            Ok(Self { pgid: Some(pgid) })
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

    /// CPU time and memory of every process in the group. `Unsupported`
    /// where the platform has no cheap way to read them (macOS for now).
    pub fn usage(&self) -> io::Result<Usage> {
        #[cfg(windows)]
        {
            self.job.usage()
        }
        #[cfg(target_os = "linux")]
        {
            match self.pgid {
                Some(pgid) => unix::group_usage(pgid),
                None => Ok(Usage::default()),
            }
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
    }
}

/// Whether services can outlive the daemon here: only where a process
/// that is not our child can be watched without polling (Windows, Linux).
pub const OUTLIVE_SUPPORTED: bool = cfg!(any(windows, target_os = "linux"));

/// Name of the job that holds a tree that outlives the daemon.
/// The program file of a running process, when the system tells.
#[cfg(windows)]
pub(crate) fn image_path(pid: u32) -> Option<std::path::PathBuf> {
    windows::image_path(pid)
}

#[cfg(windows)]
fn job_name(pid: u32) -> String {
    format!("Local\\javal-env-service-{pid}")
}

/// A token that tells this run of process `pid` apart from a later
/// process that reuses the id: its start time. `None` when no process
/// `pid` runs `program`.
pub fn identity(pid: u32, program: &std::path::Path) -> Option<u64> {
    #[cfg(windows)]
    {
        windows::identity(pid, program)
    }
    #[cfg(target_os = "linux")]
    {
        let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        let want = std::fs::canonicalize(program).unwrap_or_else(|_| program.to_path_buf());
        if exe != want {
            return None;
        }
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        proc_start_time(&stat)
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // Not needed there; see OUTLIVE_SUPPORTED.
        let _ = (pid, program);
        None
    }
}

/// Field 22 of `/proc/<pid>/stat`: start time in clock ticks after boot.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn proc_start_time(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// Waits for a process that is not (or no longer) our child to exit,
/// without polling where the OS can tell us (Windows, Linux).
#[derive(Debug)]
pub struct ExitWatch {
    #[cfg(windows)]
    inner: windows::ExitWait,
    #[cfg(target_os = "linux")]
    pidfd: tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>,
}

/// Start watching `pid` for its exit.
pub fn watch_exit(pid: u32) -> io::Result<ExitWatch> {
    #[cfg(windows)]
    {
        Ok(ExitWatch {
            inner: windows::ExitWait::new(pid)?,
        })
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::{FromRawFd, OwnedFd};
        let pid = libc::pid_t::try_from(pid).map_err(io::Error::other)?;
        // SAFETY: pidfd_open(2) takes a pid and flags and returns a new
        // file descriptor or -1; nothing else is touched.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = i32::try_from(fd).map_err(io::Error::other)?;
        // SAFETY: `fd` was just returned by pidfd_open and is owned only here.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: `owned` is an open descriptor that the AsyncFd owns, so it
        // stays open and the same file until the AsyncFd is dropped.
        let pidfd = unsafe {
            tokio::io::unix::AsyncFd::register_with_interest(owned, tokio::io::Interest::READABLE)?
        };
        Ok(ExitWatch { pidfd })
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        // No pidfd here; see OUTLIVE_SUPPORTED.
        let _ = pid;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

impl ExitWatch {
    /// Resolves once the process has exited.
    pub async fn wait(&mut self) {
        #[cfg(windows)]
        {
            self.inner.wait().await;
        }
        #[cfg(target_os = "linux")]
        {
            // A pidfd turns readable when the process ends; it stays so.
            if let Ok(mut guard) = self.pidfd.readable().await {
                guard.retain_ready();
            }
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            // Never built there (watch_exit is Unsupported).
            std::future::pending::<()>().await;
        }
    }
}

/// What a process group has used.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Usage {
    /// User plus kernel time. On Windows this includes processes of the
    /// job that already exited (so it only grows); on Linux only the live
    /// ones, listed in `per_process`.
    pub cpu: std::time::Duration,
    /// Resident memory (working set on Windows).
    pub memory: u64,
    pub processes: u32,
    /// CPU time per live process id, where `cpu` alone can drop when a
    /// process exits (Linux). Empty on Windows.
    pub per_process: Vec<(u32, std::time::Duration)>,
}

/// The fields of `/proc/<pid>/stat` the sampler needs: process group,
/// CPU ticks (user + system) and resident pages.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_proc_stat(stat: &str) -> Option<(i32, u64, u64)> {
    // The command name (field 2) may hold spaces and parentheses, so
    // count fields from the last `)`.
    let rest = &stat[stat.rfind(')')? + 1..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    // f[0] is field 3 (state): pgrp = 5, utime = 14, stime = 15, rss = 24.
    let pgrp = f.get(2)?.parse().ok()?;
    let utime: u64 = f.get(11)?.parse().ok()?;
    let stime: u64 = f.get(12)?.parse().ok()?;
    let rss: i64 = f.get(21)?.parse().ok()?;
    Some((pgrp, utime + stime, u64::try_from(rss).unwrap_or(0)))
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

    /// Sum the live processes of group `pgid` from `/proc`.
    #[cfg(target_os = "linux")]
    pub fn group_usage(pgid: i32) -> std::io::Result<super::Usage> {
        // SAFETY: sysconf only reads a configuration value.
        let (ticks, page) = unsafe {
            (
                libc::sysconf(libc::_SC_CLK_TCK),
                libc::sysconf(libc::_SC_PAGESIZE),
            )
        };
        let ticks = u64::try_from(ticks).ok().filter(|t| *t > 0).unwrap_or(100);
        let page = u64::try_from(page).ok().filter(|p| *p > 0).unwrap_or(4096);
        let mut u = super::Usage::default();
        let mut cpu_ticks = 0u64;
        let to_time = |t: u64| std::time::Duration::from_millis(t * 1000 / ticks);
        for entry in std::fs::read_dir("/proc")?.flatten() {
            let name = entry.file_name();
            if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            // Processes may exit between listing and reading.
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            if let Some((group, cpu, rss)) = super::parse_proc_stat(&stat)
                && group == pgid
            {
                if let Ok(pid) = name.to_string_lossy().parse::<u32>() {
                    u.per_process.push((pid, to_time(cpu)));
                }
                cpu_ticks += cpu;
                u.memory += rss * page;
                u.processes += 1;
            }
        }
        u.cpu = to_time(cpu_ticks);
        Ok(u)
    }
}

#[cfg(windows)]
mod windows {
    use std::io;
    use std::os::windows::io::RawHandle;
    use std::path::PathBuf;
    use std::ptr;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::{
        EVENT_MODIFY_STATE, OpenEventW, OpenThread, ResumeThread, SetEvent, THREAD_SUSPEND_RESUME,
    };

    /// Set a named event another process waits on (MariaDB and MySQL shut
    /// down cleanly when `MySQLShutdown<pid>` is set).
    pub fn set_event(name: &str) -> io::Result<()> {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is NUL-terminated and outlives the call; the handle
        // is checked, used once and closed.
        unsafe {
            let event = OpenEventW(EVENT_MODIFY_STATE, 0, wide.as_ptr());
            if event.is_null() {
                return Err(io::Error::last_os_error());
            }
            let ok = SetEvent(event);
            CloseHandle(event);
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// Resume every thread of a process created with CREATE_SUSPENDED (it
    /// has exactly one).
    pub fn resume(pid: u32) -> io::Result<()> {
        // SAFETY: plain call; the returned handle is checked and closed below.
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: zeroed is valid for this plain C struct; dwSize is set as
        // the API requires.
        let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
        entry.dwSize = u32::try_from(std::mem::size_of::<THREADENTRY32>()).unwrap_or(0);
        let mut resumed = 0;
        // SAFETY: `snap` is a valid snapshot and `entry` outlives the calls.
        let mut more = unsafe { Thread32First(snap, &mut entry) } != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                // SAFETY: the thread id comes from the snapshot; the handle
                // is checked, used once and closed.
                unsafe {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if !thread.is_null() {
                        if ResumeThread(thread) != u32::MAX {
                            resumed += 1;
                        }
                        CloseHandle(thread);
                    }
                }
            }
            // SAFETY: as for Thread32First.
            more = unsafe { Thread32Next(snap, &mut entry) } != 0;
        }
        // SAFETY: `snap` came from CreateToolhelp32Snapshot and is closed once.
        unsafe {
            CloseHandle(snap);
        }
        if resumed == 0 {
            return Err(io::Error::other(format!("could not resume process {pid}")));
        }
        Ok(())
    }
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

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    impl Job {
        /// An anonymous job that ends its tree when the daemon lets go.
        pub fn new() -> io::Result<Self> {
            Self::create(None, true)
        }

        /// A job, named so a later daemon can open it, and ending its tree
        /// on close only with `kill_on_close`.
        pub fn create(name: Option<&str>, kill_on_close: bool) -> io::Result<Self> {
            let name = name.map(wide);
            let name_ptr = name.as_ref().map_or(ptr::null(), |n| n.as_ptr());
            // SAFETY: null attributes give default security (current user);
            // the name is NUL-terminated and outlives the call; the handle
            // is checked before use.
            let handle = unsafe { CreateJobObjectW(ptr::null(), name_ptr) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Self(handle);
            if !kill_on_close {
                return Ok(job);
            }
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

        /// Put a running process (not our child) into the job.
        pub fn assign_pid(&self, pid: u32) -> io::Result<()> {
            use windows_sys::Win32::System::Threading::{
                OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
            };
            // SAFETY: plain values; the handle is checked, used once and closed.
            unsafe {
                let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
                if process.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let ok = AssignProcessToJobObject(self.0, process);
                let err = io::Error::last_os_error();
                CloseHandle(process);
                if ok == 0 {
                    return Err(err);
                }
            }
            Ok(())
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

    impl Job {
        pub fn usage(&self) -> io::Result<super::Usage> {
            use windows_sys::Win32::Foundation::ERROR_MORE_DATA;
            use windows_sys::Win32::System::JobObjects::{
                JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
                JobObjectBasicProcessIdList, QueryInformationJobObject,
            };
            use windows_sys::Win32::System::ProcessStatus::{
                K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
            };
            use windows_sys::Win32::System::Threading::{
                OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            };

            /// Same layout as JOBOBJECT_BASIC_PROCESS_ID_LIST, with room
            /// for more ids than the one-element array of the header.
            #[repr(C)]
            struct PidList {
                assigned: u32,
                listed: u32,
                ids: [usize; 256],
            }

            // SAFETY: a plain C struct of integers; all zeros is valid.
            let mut acct: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: the buffer is a properly sized, writable
            // JOBOBJECT_BASIC_ACCOUNTING_INFORMATION and the handle is open.
            let ok = unsafe {
                QueryInformationJobObject(
                    self.0,
                    JobObjectBasicAccountingInformation,
                    (&raw mut acct).cast(),
                    u32::try_from(std::mem::size_of_val(&acct)).unwrap_or(u32::MAX),
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            // Both times count 100 ns units.
            let hundred_ns = u64::try_from(acct.TotalUserTime).unwrap_or(0)
                + u64::try_from(acct.TotalKernelTime).unwrap_or(0);
            let mut u = super::Usage {
                cpu: std::time::Duration::from_nanos(hundred_ns.saturating_mul(100)),
                memory: 0,
                processes: acct.ActiveProcesses,
                per_process: Vec::new(),
            };

            let mut list = PidList {
                assigned: 0,
                listed: 0,
                ids: [0; 256],
            };
            // SAFETY: `PidList` matches JOBOBJECT_BASIC_PROCESS_ID_LIST
            // (two u32 counts, then ULONG_PTR ids) and its size is passed,
            // so Windows writes at most that many ids.
            let ok = unsafe {
                QueryInformationJobObject(
                    self.0,
                    JobObjectBasicProcessIdList,
                    (&raw mut list).cast(),
                    u32::try_from(std::mem::size_of::<PidList>()).unwrap_or(u32::MAX),
                    ptr::null_mut(),
                )
            };
            // More than 256 processes: the list holds the first 256.
            if ok == 0 && io::Error::last_os_error().raw_os_error() != Some(ERROR_MORE_DATA as i32)
            {
                return Err(io::Error::last_os_error());
            }
            let listed = usize::try_from(list.listed)
                .unwrap_or(0)
                .min(list.ids.len());
            for &pid in &list.ids[..listed] {
                let Ok(pid) = u32::try_from(pid) else {
                    continue;
                };
                // SAFETY: OpenProcess takes plain values; a null result is
                // handled. The handle is closed below.
                let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
                if process.is_null() {
                    continue;
                }
                // SAFETY: a plain C struct of integers; all zeros is valid.
                let mut pmc: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
                let size = u32::try_from(std::mem::size_of_val(&pmc)).unwrap_or(u32::MAX);
                pmc.cb = size;
                // SAFETY: `pmc` is a writable PROCESS_MEMORY_COUNTERS of
                // `size` bytes and `process` is an open handle, closed once.
                unsafe {
                    if K32GetProcessMemoryInfo(process, &raw mut pmc, size) != 0 {
                        u.memory += pmc.WorkingSetSize as u64;
                    }
                    CloseHandle(process);
                }
            }
            Ok(u)
        }
    }

    /// Whether an open process has not exited yet.
    ///
    /// # Safety
    /// `process` must be an open handle with query access.
    unsafe fn still_active(process: HANDLE) -> bool {
        use windows_sys::Win32::Foundation::STILL_ACTIVE;
        use windows_sys::Win32::System::Threading::GetExitCodeProcess;
        let mut code = 0u32;
        // SAFETY: the caller passes an open handle; `code` is writable.
        unsafe { GetExitCodeProcess(process, &raw mut code) != 0 && code == STILL_ACTIVE as u32 }
    }

    /// The program file of an open process.
    ///
    /// # Safety
    /// `process` must be an open handle with query access.
    unsafe fn image_of(process: HANDLE) -> Option<PathBuf> {
        use windows_sys::Win32::System::Threading::{
            PROCESS_NAME_WIN32, QueryFullProcessImageNameW,
        };
        let mut buf = vec![0u16; 32768];
        let mut len = u32::try_from(buf.len()).ok()?;
        // SAFETY: the caller passes an open handle; `buf` has `len` writable
        // u16s.
        let named = unsafe {
            QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &raw mut len)
                != 0
        };
        let name = buf.get(..usize::try_from(len).ok()?)?;
        named.then(|| String::from_utf16_lossy(name).into())
    }

    /// The program file of process `pid`.
    pub fn image_path(pid: u32) -> Option<PathBuf> {
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        // SAFETY: plain values; a null handle is handled, and an open one is
        // used and closed once.
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() {
                return None;
            }
            let image = image_of(process);
            CloseHandle(process);
            image
        }
    }

    /// Creation time of process `pid` (100 ns units) if it runs `program`.
    pub fn identity(pid: u32, program: &std::path::Path) -> Option<u64> {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        // SAFETY: plain values; a null handle is handled and the handle is
        // closed below.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return None;
        }
        // SAFETY: four writable FILETIMEs (all-zero is valid); `process` is
        // open and closed once.
        let (image, timed, created) = unsafe {
            let image = image_of(process);
            let mut t: [FILETIME; 4] = std::mem::zeroed();
            let [c, e, k, u] = &mut t;
            let timed = GetProcessTimes(process, c, e, k, u) != 0;
            // An exited process can still be opened while handles remain.
            let alive = still_active(process);
            CloseHandle(process);
            (image.filter(|_| alive), timed, t[0])
        };
        let image = image.filter(|_| timed)?;
        let same = |a: &std::path::Path, b: &std::path::Path| {
            let canon = |p: &std::path::Path| {
                std::fs::canonicalize(p)
                    .unwrap_or_else(|_| p.to_path_buf())
                    .to_string_lossy()
                    .to_lowercase()
            };
            canon(a) == canon(b)
        };
        if !same(&image, program) {
            return None;
        }
        Some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
    }

    /// Context of a registered wait: the callback takes the sender once.
    type WaitContext = std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>;

    /// Tells, through the thread pool (no thread of ours blocks), when a
    /// process exits.
    #[derive(Debug)]
    pub struct ExitWait {
        process: HANDLE,
        wait: HANDLE,
        context: *mut WaitContext,
        exited: tokio::sync::oneshot::Receiver<()>,
        done: bool,
    }

    // SAFETY: the handles are kernel object references usable from any
    // thread, and the context is a Mutex only touched through it.
    unsafe impl Send for ExitWait {}
    // SAFETY: as above; `&self` methods do not touch the raw pointers.
    unsafe impl Sync for ExitWait {}

    unsafe extern "system" fn on_exit(context: *mut core::ffi::c_void, _timed_out: bool) {
        // SAFETY: `context` is the WaitContext Box that ExitWait keeps alive
        // until UnregisterWaitEx has waited for this callback to finish.
        let ctx = unsafe { &*context.cast::<WaitContext>() };
        if let Some(tx) = ctx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = tx.send(());
        }
    }

    impl ExitWait {
        pub fn new(pid: u32) -> io::Result<Self> {
            use windows_sys::Win32::System::Threading::{
                INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, RegisterWaitForSingleObject,
                WT_EXECUTEONLYONCE,
            };
            // SAFETY: plain values; the handle is checked below.
            let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            if process.is_null() {
                return Err(io::Error::last_os_error());
            }
            let (tx, rx) = tokio::sync::oneshot::channel();
            let context = Box::into_raw(Box::new(std::sync::Mutex::new(Some(tx))));
            let mut wait: HANDLE = ptr::null_mut();
            // SAFETY: `process` is open with SYNCHRONIZE, `context` stays
            // valid until Drop unregisters the wait, `on_exit` matches
            // WAITORTIMERCALLBACK.
            let ok = unsafe {
                RegisterWaitForSingleObject(
                    &raw mut wait,
                    process,
                    Some(on_exit),
                    context.cast_const().cast(),
                    INFINITE,
                    WT_EXECUTEONLYONCE,
                )
            };
            if ok == 0 {
                let e = io::Error::last_os_error();
                // SAFETY: nothing else holds these; each is released once.
                unsafe {
                    drop(Box::from_raw(context));
                    CloseHandle(process);
                }
                return Err(e);
            }
            Ok(Self {
                process,
                wait,
                context,
                exited: rx,
                done: false,
            })
        }

        pub async fn wait(&mut self) {
            if !self.done {
                let _ = (&mut self.exited).await;
                self.done = true;
            }
        }
    }

    impl Drop for ExitWait {
        fn drop(&mut self) {
            use windows_sys::Win32::System::Threading::UnregisterWaitEx;
            // SAFETY: INVALID_HANDLE_VALUE makes UnregisterWaitEx wait until
            // a running callback has finished, so the context can be freed
            // after it; each handle and the Box are released exactly once.
            unsafe {
                UnregisterWaitEx(self.wait, INVALID_HANDLE_VALUE);
                drop(Box::from_raw(self.context));
                CloseHandle(self.process);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_stat_fields() {
        // Field 2 may hold spaces and `)`.
        let line = "4242 (php cgi) x) S 1 4240 4240 0 -1 4194560 100 0 0 0 \
                    250 50 0 0 20 0 1 0 12345 104857600 3000 18446744073709551615";
        assert_eq!(parse_proc_stat(line), Some((4240, 300, 3000)));
        assert_eq!(parse_proc_stat("garbage"), None);
        assert_eq!(parse_proc_stat("1 (x) S 1"), None);
    }

    #[test]
    fn proc_start_time_field() {
        let line = "4242 (php cgi) x) S 1 4240 4240 0 -1 4194560 100 0 0 0 \
                    250 50 0 0 20 0 1 0 12345 104857600 3000 18446744073709551615";
        assert_eq!(proc_start_time(line), Some(12345));
        assert_eq!(proc_start_time("1 (x) S"), None);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn identity_and_exit_watch_of_a_process() {
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        prepare_service(&mut cmd);
        let mut child = cmd.spawn().expect("spawn sleep");
        let pid = child.id().expect("pid");
        let exe = std::fs::read_link(format!("/proc/{pid}/exe")).expect("exe");
        let id = identity(pid, &exe).expect("identity of a live process");
        assert_eq!(identity(pid, &exe), Some(id), "stable");
        assert_eq!(
            identity(pid, std::path::Path::new("/bin/false")),
            None,
            "other program"
        );

        let mut watch = watch_exit(pid).expect("watch");
        let waiting = tokio::time::timeout(std::time::Duration::from_millis(200), watch.wait());
        assert!(waiting.await.is_err(), "still running");
        let _ = child.start_kill();
        let _ = child.wait().await;
        tokio::time::timeout(std::time::Duration::from_secs(5), watch.wait())
            .await
            .expect("exit seen");
        assert_eq!(identity(pid, &exe), None, "gone");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_group_usage_counts_the_group() {
        let mut cmd = Command::new("sleep");
        cmd.arg("5");
        prepare_service(&mut cmd);
        let child = cmd.spawn().expect("spawn sleep");
        let group = Group::adopt(&child, false).expect("adopt");
        let u = group.usage().expect("usage");
        assert_eq!(u.processes, 1);
        assert_eq!(u.per_process.len(), 1);
        assert!(u.memory > 0, "{u:?}");
        group.kill();
    }
}
