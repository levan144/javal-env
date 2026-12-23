//! Finding and starting the daemon, for clients (CLI, desktop app).

use std::ffi::OsStr;
use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::ipc::{Client, Endpoint, IpcError, connect};
use crate::paths::Paths;
use crate::rpc::ServiceInfo;
use crate::site::SERVERS;

/// A connection to the daemon on this platform.
#[cfg(unix)]
pub type DaemonClient = Client<tokio::net::UnixStream>;
/// A connection to the daemon on this platform.
#[cfg(windows)]
pub type DaemonClient = Client<tokio::net::windows::named_pipe::NamedPipeClient>;

/// How long a freshly started daemon gets to accept connections.
pub const START_TIMEOUT: Duration = Duration::from_secs(10);

/// `javal-envd` in the folder of the running executable (the CLI, the
/// app and the daemon ship side by side).
pub fn daemon_next_to_current_exe() -> io::Result<PathBuf> {
    let me = std::env::current_exe()?;
    let name = format!("javal-envd{}", std::env::consts::EXE_SUFFIX);
    let candidate = me.with_file_name(&name);
    if candidate.is_file() {
        Ok(candidate)
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{name} not found next to {}", me.display()),
        ))
    }
}

/// Start the daemon for `endpoint`, detached from the caller: it keeps
/// running after the caller exits and holds none of its handles.
pub fn spawn_daemon(exe: &Path, endpoint: &Endpoint) -> io::Result<()> {
    let args = ["--endpoint".as_ref(), endpoint.as_str().as_ref()];
    spawn_detached(exe, &args, None, Console::Hidden)
}

/// The console a detached program gets on Windows; Unix has no difference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Console {
    /// None, and no window: a background program.
    Hidden,
    /// Up to the program: one with windows of its own.
    None,
    /// A new console window.
    New,
}

/// Start `exe` in `cwd` (the caller's if none) without a shell. It outlives
/// the caller and holds none of its handles.
pub(crate) fn spawn_detached(
    exe: &Path,
    args: &[&OsStr],
    cwd: Option<&Path>,
    console: Console,
) -> io::Result<()> {
    #[cfg(windows)]
    {
        detached::spawn(exe, args, cwd, console)
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let _ = console;
        let mut cmd = std::process::Command::new(exe);
        cmd.args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0);
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        let mut child = cmd.spawn()?;
        // Reap it when it exits, so a long-running caller (the app) leaves
        // no zombie behind. The thread only waits.
        std::thread::Builder::new()
            .name("javal-env-reaper".into())
            .spawn(move || {
                let _ = child.wait();
            })?;
        Ok(())
    }
}

