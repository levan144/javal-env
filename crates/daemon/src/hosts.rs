//! Site names in the hosts file, through the helper service.
//!
//! The daemon runs as the user and cannot write the hosts file, so on
//! Windows it sends the wanted names to `JavalEnvHelper` over its pipe. The
//! helper keeps one block per user and only accepts `.test` / `.localhost`
//! names pointing at loopback. Syncs happen on daemon start and after site
//! changes, never on a timer, and always under the daemon's change lock so
//! an older list never overwrites a newer one.

use std::path::PathBuf;

use javal_env_core::hosts::count_blocks;
use javal_env_core::paths::Paths;
use javal_env_core::rpc::HostsStatus;

use crate::installer::InstallError;

/// Why a helper call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperError {
    /// The helper answered (it runs) but refused or failed the request.
    pub reached: bool,
    pub message: String,
}

impl HelperError {
    fn unreachable(message: impl Into<String>) -> Self {
        Self {
            reached: false,
            message: message.into(),
        }
    }
}

/// Every site domain (built-in sites included) and module web page name,
/// sorted. Fails when any site file does not load: a partial list would
/// remove the other names from the hosts file.
pub fn wanted(paths: &Paths) -> Result<Vec<String>, String> {
    let mut names: Vec<String> = crate::web::local_names(paths)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|(_, domain)| domain)
        .collect();
    names.sort();
    names.dedup();
    Ok(names)
}

/// Where the helper listens; `None` turns syncing off (tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Helper(Option<String>);

impl Helper {
    /// The machine's helper service.
    pub fn system() -> Self {
        #[cfg(windows)]
        {
            Self(Some(javal_env_core::ipc::HELPER_PIPE.to_owned()))
        }
        #[cfg(not(windows))]
        {
            Self(None)
        }
    }

    /// No helper: syncs report it as not installed and touch nothing.
    pub fn none() -> Self {
        Self(None)
    }
}

#[cfg(windows)]
mod platform {
    use javal_env_core::ipc::{self, Endpoint, IpcError};
    use javal_env_core::rpc::{HostNames, method};

    use super::HelperError;

    pub const SUPPORTED: bool = true;

    async fn call(
        pipe: &str,
        m: &str,
        names: Option<Vec<String>>,
    ) -> Result<Vec<String>, HelperError> {
        let (mut client, owner) = ipc::connect_restricted(&Endpoint::new(pipe))
            .await
            .map_err(|e| match e {
                IpcError::NotRunning(_) => super::not_installed(),
                other => {
                    HelperError::unreachable(format!("connecting to the helper service: {other}"))
                }
            })?;
        // Only the real service (LocalSystem) can create a pipe owned by
        // SYSTEM; anything else took the name while the service was down.
        if owner != ipc::LOCAL_SYSTEM_SID {
            return Err(HelperError::unreachable(format!(
                "{pipe} is owned by {owner}, not by the helper service; another program holds \
                 its name, so Javal Env will not send it anything. Restart Windows, then run \
                 `jve helper install`"
            )));
        }
        let params = match names {
            Some(names) => serde_json::to_value(HostNames { names })
                .map_err(|e| HelperError::unreachable(e.to_string()))?,
            None => serde_json::Value::Null,
        };
        match client.call_as::<HostNames>(m, params).await {
            Ok(r) => Ok(r.names),
            // An RPC error means the helper ran and said no.
            Err(IpcError::Rpc(e)) => Err(HelperError {
                reached: true,
                message: format!("helper service: {}", e.message),
            }),
            Err(e) => Err(HelperError::unreachable(format!("helper service: {e}"))),
        }
    }

    pub async fn set(pipe: &str, names: Vec<String>) -> Result<Vec<String>, HelperError> {
        call(pipe, method::HELPER_SET_HOSTS, Some(names)).await
    }

