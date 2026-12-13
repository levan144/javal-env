//! `javal-env-helper`: the Windows service that maps site names in the
//! hosts file.
//!
//! - `javal-env-helper install` (as administrator): copy this program to
//!   `%ProgramFiles%\Javal\Env\helper\`, where only administrators can
//!   change it, register it as the `JavalEnvHelper` service and start it.
//!   Installing again upgrades in place.
//! - `javal-env-helper uninstall` (as administrator): stop and remove the
//!   service and every Javal Env block in the hosts file.
//! - `javal-env-helper run`: the service entry point (started by Windows).
//!
//! `--report <file>` after install/uninstall writes the error there too:
//! the daemon starts us elevated with a hidden console, so stderr is lost.

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    windows::main()
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("javal-env-helper is Windows only; elsewhere add site names to /etc/hosts yourself");
    std::process::ExitCode::FAILURE
}

#[cfg(windows)]
mod windows {
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::process::ExitCode;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use anyhow::{Context, bail};
    use javal_env_core::ipc::{self, Endpoint, HELPER_PIPE, Listener, read_message, write_message};
    use javal_env_core::rpc::{Request, Response, RpcError, code};
    use javal_env_helper::{
        SERVICE_DESCRIPTION, SERVICE_DISPLAY_NAME, SERVICE_NAME, handle, hosts_path, remove_all,
    };
    use tokio::io::BufReader;
    use tokio::sync::watch;
    use windows_service::service::{
        ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode,
        ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
    use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
    use windows_service::{define_windows_service, service_dispatcher};

    pub fn main() -> ExitCode {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let report = match args.get(1..) {
            Some([flag, file]) if flag == "--report" => Some(PathBuf::from(file)),
            Some([]) | None => None,
            Some(_) => return usage(),
        };
        let result = match args.first().map(String::as_str) {
            Some("run") if report.is_none() => {
                service_dispatcher::start(SERVICE_NAME, ffi_service_main)
                    .context("this command is started by Windows, not by hand")
            }
            Some("install") => install(),
            Some("uninstall") => uninstall(),
            _ => return usage(),
        };
        match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                let message = format!("{e:#}");
                eprintln!("error: {message}");
                if let Some(report) = report {
                    write_report(&report, &message);
                }
                ExitCode::FAILURE
            }
        }
    }

    fn usage() -> ExitCode {
        eprintln!("usage: javal-env-helper install | uninstall [--report <file>]");
        ExitCode::from(2)
    }

    /// Overwrite the daemon's report file. It must already exist: we run
    /// elevated and never create files where the user points us. The user
    /// can change that folder, so the file is written only if it is a plain
    /// file reached at exactly that path (no link or junction on the way).
    fn write_report(path: &std::path::Path, message: &str) {
        use std::io::Write;
        if let Some(mut f) = files::open_plain_file(path)
            && f.set_len(0).is_ok()
        {
            let _ = f.write_all(message.as_bytes());
        }
    }

    /// Where the service binary lives: a folder only administrators can
    /// write, so a normal process cannot swap the program that runs as SYSTEM.
    /// Asked from Windows, not from `%ProgramFiles%`, which a user can override.
    fn install_dir() -> anyhow::Result<PathBuf> {
        Ok(folders::program_files()?
            .join("Javal")
            .join("Env")
            .join("helper"))
    }

    fn hosts() -> anyhow::Result<PathBuf> {
        Ok(hosts_path(&folders::system()?))
    }

    #[allow(unsafe_code)]
    mod files {
        //! Files the elevated installer touches in places the user controls.

        use std::fs::{File, OpenOptions};
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use std::path::Path;

        use anyhow::{Context, bail};
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, GetFileInformationByHandle,
            GetFinalPathNameByHandleW, VOLUME_NAME_DOS, VOLUME_NAME_NT,
        };
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows_sys::Win32::System::ProcessStatus::K32GetMappedFileNameW;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        const MAX: usize = 4096;

        /// Where `f` really is, with links resolved.
        fn final_path(f: &File, flags: u32) -> Option<String> {
            let mut buf = vec![0u16; MAX];
            // SAFETY: the handle is open for the life of `f`; the buffer and
            // its length match; the result is the length written (0 on
            // failure, larger than the buffer if it is too small).
            let n = unsafe {
                GetFinalPathNameByHandleW(
                    f.as_raw_handle() as HANDLE,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    flags,
                )
            } as usize;
            (n > 0 && n < buf.len()).then(|| String::from_utf16_lossy(&buf[..n]))
        }

        /// The file this process was started from, as Windows mapped it
        /// (`\Device\HarddiskVolumeN\...`). It follows renames.
        fn image_path() -> Option<String> {
            let mut buf = vec![0u16; MAX];
            // SAFETY: a null name gives this program's own module, valid for
            // the life of the process; the buffer and its length match.
            let n = unsafe {
                let base = GetModuleHandleW(std::ptr::null());
                if base.is_null() {
                    return None;
                }
                K32GetMappedFileNameW(
                    GetCurrentProcess(),
                    base as *const core::ffi::c_void,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                )
            } as usize;
            (n > 0 && n < buf.len()).then(|| String::from_utf16_lossy(&buf[..n]))
        }

        /// `path` opened for reading, held so it cannot be renamed, deleted
        /// or changed, and checked to be the file this process runs from.
        pub fn open_own_image(path: &Path) -> anyhow::Result<File> {
            let f = OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(path)
                .with_context(|| format!("opening {}", path.display()))?;
            match (final_path(&f, VOLUME_NAME_NT), image_path()) {
                (Some(a), Some(b)) if a.eq_ignore_ascii_case(&b) => Ok(f),
                _ => bail!(
                    "{} is no longer the program that was started; run the install again",
                    path.display()
                ),
            }
        }

        /// `path` opened for writing if it is a plain file with one name,
        /// reached without any link or junction. Never creates or truncates.
        pub fn open_plain_file(path: &Path) -> Option<File> {
            let f = OpenOptions::new()
                .write(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)
                .ok()?;
            // SAFETY: an all-zero struct is valid for this plain C struct.
            let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: the handle is open for the life of `f`; `info` is a
            // valid, writable struct of the right type.
            let ok = unsafe { GetFileInformationByHandle(f.as_raw_handle() as HANDLE, &mut info) };
            if ok == 0
                || info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY)
                    != 0
                || info.nNumberOfLinks != 1
            {
                return None;
            }
            let real = final_path(&f, VOLUME_NAME_DOS)?;
            let real = real.strip_prefix(r"\\?\").unwrap_or(&real);
            let asked = path.to_string_lossy();
            let asked = asked.strip_prefix(r"\\?\").unwrap_or(&asked);
            real.eq_ignore_ascii_case(asked).then_some(f)
        }
    }

    #[allow(unsafe_code)]
    mod folders {
        //! System folders from Windows itself, never from environment
        //! variables (the elevated installer inherits the user's).

        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;
        use std::path::PathBuf;

        use anyhow::bail;
        use windows_sys::Win32::System::Com::CoTaskMemFree;
        use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
        use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath};

        pub fn program_files() -> anyhow::Result<PathBuf> {
            let mut raw: *mut u16 = std::ptr::null_mut();
            // SAFETY: on success Windows returns a NUL-terminated string that
            // we copy and free with CoTaskMemFree, as documented; on failure
            // the pointer must still be freed and may be null.
            unsafe {
                let hr =
                    SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, std::ptr::null_mut(), &mut raw);
                if hr < 0 || raw.is_null() {
                    CoTaskMemFree(raw.cast());
                    bail!("Windows did not return the Program Files folder ({hr:#x})");
                }
                let mut n = 0;
                while *raw.add(n) != 0 {
                    n += 1;
                }
                let path = OsString::from_wide(std::slice::from_raw_parts(raw, n));
                CoTaskMemFree(raw.cast());
                Ok(PathBuf::from(path))
            }
        }

        pub fn system() -> anyhow::Result<PathBuf> {
            let mut buf = [0u16; 512];
            // SAFETY: the buffer and its length match; the return value is the
            // number of characters written (0 on failure, larger if too small).
            let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
            if n == 0 || n >= buf.len() {
                bail!("Windows did not return the system folder");
            }
            Ok(PathBuf::from(OsString::from_wide(&buf[..n])))
        }
    }

    fn manager() -> anyhow::Result<ServiceManager> {
        ServiceManager::local_computer(
            None::<&str>,
            ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
        )
        .context("opening the service manager (run as administrator)")
    }

    /// Stop and delete an existing service, waiting until it is gone.
    fn remove_service(manager: &ServiceManager) -> anyhow::Result<()> {
        let access = ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE;
        let Ok(service) = manager.open_service(SERVICE_NAME, access) else {
            return Ok(());
        };
        if service.query_status()?.current_state != ServiceState::Stopped {
            let _ = service.stop();
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        while service.query_status()?.current_state != ServiceState::Stopped {
            if Instant::now() > deadline {
                bail!("the helper service did not stop within 15 s");
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        service.delete().context("deleting the helper service")?;
        drop(service);
        // Deletion completes once the last handle closes.
        let deadline = Instant::now() + Duration::from_secs(15);
        while manager
            .open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS)
            .is_ok()
        {
            if Instant::now() > deadline {
                bail!("Windows has not finished removing the old helper service; try again");
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(())
    }

    const EXE: &str = "javal-env-helper.exe";
    const OLD_EXE: &str = "javal-env-helper.old.exe";

    /// Put this program into `dir`. A running service keeps its exe
    /// locked, but a locked exe can still be renamed: move it aside, then
    /// move the new copy in. Nothing changes if the copy fails.
    fn place_binary(dir: &std::path::Path) -> anyhow::Result<PathBuf> {
        let target = dir.join(EXE);
        let me = std::env::current_exe().context("finding this program")?;
        if me == target {
            return Ok(target);
        }
        // Copy from the very file this process runs from: the user can
        // rename and replace the program at `me` after approving the prompt.
        let mut source = files::open_own_image(&me)?;
        let staged = dir.join("javal-env-helper.new.exe");
        let _ = std::fs::remove_file(&staged);
        let copied = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)
            .and_then(|mut out| {
                std::io::copy(&mut source, &mut out)?;
                out.sync_all()
            });
        if let Err(e) = copied {
            let _ = std::fs::remove_file(&staged);
            return Err(e).with_context(|| format!("copying the helper to {}", staged.display()));
        }
        drop(source);
        let old = dir.join(OLD_EXE);
        let _ = std::fs::remove_file(&old);
        if target.exists() {
            std::fs::rename(&target, &old).with_context(|| {
                let _ = std::fs::remove_file(&staged);
                format!("moving the old helper {} aside", target.display())
            })?;
        }
        if let Err(e) = std::fs::rename(&staged, &target) {
            // Put the old one back so the existing service still works.
            let _ = std::fs::rename(&old, &target);
            let _ = std::fs::remove_file(&staged);
            return Err(e).with_context(|| format!("placing the helper at {}", target.display()));
        }
        Ok(target)
    }

    fn install() -> anyhow::Result<()> {
        let manager = manager()?;
        let dir = install_dir()?;
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let target = place_binary(&dir)?;
        remove_service(&manager)?;
        let info = ServiceInfo {
            name: OsString::from(SERVICE_NAME),
            display_name: OsString::from(SERVICE_DISPLAY_NAME),
            service_type: ServiceType::OWN_PROCESS,
            start_type: ServiceStartType::AutoStart,
            error_control: ServiceErrorControl::Normal,
            executable_path: target,
            launch_arguments: vec![OsString::from("run")],
            dependencies: vec![],
            account_name: None, // LocalSystem: needed to write the hosts file
            account_password: None,
        };
        let service = manager
            .create_service(
                &info,
                ServiceAccess::START | ServiceAccess::CHANGE_CONFIG | ServiceAccess::QUERY_STATUS,
            )
            .context("creating the helper service")?;
        service.set_description(SERVICE_DESCRIPTION)?;
        service
            .start::<&str>(&[])
            .context("starting the helper service")?;
        // The service reports Running only once its pipe is open.
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let st = service.query_status()?;
            match st.current_state {
                ServiceState::Running => break,
                ServiceState::Stopped => {
                    let code = match st.exit_code {
                        ServiceExitCode::Win32(c) | ServiceExitCode::ServiceSpecific(c) => c,
                    };
                    if code == BIND_FAILED {
                        bail!(
                            "the helper service could not open {HELPER_PIPE}: another program \
                             is using that name. Restart Windows and install again"
                        );
                    }
                    bail!("the helper service stopped right after starting (exit code {code})");
                }
                _ if Instant::now() > deadline => {
                    bail!("the helper service did not start within 15 s")
                }
                _ => std::thread::sleep(Duration::from_millis(100)),
            }
        }
        let _ = std::fs::remove_file(dir.join(OLD_EXE));
        println!("installed and started {SERVICE_DISPLAY_NAME}");
        Ok(())
    }

    fn uninstall() -> anyhow::Result<()> {
        let manager = manager()?;
        remove_service(&manager)?;
        remove_all(&hosts()?)?;
        let dir = install_dir()?;
        // The stopped service's process may take a moment to let go of its exe.
        let deadline = Instant::now() + Duration::from_secs(10);
        for name in [EXE, OLD_EXE] {
            let path = dir.join(name);
            while path.exists() {
                match std::fs::remove_file(&path) {
                    Ok(()) => break,
                    Err(_) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(200))
                    }
                    Err(e) => bail!(
                        "removed the service and hosts entries, but not {}: {e}; delete it \
                         after restarting Windows",
                        path.display()
                    ),
                }
            }
        }
        // Empty folders only: Javal\Env may hold other products' files.
        let _ = std::fs::remove_dir(&dir);
        if let Some(env) = dir.parent() {
            let _ = std::fs::remove_dir(env);
            if let Some(javal) = env.parent() {
                let _ = std::fs::remove_dir(javal);
            }
        }
        println!("removed {SERVICE_DISPLAY_NAME} and its hosts entries");
        Ok(())
    }

    define_windows_service!(ffi_service_main, service_main);

    fn service_main(_args: Vec<OsString>) {
        // Nowhere to report failures but the exit code Windows records.
        let _ = run_service();
    }

    fn status(state: ServiceState, code: u32) -> ServiceStatus {
        ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: if state == ServiceState::Running {
                ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN
            } else {
                ServiceControlAccept::empty()
            },
            exit_code: ServiceExitCode::Win32(code),
            checkpoint: 0,
            wait_hint: Duration::from_secs(5),
            process_id: None,
        }
    }

    /// Exit code when the pipe name is taken (ERROR_ALREADY_EXISTS).
    const BIND_FAILED: u32 = 183;

    fn run_service() -> anyhow::Result<()> {
        let (stop_tx, stop_rx) = watch::channel(false);
        let handle =
            service_control_handler::register(SERVICE_NAME, move |control| match control {
                ServiceControl::Stop | ServiceControl::Shutdown => {
                    let _ = stop_tx.send(true);
                    ServiceControlHandlerResult::NoError
                }
                ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                _ => ServiceControlHandlerResult::NotImplemented,
            })?;
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                handle.set_service_status(status(ServiceState::Stopped, 1))?;
                return Err(e).context("starting the runtime");
            }
        };
        // Open the pipe before reporting Running, so install can tell a
        // working service from one that lost its pipe name.
        let endpoint = Endpoint::new(HELPER_PIPE);
        let listener = match rt.block_on(Listener::bind_for_interactive_users(&endpoint)) {
            Ok(l) => l,
            Err(e) => {
                let code = if matches!(e, ipc::IpcError::AlreadyRunning(_)) {
                    BIND_FAILED
                } else {
                    1
                };
                handle.set_service_status(status(ServiceState::Stopped, code))?;
                return Err(e).context("creating the helper pipe");
            }
        };
        handle.set_service_status(status(ServiceState::Running, 0))?;
        let result = rt.block_on(serve(listener, stop_rx));
        let code = if result.is_ok() { 0 } else { 1 };
        handle.set_service_status(status(ServiceState::Stopped, code))?;
        result
    }

    /// Answer requests until the service is asked to stop.
    async fn serve(mut listener: Listener, mut stop: watch::Receiver<bool>) -> anyhow::Result<()> {
        let hosts = Arc::new(hosts()?);
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok(pipe) = accepted else {
                        // A client that vanished mid-connect; don't spin.
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    };
                    let hosts = hosts.clone();
                    tokio::spawn(async move { connection(pipe, &hosts).await });
                }
                _ = stop.wait_for(|s| *s) => return Ok(()),
            }
        }
    }

    async fn connection(pipe: ipc::ServerStream, hosts: &std::path::Path) {
        // Who is calling decides whose block changes; the request cannot.
        let owner = match ipc::client_sid(&pipe) {
            Ok(sid) => sid,
            Err(_) => return,
        };
        let (read, mut write) = tokio::io::split(pipe);
        let mut reader = BufReader::new(read);
        // A few requests per connection at most; then the client reconnects.
        for _ in 0..16 {
            let response = match read_message::<_, Request>(&mut reader).await {
                Ok(Some(req)) => {
                    let (owner, hosts) = (owner.clone(), hosts.to_path_buf());
                    match tokio::task::spawn_blocking(move || handle(req, &owner, &hosts)).await {
                        Ok(r) => r,
                        Err(e) => {
                            Response::err(None, RpcError::new(code::INTERNAL_ERROR, e.to_string()))
                        }
                    }
                }
                Ok(None) | Err(_) => return,
            };
            if write_message(&mut write, &response).await.is_err() {
                return;
            }
        }
    }
}
