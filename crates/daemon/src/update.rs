//! Installing the newest Javal Env when the user asks for it: the installer
//! the signed version list names is downloaded, checked and started. It stops
//! this daemon and opens the app, whose daemon starts what ran again.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use javal_env_core::launch;
use javal_env_core::paths::Paths;
use javal_env_core::registry::{AppRelease, current_platform};
use javal_env_core::rpc::{NewestResult, RpcError, code, method};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::installer::{self, InstallError};
use crate::{State, blocking, service_action, services};

/// The installer has stopped this daemon by then, or it failed.
const INSTALLER_TIME: Duration = Duration::from_secs(2 * 60);

/// What ran belongs to an update that has just been, not to one that was
/// given up.
const START_AGAIN_SECS: u64 = 15 * 60;

/// Whether `release` has an installer for this copy. One that was built or
/// unpacked by hand has no uninstaller beside it and stays as it is.
pub(crate) fn can_install(release: &AppRelease) -> bool {
    release.platforms.contains_key(&current_platform())
        && std::env::current_exe().is_ok_and(|me| me.with_file_name("uninstall.exe").is_file())
}

/// `app.update`: returns once the installer runs.
pub(crate) async fn install(state: &State) -> Result<NewestResult, RpcError> {
    let refuse = |why: String| Err(RpcError::new(code::INSTALL_FAILED, why));
    let Ok(mut started) = state.updating.try_lock() else {
        return refuse("an update is already being downloaded".into());
    };
    if started.is_some_and(|at| at.elapsed() < INSTALLER_TIME) {
        return refuse("the installer of an update already runs".into());
    }
    let paths = state.paths.clone();
    let (release, setup) = blocking(move || {
        let known = crate::newest::get(&paths, true)?;
        match known.release {
            Some(r) if known.newer && !known.can_install => Err(InstallError::Invalid(format!(
                "this copy of Javal Env cannot update itself; get version {} from {}",
                r.version, r.url
            ))),
            _ => fetch(&paths),
        }
    })
    .await?;
    // The installer stops this daemon, so what must not be cut short ends first.
    let _changes = state.changes.lock().await;
    let Ok(quiet) = state.long_work.clone().try_write_owned() else {
        return refuse(
            "a database, a new site or a plugin is being worked on; update when that is done"
                .into(),
        );
    };
    info!(version = %release.version, "starting the installer");
    if let Err(e) = launch::run_installer(&setup) {
        return refuse(format!("starting {}: {e}", setup.display()));
    }
    *started = Some(Instant::now());
    // Nor may such work begin while the installer gets that far.
    tokio::spawn(async move {
        tokio::time::sleep(INSTALLER_TIME).await;
        drop(quiet);
    });
    Ok(NewestResult {
        current: javal_env_core::VERSION.to_owned(),
        release: Some(release),
        newer: true,
        can_install: true,
    })
}

/// Download the installer of a newer release and check it against the list.
/// The next daemon deletes it.
pub fn fetch(paths: &Paths) -> Result<(AppRelease, PathBuf), InstallError> {
    let (index, base) = installer::load_index(paths)?;
    let current = javal_env_core::VERSION;
    let release = index
        .app
        .filter(|r| r.is_newer_than(current))
        .ok_or_else(|| {
            InstallError::NotFound(format!("there is no newer Javal Env than {current}"))
        })?;
    let platform = current_platform();
    let artifact = release.platforms.get(&platform).ok_or_else(|| {
        InstallError::NotFound(format!(
            "Javal Env {} has no installer for {platform}",
            release.version
        ))
    })?;
    let dir = installer::staging(paths)?;
    let setup = dir.path().join("javal-env-setup.exe");
    installer::download(&base, artifact, &setup)?;
    // It has to outlive this daemon.
    let _ = dir.keep();
    Ok((release, setup))
}

/// What ran when the installer stopped the daemon.
#[derive(Debug, Serialize, Deserialize)]
struct StartAgain {
    at: u64,
    services: Vec<String>,
}

fn file(paths: &Paths) -> PathBuf {
    paths.data_dir().join("start-again.json")
}

/// The daemon stops: if an installer asked for that, the next one has to know
/// what ran.
pub(crate) async fn before_stop(state: &State) {
    let by_installer = state
        .updating
        .try_lock()
        .is_ok_and(|started| started.is_some_and(|at| at.elapsed() < INSTALLER_TIME));
    if !by_installer {
        return;
    }
    let file = file(&state.paths);
    let kept = services::list(&state.paths, &state.supervisor)
        .await
        .map_err(|e| e.to_string())
        .and_then(|list| {
            let services = launch::to_start_again(&list);
            remember(&file, services, installer::now_secs()).map_err(|e| e.to_string())
        });
    if let Err(e) = kept {
        warn!("keeping what ran in {}: {e}", file.display());
    }
}

fn remember(file: &Path, services: Vec<String>, at: u64) -> std::io::Result<()> {
    let text = serde_json::to_vec(&StartAgain { at, services })?;
    std::fs::write(file, text)
}

/// What to start again, told once.
fn take(file: &Path, now: u64) -> Vec<String> {
    let Ok(text) = std::fs::read(file) else {
        return Vec::new();
    };
    if let Err(e) = std::fs::remove_file(file) {
        warn!("deleting {}: {e}", file.display());
    }
    serde_json::from_slice::<StartAgain>(&text)
        .ok()
        .filter(|s| now.abs_diff(s.at) <= START_AGAIN_SECS)
        .map(|s| s.services)
        .unwrap_or_default()
}

/// Start what ran before an update.
pub(crate) async fn start_again(state: &State) {
    for name in take(&file(&state.paths), installer::now_secs()) {
        match service_action(state, method::SERVICES_START, &name).await {
            Ok(_) => info!(service = %name, "started again after the update"),
            Err(e) => warn!(service = %name, error = %e.message, "not started after the update"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use javal_env_core::rpc::Request;

    #[test]
    fn what_ran_is_told_once_and_only_right_after() {
        let tmp = tempfile::tempdir().expect("tmp");
        let file = tmp.path().join("again.json");
        let write = || remember(&file, vec!["nginx".into()], 10_000).expect("write");
        assert!(take(&file, 10_000).is_empty());
        write();
        assert_eq!(take(&file, 10_060), ["nginx"]);
        assert!(take(&file, 10_060).is_empty());
        for wrong in [10_001 + START_AGAIN_SECS, 1] {
            write();
            assert!(take(&file, wrong).is_empty());
            assert!(!file.exists());
        }
        std::fs::write(&file, "{").expect("write");
        assert!(take(&file, 10_000).is_empty());
    }

    #[tokio::test]
    async fn only_an_installer_leaves_a_note_and_nothing_long_begins_beside_it() {
        let tmp = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(tmp.path());
        std::fs::create_dir_all(paths.data_dir()).expect("folder");
        let state = State::new("test".into(), paths.clone(), None);
        before_stop(&state).await;
        assert!(!file(&paths).exists());
        *state.updating.lock().await = Some(Instant::now());
        before_stop(&state).await;
        assert!(file(&paths).exists());

        let import = || async {
            let params = serde_json::json!({ "service": "mariadb" });
            let req = Request::new(1, method::DB_IMPORT, params);
            let e = crate::dispatch(req, &state).await.error;
            e.expect("refused").code
        };
        let installing = state.long_work.write().await;
        assert_eq!(import().await, code::INSTALL_FAILED);
        drop(installing);
        assert_ne!(import().await, code::INSTALL_FAILED);
    }
}