/// Connect to the daemon, starting `exe` first if none is running.
pub async fn connect_or_start(endpoint: &Endpoint, exe: &Path) -> Result<DaemonClient, IpcError> {
    match connect(endpoint).await {
        Ok(c) => return Ok(c),
        Err(IpcError::NotRunning(_)) => {}
        Err(e) => return Err(e),
    }
    spawn_daemon(exe, endpoint)?;
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        match connect(endpoint).await {
            Ok(c) => return Ok(c),
            Err(IpcError::NotRunning(_)) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Take the data folder for a daemon. One that is still stopping its
/// services goes first, so a database is never started next to its old self.
/// The system gives the folder back when the holder is gone, however it ended.
pub async fn hold_data(paths: &Paths) -> io::Result<File> {
    let file = File::create(paths.daemon_lock())?;
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => tokio::time::sleep(LOCK_RETRY).await,
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
    std::fs::write(paths.daemon_pid(), std::process::id().to_string())?;
    Ok(file)
}

/// Wait until the daemon `pid`, which was asked to shut down, has stopped
/// its services: the data folder is free, or another daemon has it.
pub async fn wait_stopped(paths: &Paths, pid: u32) -> io::Result<()> {
    let file = match File::open(paths.daemon_lock()) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    loop {
        match file.try_lock_shared() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(e),
        }
        let holder = std::fs::read_to_string(paths.daemon_pid()).ok();
        if holder.is_some_and(|h| h.parse().is_ok_and(|h: u32| h != pid)) {
            return Ok(());
        }
        tokio::time::sleep(LOCK_RETRY).await;
    }
}

/// What ran and has to be started after the daemon was replaced: databases,
/// then web servers, then the PHP pools (`php-8.4`) those did not bring.
pub fn to_start_again(services: &[ServiceInfo]) -> Vec<String> {
    let mut names: Vec<String> = services
        .iter()
        .filter(|s| matches!(s.status.as_str(), "running" | "restarting"))
        .map(|s| s.name.clone())
        .collect();
    names.sort_by_key(|n| (n.starts_with("php-"), SERVERS.contains(&n.as_str())));
    names
}

/// Run the installer `setup` over this Javal Env. It shows its progress and
/// asks nothing, stops what runs and opens the app when it is done.
pub fn run_installer(setup: &Path) -> io::Result<()> {
    let args = ["/P".as_ref(), "/R".as_ref(), "/UPDATE".as_ref()];
    spawn_detached(setup, &args, None, Console::None)
}

const LOCK_RETRY: Duration = Duration::from_millis(50);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_ran_is_started_again_databases_first() {
        let s = |name: &str, status: &str| -> ServiceInfo {
            serde_json::from_value(serde_json::json!({
                "name": name, "module": "m", "module_enabled": true,
                "status": status, "ports": [], "log": "",
            }))
            .expect("service")
        };
        let list = [
            s("nginx", "running"),
            s("apache", "stopped"),
            s("mariadb", "running"),
            s("mailpit", "sleeping"),
            s("php-8.4", "running"),
            s("redis", "restarting"),
        ];
        assert_eq!(
            to_start_again(&list),
            ["mariadb", "redis", "nginx", "php-8.4"]
        );
    }

    const ASK: &str = "please-write";
    const DONE: &str = "written";

    /// The program the test below starts: this test binary, running only
    /// this test. In any other run the folder holds no request.
    #[test]
    fn detached_child() {
        if Path::new(ASK).exists() {
            std::fs::write(DONE, "").expect("write in the folder");
        }
    }

    fn odd_folder(parent: &Path) -> PathBuf {
        let cwd = parent.join("with space; and $more");
        std::fs::create_dir(&cwd).expect("folder");
        cwd
    }

    fn wait_for(file: &Path) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !file.exists() {
            assert!(
                Instant::now() < deadline,
                "{} was not written",
                file.display()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        // Windows cannot delete the folder while the program still runs there.
        #[cfg(windows)]
        std::thread::sleep(Duration::from_secs(1));
    }

    #[test]
    fn detached_programs_start_in_the_folder() {
        let dir = tempfile::tempdir().expect("tmp");
        let cwd = odd_folder(dir.path());
        std::fs::write(cwd.join(ASK), "").expect("request");
        let me = std::env::current_exe().expect("test binary");
        let args = ["--exact".as_ref(), "launch::tests::detached_child".as_ref()];
        spawn_detached(&me, &args, Some(&cwd), Console::Hidden).expect("start");
        wait_for(&cwd.join(DONE));
    }

    /// The terminal where Windows Terminal is missing. Started
    /// without a console, PowerShell did not run its command on CI.
    #[cfg(windows)]
    #[test]
    fn powershell_starts_in_a_new_console_in_the_folder() {
        let dir = tempfile::tempdir().expect("tmp");
        let cwd = odd_folder(dir.path());
        let exe = PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot"))
            .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        let args = [
            "-NoLogo".as_ref(),
            "-NoProfile".as_ref(),
            "-Command".as_ref(),
            "New-Item written".as_ref(),
        ];
        spawn_detached(&exe, &args, Some(&cwd), Console::New).expect("start");
        wait_for(&cwd.join(DONE));
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod detached {
    //! Start a program without inheriting any handle. `std::process`
    //! passes every inheritable handle to the child, including the pipe a
    //! caller reads our output from (`jve ... | findstr`, a script, an IDE
    //! task); the long-lived daemon would hold it open and the caller would
    //! wait forever.

    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use super::Console;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        CREATE_NEW_CONSOLE, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CreateProcessW,
        DETACHED_PROCESS, PROCESS_INFORMATION, STARTUPINFOW,
    };

    const BACKSLASH: u16 = b'\\' as u16;
    const QUOTE: u16 = b'"' as u16;

    /// Quote one argument the way `CommandLineToArgvW` reads it back. Works
    /// on UTF-16, so a path that is not valid Unicode survives.
    fn quote(arg: &OsStr, out: &mut Vec<u16>) {
        out.push(QUOTE);
        let mut backslashes = 0;
        for c in arg.encode_wide() {
            match c {
                BACKSLASH => backslashes += 1,
                QUOTE => {
                    out.extend(std::iter::repeat_n(BACKSLASH, backslashes * 2 + 1));
                    out.push(QUOTE);
                    backslashes = 0;
                }
                _ => {
                    out.extend(std::iter::repeat_n(BACKSLASH, backslashes));
                    backslashes = 0;
                    out.push(c);
                }
            }
        }
        out.extend(std::iter::repeat_n(BACKSLASH, backslashes * 2));
        out.push(QUOTE);
    }

    fn is_plain(arg: &OsStr) -> bool {
        let special = |c: u16| c == QUOTE || c == u16::from(b' ') || c == u16::from(b'\t');
        !arg.is_empty() && !arg.encode_wide().any(special)
    }

    /// NUL-terminated copy; refuses a NUL inside, which would cut it short.
    fn wide(s: &OsStr) -> std::io::Result<Vec<u16>> {
        let mut w: Vec<u16> = s.encode_wide().collect();
        if w.contains(&0) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        w.push(0);
        Ok(w)
    }

    pub fn spawn(
        exe: &Path,
        args: &[&OsStr],
        cwd: Option<&Path>,
        console: Console,
    ) -> std::io::Result<()> {
        let app = wide(exe.as_os_str())?;
        let cwd = cwd.map(|c| wide(c.as_os_str())).transpose()?;
        let mut line = Vec::new();
        quote(exe.as_os_str(), &mut line);
        for a in args {
            line.push(u16::from(b' '));
            // Installers look for `/P`, not `"/P"`.
            if is_plain(a) {
                line.extend(a.encode_wide());
            } else {
                quote(a, &mut line);
            }
        }
        if line.contains(&0) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        line.push(0);
        let flags = CREATE_NEW_PROCESS_GROUP
            | match console {
                Console::Hidden => DETACHED_PROCESS | CREATE_NO_WINDOW,
                Console::None => 0,
                Console::New => CREATE_NEW_CONSOLE,
            };
        // SAFETY: plain-data structs (all-zero is valid); `app`, `line` and
        // `cwd` are NUL-terminated and outlive the call (`line` must be
        // mutable); both returned handles are closed.
        unsafe {
            let mut si: STARTUPINFOW = std::mem::zeroed();
            si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
            let ok = CreateProcessW(
                app.as_ptr(),
                line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0, // inherit no handles
                flags,
                std::ptr::null(),
                cwd.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                &si,
                &mut pi,
            );
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        fn q(s: &str) -> String {
            let mut out = Vec::new();
            super::quote(s.as_ref(), &mut out);
            String::from_utf16(&out).expect("utf-16")
        }

        #[test]
        fn quoting_round_trips_backslashes_and_quotes() {
            assert_eq!(q(r"C:\Program Files\x.exe"), r#""C:\Program Files\x.exe""#);
            assert_eq!(q(r"\\.\pipe\a"), r#""\\.\pipe\a""#);
            assert_eq!(q(r"dir\"), r#""dir\\""#);
            assert_eq!(q(r#"a"b"#), r#""a\"b""#);
            assert_eq!(q(r#"a\"b"#), r#""a\\\"b""#);
        }

        #[test]
        fn only_plain_arguments_go_without_quotes() {
            assert!(super::is_plain("/P".as_ref()) && super::is_plain(r"C:\x\".as_ref()));
            for special in ["", "a b", "a\tb", "a\"b"] {
                assert!(!super::is_plain(special.as_ref()), "{special}");
            }
        }
    }
}
