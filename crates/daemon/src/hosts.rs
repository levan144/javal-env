//! Site names in the hosts file, through the helper service.
//!
//! The daemon runs as the user and cannot write the hosts file, so on
//! Windows it sends the wanted names to `JavalEnvHelper` over its pipe. The
//! helper keeps one block per user and only accepts `.test` / `.localhost`
//! names pointing at loopback. Syncs happen on daemon start and after site
//! changes, never on a timer.

use javal_env_core::paths::Paths;
use javal_env_core::rpc::HostsStatus;
use javal_env_core::site;

use crate::installer::InstallError;

/// Every site domain, sorted. Site files that do not load are skipped here:
/// `services.list` and `sites.list` already report them.
pub fn wanted(paths: &Paths) -> Vec<String> {
    let mut names: Vec<String> = site::load_all(&site::sites_dir(paths))
        .map(|sites| sites.iter().map(|s| s.domain()).collect())
        .unwrap_or_default();
    names.sort();
    names.dedup();
    names
}

#[cfg(windows)]
mod platform {
    use javal_env_core::ipc::{self, Endpoint, HELPER_PIPE, IpcError};
    use javal_env_core::rpc::{HostNames, method};

    pub const SUPPORTED: bool = true;

    async fn call(m: &str, names: Option<Vec<String>>) -> Result<Vec<String>, String> {
        let mut client = ipc::connect(&Endpoint::new(HELPER_PIPE))
            .await
            .map_err(|e| match e {
                IpcError::NotRunning(_) => "the helper service is not installed or not running; \
                     run `jve helper install`"
                    .to_owned(),
                other => format!("connecting to the helper service: {other}"),
            })?;
        let params = match names {
            Some(names) => serde_json::to_value(HostNames { names }).map_err(|e| e.to_string())?,
            None => serde_json::Value::Null,
        };
        let r: HostNames = client
            .call_as(m, params)
            .await
            .map_err(|e| format!("helper service: {e}"))?;
        Ok(r.names)
    }

    pub async fn set(names: Vec<String>) -> Result<Vec<String>, String> {
        call(method::HELPER_SET_HOSTS, Some(names)).await
    }

    pub async fn get() -> Result<Vec<String>, String> {
        call(method::HELPER_GET_HOSTS, None).await
    }
}

#[cfg(not(windows))]
mod platform {
    pub const SUPPORTED: bool = false;

    pub async fn set(_names: Vec<String>) -> Result<Vec<String>, String> {
        Err(unsupported())
    }

    pub async fn get() -> Result<Vec<String>, String> {
        Err(unsupported())
    }

    fn unsupported() -> String {
        "the hosts helper is Windows only for now; add `127.0.0.1 <domain>` lines to /etc/hosts \
         yourself (most browsers resolve .localhost names without it)"
            .to_owned()
    }
}

fn status(wanted: Vec<String>, result: Result<Vec<String>, String>) -> HostsStatus {
    match result {
        Ok(mapped) => HostsStatus {
            supported: platform::SUPPORTED,
            helper: true,
            wanted,
            mapped,
            warnings: Vec::new(),
        },
        Err(e) => HostsStatus {
            supported: platform::SUPPORTED,
            helper: false,
            wanted,
            mapped: Vec::new(),
            warnings: vec![e],
        },
    }
}

/// Longest wait for the helper; it only edits one small file.
const HELPER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

async fn bounded(
    f: impl std::future::Future<Output = Result<Vec<String>, String>>,
) -> Result<Vec<String>, String> {
    tokio::time::timeout(HELPER_TIMEOUT, f)
        .await
        .unwrap_or_else(|_| Err("the helper service did not answer within 5 s".to_owned()))
}

/// Send the site domains to the helper.
pub async fn sync(paths: &Paths) -> HostsStatus {
    let wanted = wanted(paths);
    let result = bounded(platform::set(wanted.clone())).await;
    status(wanted, result)
}

/// What the helper has mapped for this user right now.
pub async fn current(paths: &Paths) -> HostsStatus {
    let wanted = wanted(paths);
    let result = bounded(platform::get()).await;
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
/// call returns once the elevated installer exits.
pub fn run_installer(install: bool) -> Result<(), InstallError> {
    platform_install::run(install)
}

#[cfg(windows)]
mod platform_install {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    use crate::installer::InstallError;

    pub fn run(install: bool) -> Result<(), InstallError> {
        let exe = std::env::current_exe()
            .map_err(|e| InstallError::Failed(format!("finding the daemon: {e}")))?;
        let helper = exe.with_file_name("javal-env-helper.exe");
        if !helper.is_file() {
            return Err(InstallError::NotFound(format!(
                "{} is missing; reinstall Javal Env",
                helper.display()
            )));
        }
        // PowerShell single-quoted string: only `'` needs escaping.
        let path = helper.display().to_string().replace('\'', "''");
        let verb = if install { "install" } else { "uninstall" };
        let script = format!(
            "$p = Start-Process -FilePath '{path}' -ArgumentList '{verb}' -Verb RunAs \
             -WindowStyle Hidden -Wait -PassThru; exit $p.ExitCode"
        );
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let powershell = std::path::PathBuf::from(root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        let out = Command::new(powershell)
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| InstallError::Failed(format!("running PowerShell: {e}")))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(InstallError::Failed(format!(
                "the helper {verb} did not finish (was the admin prompt declined?)"
            )))
        }
    }
}

#[cfg(not(windows))]
mod platform_install {
    use crate::installer::InstallError;

    pub fn run(_install: bool) -> Result<(), InstallError> {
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
    fn wanted_lists_site_domains() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        assert!(wanted(&paths).is_empty());
        let sites = site::sites_dir(&paths);
        std::fs::create_dir_all(&sites).expect("mkdir");
        let root = dir.path().display().to_string().replace('\\', "/");
        std::fs::write(
            sites.join("shop.toml"),
            format!("name = \"shop\"\nroot = \"{root}\"\n"),
        )
        .expect("site");
        std::fs::write(
            sites.join("api.toml"),
            format!("name = \"api\"\nroot = \"{root}\"\ndomain = \"api.localhost\"\n"),
        )
        .expect("site");
        assert_eq!(wanted(&paths), vec!["api.localhost", "shop.test"]);
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn sync_off_windows_explains() {
        let dir = tempfile::tempdir().expect("tmp");
        let st = sync(&Paths::under(dir.path())).await;
        assert!(!st.supported && !st.helper);
        assert!(st.warnings[0].contains("/etc/hosts"));
    }
}
