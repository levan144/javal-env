//! Finding and starting the daemon, for clients (CLI, desktop app).

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::ipc::{Client, Endpoint, IpcError, connect};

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
    #[cfg(windows)]
    {
        detached::spawn(exe, &["--endpoint", endpoint.as_str()])
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--endpoint")
            .arg(endpoint.as_str())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0);
        let mut child = cmd.spawn()?;
        // Reap it when it exits, so a long-running caller (the app) leaves
        // no zombie behind. The thread only waits.
        std::thread::Builder::new()
            .name("javal-envd-reaper".into())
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

#[cfg(windows)]
#[allow(unsafe_code)]
mod detached {
    //! Start the daemon without inheriting any handle. `std::process`
    //! passes every inheritable handle to the child, including the pipe a
    //! caller reads our output from (`jve ... | findstr`, a script, an IDE
    //! task); the long-lived daemon would hold it open and the caller would
    //! wait forever.

    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CreateProcessW, DETACHED_PROCESS,
        PROCESS_INFORMATION, STARTUPINFOW,
    };

    /// Quote one argument the way `CommandLineToArgvW` reads it back.
    fn quote(arg: &str, out: &mut String) {
        out.push('"');
        let mut backslashes = 0;
        for c in arg.chars() {
            match c {
                '\\' => backslashes += 1,
                '"' => {
                    out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                    out.push('"');
                    backslashes = 0;
                    continue;
                }
                _ => {}
            }
            if c != '\\' {
                out.extend(std::iter::repeat_n('\\', backslashes));
                backslashes = 0;
                out.push(c);
            }
        }
        out.extend(std::iter::repeat_n('\\', backslashes * 2));
        out.push('"');
    }

    pub fn spawn(exe: &Path, args: &[&str]) -> std::io::Result<()> {
        let app: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut line = String::new();
        quote(&exe.to_string_lossy(), &mut line);
        for a in args {
            line.push(' ');
            quote(a, &mut line);
        }
        let mut line: Vec<u16> = line.encode_utf16().chain(Some(0)).collect();
        // SAFETY: plain-data structs (all-zero is valid); `app` and `line`
        // are NUL-terminated and outlive the call (`line` must be mutable);
        // both returned handles are closed.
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
                DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW,
                std::ptr::null(),
                std::ptr::null(),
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
            let mut out = String::new();
            super::quote(s, &mut out);
            out
        }

        #[test]
        fn quoting_round_trips_backslashes_and_quotes() {
            assert_eq!(q(r"C:\Program Files\x.exe"), r#""C:\Program Files\x.exe""#);
            assert_eq!(q(r"\\.\pipe\a"), r#""\\.\pipe\a""#);
            assert_eq!(q(r"dir\"), r#""dir\\""#);
            assert_eq!(q(r#"a"b"#), r#""a\"b""#);
            assert_eq!(q(r#"a\"b"#), r#""a\\\"b""#);
        }
    }
}
