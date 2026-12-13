//! `javal-env-helper`: the Windows service that maps site names in the
//! hosts file.
//!
//! - `javal-env-helper install` (as administrator): copy this program to
//!   `%ProgramFiles%\Javal\Env\helper\`, where only administrators can
//!   change it, register it as the `JavalEnvHelper` service and start it.
//! - `javal-env-helper uninstall` (as administrator): stop and remove the
//!   service and every Javal Env block in the hosts file.
//! - `javal-env-helper run`: the service entry point (started by Windows).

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
        let arg = std::env::args().nth(1).unwrap_or_default();
        let result = match arg.as_str() {
            "run" => service_dispatcher::start(SERVICE_NAME, ffi_service_main)
                .context("this command is started by Windows, not by hand"),
            "install" => install(),
            "uninstall" => uninstall(),
            _ => {
                eprintln!("usage: javal-env-helper install | uninstall");
                return ExitCode::from(2);
            }
        };
        match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e:#}");
                ExitCode::FAILURE
            }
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

    fn install() -> anyhow::Result<()> {
        let manager = manager()?;
        remove_service(&manager)?;
        let dir = install_dir()?;
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let target = dir.join("javal-env-helper.exe");
        let me = std::env::current_exe().context("finding this program")?;
        if me != target {
            std::fs::copy(&me, &target)
                .with_context(|| format!("copying the helper to {}", target.display()))?;
        }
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
        println!("installed and started {SERVICE_DISPLAY_NAME}");
        Ok(())
    }

    fn uninstall() -> anyhow::Result<()> {
        let manager = manager()?;
        remove_service(&manager)?;
        remove_all(&hosts()?).map_err(anyhow::Error::msg)?;
        let dir = install_dir()?;
        let _ = std::fs::remove_file(dir.join("javal-env-helper.exe"));
        let _ = std::fs::remove_dir(&dir);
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
        handle.set_service_status(status(ServiceState::Running, 0))?;
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("starting the runtime")
            .and_then(|rt| rt.block_on(serve(stop_rx)));
        let code = if result.is_ok() { 0 } else { 1 };
        handle.set_service_status(status(ServiceState::Stopped, code))?;
        result
    }

    /// Answer requests until the service is asked to stop.
    async fn serve(mut stop: watch::Receiver<bool>) -> anyhow::Result<()> {
        let endpoint = Endpoint::new(HELPER_PIPE);
        let mut listener = Listener::bind_for_interactive_users(&endpoint)
            .await
            .context("creating the helper pipe")?;
        let hosts = Arc::new(hosts()?);
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok(pipe) = accepted else { continue };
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
