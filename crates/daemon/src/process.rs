//! OS process control for supervised services.
//!
//! - Windows: every service runs in its own Job Object with
//!   `KILL_ON_JOB_CLOSE`, so stopping the service (or the daemon dying)
//!   ends the whole process tree, including Nginx workers and php-cgi
//!   children. The process starts suspended and is resumed only after it
//!   is in the job, so no child can escape. No console window is shown.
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
    /// failure it is resumed anyway so it can be killed normally.
    pub fn adopt(child: &Child) -> io::Result<Self> {
        #[cfg(windows)]
        {
            let pid = child.id().unwrap_or_default();
            let joined = windows::Job::new().and_then(|job| {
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

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_group_usage_counts_the_group() {
        let mut cmd = Command::new("sleep");
        cmd.arg("5");
        prepare_service(&mut cmd);
        let child = cmd.spawn().expect("spawn sleep");
        let group = Group::adopt(&child).expect("adopt");
        let u = group.usage().expect("usage");
        assert_eq!(u.processes, 1);
        assert_eq!(u.per_process.len(), 1);
        assert!(u.memory > 0, "{u:?}");
        group.kill();
    }
}