    pub async fn get(pipe: &str) -> Result<Vec<String>, HelperError> {
        call(pipe, method::HELPER_GET_HOSTS, None).await
    }
}

#[cfg(not(windows))]
mod platform {
    use super::HelperError;

    pub const SUPPORTED: bool = false;

    pub async fn set(_pipe: &str, _names: Vec<String>) -> Result<Vec<String>, HelperError> {
        Err(super::not_installed())
    }

    pub async fn get(_pipe: &str) -> Result<Vec<String>, HelperError> {
        Err(super::not_installed())
    }
}

fn not_installed() -> HelperError {
    HelperError::unreachable(if platform::SUPPORTED {
        "the helper service is not installed or not running; run `jve helper install`"
    } else {
        "the hosts helper is Windows only for now; add `127.0.0.1 <domain>` lines to /etc/hosts \
         yourself (most browsers resolve .localhost names without it)"
    })
}

/// Longest wait for the helper; it only edits one small file.
const HELPER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

async fn bounded(
    f: impl std::future::Future<Output = Result<Vec<String>, HelperError>>,
) -> Result<Vec<String>, HelperError> {
    tokio::time::timeout(HELPER_TIMEOUT, f)
        .await
        .unwrap_or_else(|_| {
            Err(HelperError {
                reached: true,
                message: "the helper service did not answer within 5 s".to_owned(),
            })
        })
}

fn status(wanted: Vec<String>, result: Result<Vec<String>, HelperError>) -> HostsStatus {
    let mut st = HostsStatus {
        supported: platform::SUPPORTED,
        wanted,
        ..HostsStatus::default()
    };
    match result {
        Ok(mapped) => {
            st.helper = true;
            st.mapped = mapped;
        }
        Err(e) => {
            st.helper = e.reached;
            st.warnings.push(e.message);
        }
    }
    st
}

/// Send the site domains to the helper. Call with the change lock held.
pub async fn sync(paths: &Paths, helper: &Helper) -> HostsStatus {
    let wanted = match wanted(paths) {
        Ok(w) => w,
        Err(e) => {
            // Leave the hosts file as it is rather than drop names.
            let mut st = current(paths, helper).await;
            st.warnings.push(format!(
                "hosts file not updated: a site file did not load: {e}"
            ));
            return st;
        }
    };
    let result = match &helper.0 {
        Some(pipe) => bounded(platform::set(pipe, wanted.clone())).await,
        None => Err(not_installed()),
    };
    status(wanted, result)
}

/// Drop this user's names. Returns whether the helper is installed and
/// nobody else needs it. Call with the change lock held.
pub async fn leave(paths: &Paths, helper: &Helper) -> bool {
    let cleared = match &helper.0 {
        Some(pipe) => bounded(platform::set(pipe, Vec::new())).await.is_ok(),
        None => false,
    };
    if !platform::SUPPORTED || !(cleared || in_folder("ProgramFiles", HELPER_EXE).exists()) {
        return false;
    }
    let hosts = std::fs::read_to_string(in_folder("SystemRoot", HOSTS)).unwrap_or_default();
    // When the helper did not answer, this user's block is still there.
    let ours = !cleared && wanted(paths).map_or(true, |w| !w.is_empty());
    count_blocks(&hosts) <= usize::from(ours)
}

const HELPER_EXE: &str = r"Javal\Env\helper\javal-env-helper.exe";
const HOSTS: &str = r"System32\drivers\etc\hosts";

fn in_folder(variable: &str, file: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(variable).unwrap_or_default()).join(file)
}

/// What the helper has mapped for this user right now.
pub async fn current(paths: &Paths, helper: &Helper) -> HostsStatus {
    let wanted = wanted(paths).unwrap_or_default();
    let result = match &helper.0 {
        Some(pipe) => bounded(platform::get(pipe)).await,
        None => Err(not_installed()),
    };
    status(wanted, result)
}

