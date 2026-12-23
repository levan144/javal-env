//! `jve cleanup`: what the uninstaller runs before it deletes the program.
//! Each part is tried even when another failed.

use std::io;
use std::path::Path;
use std::process::ExitCode;

use javal_env_core::ipc::Endpoint;
use javal_env_core::launch::{self, DaemonClient};
use javal_env_core::paths::Paths;
use javal_env_core::rpc::{ServicesResult, StatusResult, TlsStatus, method};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

pub async fn run(paths: &Paths, endpoint: &Endpoint, data: bool) -> anyhow::Result<ExitCode> {
    let mut problems = Vec::new();
    // Nothing ran yet: do not start the daemon only to make its folders.
    if paths.data_dir().exists()
        && let Err(e) = through_daemon(paths, endpoint, data, &mut problems).await
    {
        problems.push(format!("stopping the daemon: {e:#}"));
    }
    if cfg!(windows)
        && let Err(e) = crate::user_path::change(paths, false)
    {
        problems.push(format!("{e:#}"));
    }
    // A service may still use it, and trying again needs what it says about
    // the certificates.
    if data && !problems.is_empty() {
        problems.push("so the data was not deleted".to_owned());
    } else if data {
        for folder in [paths.data_dir(), paths.config_dir(), paths.runtime_dir()] {
            if let Err(e) = delete(folder) {
                problems.push(format!("deleting {}: {e}", folder.display()));
            }
        }
    }
    for p in &problems {
        eprintln!("problem: {p}");
    }
    Ok(if problems.is_empty() {
        println!("cleaned up");
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

async fn through_daemon(
    paths: &Paths,
    endpoint: &Endpoint,
    data: bool,
    problems: &mut Vec<String>,
) -> anyhow::Result<()> {
    let mut c = crate::client(endpoint).await?;
    attempt(&mut c, method::HOSTS_LEAVE, Value::Null, problems).await;
    // Its key goes with the data, so nothing could use it any more.
    if data
        && cfg!(windows)
        && let Some(tls) = ask::<TlsStatus>(&mut c, method::TLS_STATUS, problems).await
        && tls.exists
    {
        attempt(&mut c, method::TLS_UNTRUST, Value::Null, problems).await;
    }
    // Databases may be set to outlive the daemon. Last, after every question
    // to the user, because a connection wakes a service that is on demand.
    if let Some(r) = ask::<ServicesResult>(&mut c, method::SERVICES_LIST, problems).await {
        for s in r.services.iter().filter(|s| s.pid.is_some()) {
            let params = json!({ "service": s.name });
            attempt(&mut c, method::SERVICES_STOP, params, problems).await;
        }
    }
    let status: StatusResult = c.call_as(method::STATUS, Value::Null).await?;
    c.call(method::SHUTDOWN, Value::Null).await?;
    drop(c);
    launch::wait_stopped(paths, status.pid).await?;
    Ok(())
}

async fn attempt(
    c: &mut DaemonClient,
    method: &str,
    params: Value,
    problems: &mut Vec<String>,
) -> Option<Value> {
    c.call(method, params)
        .await
        .map_err(|e| problems.push(format!("{method}: {e}")))
        .ok()
}

async fn ask<T: DeserializeOwned>(
    c: &mut DaemonClient,
    method: &str,
    problems: &mut Vec<String>,
) -> Option<T> {
    let v = attempt(c, method, Value::Null, problems).await?;
    serde_json::from_value(v)
        .map_err(|e| problems.push(format!("{method}: unexpected reply: {e}")))
        .ok()
}

/// Delete a folder without following links in it: `npm link` puts links to
/// the user's projects among the installed packages.
fn delete(folder: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(folder) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    // `Javal`, unless another product has something in it.
    if let Some(parent) = folder.parent() {
        let _ = std::fs::remove_dir(parent);
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn deleting_leaves_linked_folders_and_neighbours() {
        let tmp = tempfile::tempdir().expect("tmp");
        let project = tmp.path().join("project");
        std::fs::create_dir(&project).expect("project");
        std::fs::write(project.join("app.js"), "x").expect("file");
        let data = tmp.path().join("Javal/Env");
        std::fs::create_dir_all(data.join("node_modules")).expect("data");
        std::os::unix::fs::symlink(&project, data.join("node_modules/project")).expect("link");
        std::fs::create_dir(tmp.path().join("Javal/Other")).expect("other");

        delete(&data).expect("delete");
        assert!(!data.exists());
        assert!(project.join("app.js").exists());
        assert!(tmp.path().join("Javal/Other").exists());
        delete(&data).expect("nothing left to delete");
    }
}