/// Problems worth showing after a site change: only when a `.test` name
/// will not resolve (browsers resolve `.localhost` on their own).
pub fn site_warning(st: &HostsStatus, domain: &str) -> Option<String> {
    if st.mapped.iter().any(|m| m == domain) || !domain.ends_with(".test") {
        return None;
    }
    st.warnings
        .first()
        .map(|w| format!("{domain} will not resolve yet: {w}"))
}

/// Install or remove the helper service. Windows shows the UAC prompt; the
/// call returns once the elevated installer exits (at most 5 minutes). The
/// installer writes why it failed to a file under the daemon's runtime
/// folder, since its own console is hidden.
pub fn run_installer(paths: &Paths, install: bool) -> Result<(), InstallError> {
    let report = paths.runtime_dir().join("helper-installer.txt");
    platform_install::run(install, &report)
}

/// Longest wait for the user to answer the admin prompt and the installer
/// to finish.
#[cfg_attr(not(windows), allow(dead_code))]
const INSTALLER_TIMEOUT_MS: u32 = 5 * 60 * 1000;

#[cfg(windows)]
#[allow(unsafe_code)]
mod platform_install {
    //! Elevation through ShellExecuteEx("runas") directly: no shell and no
    //! command string, and "cancelled" only when Windows says the user
    //! declined (ERROR_CANCELLED).

    use std::path::Path;

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_CANCELLED, GetLastError, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
        ShellExecuteExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    use super::INSTALLER_TIMEOUT_MS;
    use crate::installer::InstallError;

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        s.encode_wide().chain(Some(0)).collect()
    }

    pub fn run(install: bool, report: &Path) -> Result<(), InstallError> {
        let exe = std::env::current_exe()
            .map_err(|e| InstallError::Failed(format!("finding the daemon: {e}")))?;
        let helper = exe.with_file_name("javal-env-helper.exe");
        if !helper.is_file() {
            return Err(InstallError::NotFound(format!(
                "{} is missing; reinstall Javal Env",
                helper.display()
            )));
        }
        let verb = if install { "install" } else { "uninstall" };
        // The installer only overwrites this file; it never creates it.
        if let Some(dir) = report.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        std::fs::write(report, "")
            .map_err(|e| InstallError::Failed(format!("creating {}: {e}", report.display())))?;
        // Windows paths cannot contain `"`, so quoting is enough.
        let params = format!("{verb} --report \"{}\"", report.display());
        let (runas, file, params) = (
            wide("runas".as_ref()),
            wide(helper.as_os_str()),
            wide(params.as_ref()),
        );
        // SAFETY: SHELLEXECUTEINFOW is plain data (all-zero is valid); the
        // strings outlive the call; the process handle we asked for is
        // closed on every path below.
        unsafe {
            let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
            info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI;
            info.lpVerb = runas.as_ptr();
            info.lpFile = file.as_ptr();
            info.lpParameters = params.as_ptr();
            info.nShow = SW_HIDE;
            if ShellExecuteExW(&mut info) == 0 {
                let err = GetLastError();
                return Err(InstallError::Failed(if err == ERROR_CANCELLED {
                    format!("the helper {verb} was cancelled at the admin prompt")
                } else {
                    format!(
                        "starting the helper {verb}: {}",
                        std::io::Error::from_raw_os_error(err as i32)
                    )
                }));
            }
            if info.hProcess.is_null() {
                return Err(InstallError::Failed(format!(
                    "starting the helper {verb}: Windows returned no process"
                )));
            }
            let waited = WaitForSingleObject(info.hProcess, INSTALLER_TIMEOUT_MS);
            let mut code = 1u32;
            let got = waited == WAIT_OBJECT_0 && GetExitCodeProcess(info.hProcess, &mut code) != 0;
            CloseHandle(info.hProcess);
            if waited == WAIT_TIMEOUT {
                return Err(InstallError::Failed(format!(
                    "the helper {verb} did not finish within 5 minutes"
                )));
            }
            if !got {
                return Err(InstallError::Failed(format!(
                    "waiting for the helper {verb}: {}",
                    std::io::Error::last_os_error()
                )));
            }
            if code == 0 {
                return Ok(());
            }
        }
        let why = std::fs::read_to_string(report).unwrap_or_default();
        let why = why.trim();
        Err(InstallError::Failed(if why.is_empty() {
            format!("the helper {verb} failed")
        } else {
            format!("the helper {verb} failed: {why}")
        }))
    }
}

#[cfg(not(windows))]
mod platform_install {
    use crate::installer::InstallError;

    pub fn run(_install: bool, _report: &std::path::Path) -> Result<(), InstallError> {
        Err(InstallError::Failed(
            "the hosts helper is Windows only for now; add `127.0.0.1 <domain>` lines to \
             /etc/hosts yourself"
                .into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use javal_env_core::site;

    #[test]
    fn warnings_only_for_unmapped_test_names() {
        let st = HostsStatus {
            supported: true,
            helper: false,
            wanted: vec!["a.test".into()],
            mapped: vec![],
            warnings: vec!["not installed".into()],
        };
        assert!(
            site_warning(&st, "a.test")
                .expect("warn")
                .contains("not installed")
        );
        assert!(site_warning(&st, "a.localhost").is_none());
        let ok = HostsStatus {
            helper: true,
            mapped: vec!["a.test".into()],
            warnings: vec![],
            ..st
        };
        assert!(site_warning(&ok, "a.test").is_none());
    }

    #[test]
    fn errors_from_a_running_helper_keep_it_running() {
        let st = status(
            vec![],
            Err(HelperError {
                reached: true,
                message: "hosts is not UTF-8".into(),
            }),
        );
        assert!(st.helper, "a refusal is not a missing helper");
        assert_eq!(st.warnings, vec!["hosts is not UTF-8"]);
        assert!(!status(vec![], Err(not_installed())).helper);
    }

    fn write_site(paths: &Paths, name: &str, extra: &str) {
        let sites = site::sites_dir(paths);
        std::fs::create_dir_all(&sites).expect("mkdir");
        let root = paths.data_dir().display().to_string().replace('\\', "/");
        std::fs::create_dir_all(paths.data_dir()).expect("root");
        std::fs::write(
            sites.join(format!("{name}.toml")),
            format!("name = \"{name}\"\nroot = \"{root}\"\n{extra}"),
        )
        .expect("site");
    }

    #[test]
    fn wanted_lists_site_domains_or_fails_whole() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        assert!(wanted(&paths).expect("empty").is_empty());
        write_site(&paths, "shop", "");
        write_site(&paths, "api", "domain = \"api.localhost\"\n");
        assert_eq!(
            wanted(&paths).expect("names"),
            vec!["api.localhost", "shop.test"]
        );
        std::fs::write(site::sites_dir(&paths).join("bad.toml"), "name = ").expect("bad");
        assert!(wanted(&paths).is_err(), "never a partial list");
    }

    #[tokio::test]
    async fn broken_site_file_leaves_hosts_alone() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        std::fs::create_dir_all(site::sites_dir(&paths)).expect("mkdir");
        std::fs::write(site::sites_dir(&paths).join("bad.toml"), "name = ").expect("bad");
        let st = sync(&paths, &Helper::none()).await;
        assert!(
            st.warnings
                .iter()
                .any(|w| w.contains("hosts file not updated")),
            "{:?}",
            st.warnings
        );
    }

    #[tokio::test]
    async fn no_helper_explains() {
        let dir = tempfile::tempdir().expect("tmp");
        let st = sync(&Paths::under(dir.path()), &Helper::none()).await;
        assert!(!st.helper);
        assert_eq!(st.supported, cfg!(windows));
        assert_eq!(st.warnings.len(), 1);
    }
}
