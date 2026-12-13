//! The Javal Env desktop app. The window (Svelte, in `app/`) shows what the
//! daemon reports; everything it does goes through the daemon's JSON-RPC
//! API, like the CLI.
//!
//! Window <-> Rust:
//! - command `rpc {method, params}` calls the daemon (allowlisted areas).
//! - command `follow_log {service, lines}` returns a follow id;
//!   `unfollow_log {service, id}` ends that follow (and no newer one).
//! - command `start_daemon` starts the daemon after it was stopped.
//! - command `open_url {url}` opens a local site in the default browser.
//! - event `daemon://event`: service status and metrics, as pushed.
//! - event `daemon://connection`: `{connected, error}` when it changes;
//!   command `connection_state` returns the current one (or null before the
//!   first attempt ends).
//! - event `daemon://log`: `{service, lines}` for followed logs;
//!   `daemon://log-error`: `{service, message}` when the daemon refuses one.

pub mod bridge;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use bridge::{Bridge, NOT_CONNECTED, StreamEnd, Target, UiError, backoff, forward};
use javal_env_core::ipc::Endpoint;
use javal_env_core::launch;
use javal_env_core::paths::Paths;
use javal_env_core::rpc::{Event, topic};
use serde::Serialize;
use serde_json::Value;
use tauri::async_runtime::JoinHandle;
use tauri::{AppHandle, Emitter};
use tauri_plugin_opener::OpenerExt;
use tracing::warn;

/// Most log lines sent when a log view opens.
const LOG_BACKLOG_MAX: usize = 2000;

#[derive(Debug, Clone, Serialize)]
struct ConnectionState {
    connected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct LogBatch {
    service: String,
    lines: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct LogError {
    service: String,
    message: String,
}

/// Log streams the window follows, by service, each with the id
/// `follow_log` returned.
#[derive(Debug, Default)]
struct Logs {
    next: AtomicU64,
    tasks: StdMutex<HashMap<String, (u64, JoinHandle<()>)>>,
}

impl Logs {
    fn id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn insert(&self, service: &str, id: u64, task: JoinHandle<()>) {
        let mut map = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, old)) = map.insert(service.to_string(), (id, task)) {
            old.abort();
        }
    }

    /// End follow `id`. A late call for an older follow leaves a newer one
    /// of the same service running.
    fn remove(&self, service: &str, id: u64) {
        let mut map = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if map.get(service).is_some_and(|(cur, _)| *cur == id)
            && let Some((_, task)) = map.remove(service)
        {
            task.abort();
        }
    }
}

#[tauri::command]
async fn rpc(
    bridge: tauri::State<'_, Arc<Bridge>>,
    method: String,
    params: Option<Value>,
) -> Result<Value, UiError> {
    bridge.call(&method, params.unwrap_or(Value::Null)).await
}

#[tauri::command]
fn follow_log(
    app: AppHandle,
    bridge: tauri::State<'_, Arc<Bridge>>,
    logs: tauri::State<'_, Logs>,
    service: String,
    lines: Option<usize>,
) -> u64 {
    let target = bridge.target().clone();
    let name = service.clone();
    let backlog = lines.unwrap_or(200).min(LOG_BACKLOG_MAX);
    let task = tauri::async_runtime::spawn(async move {
        // Backlog until a subscription succeeds; after a reconnect the
        // window keeps what it has and gets new lines.
        let mut want_backlog = Some(backlog);
        let mut attempt = 0;
        loop {
            if let Ok(mut c) = target.connect().await {
                let end = forward(
                    &mut c,
                    vec![format!("{}{name}", topic::LOGS_PREFIX)],
                    Vec::new(),
                    want_backlog,
                    || {
                        attempt = 0;
                        want_backlog = None;
                    },
                    |ev| {
                        if let Event::Log { service, lines } = ev {
                            let _ = app.emit("daemon://log", LogBatch { service, lines });
                        }
                    },
                )
                .await;
                if let StreamEnd::Refused(e) = end {
                    // No such log (any more): retrying would not help.
                    let _ = app.emit(
                        "daemon://log-error",
                        LogError {
                            service: name.clone(),
                            message: e.message,
                        },
                    );
                    return;
                }
                warn!(service = %name, error = %end, "log stream ended");
            }
            tokio::time::sleep(backoff(attempt)).await;
            attempt += 1;
        }
    });
    let id = logs.id();
    logs.insert(&service, id, task);
    id
}

#[tauri::command]
fn unfollow_log(logs: tauri::State<'_, Logs>, service: String, id: u64) {
    logs.remove(&service, id);
}

/// Start the daemon again after it was stopped (the app starts it by
/// itself only when it opens).
#[tauri::command]
async fn start_daemon(bridge: tauri::State<'_, Arc<Bridge>>) -> Result<(), UiError> {
    bridge.target().allow_start();
    bridge.call("daemon.ping", Value::Null).await.map(|_| ())
}

/// Whether `url` is a local site the app may open in the browser.
fn is_local_site(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return false;
    }
    let host = match authority.rsplit_once(':') {
        Some((h, port)) if port.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => authority,
    }
    .to_ascii_lowercase();
    host == "localhost"
        || host == "127.0.0.1"
        || host.ends_with(".test")
        || host.ends_with(".localhost")
}

/// Open a local site in the default browser.
#[tauri::command]
fn open_url(app: AppHandle, url: String) -> Result<(), UiError> {
    if !is_local_site(&url) {
        return Err(UiError {
            code: javal_env_core::rpc::code::INVALID_PARAMS,
            message: format!("the app opens only local sites, not `{url}`"),
        });
    }
    app.opener()
        .open_url(&url, None::<&str>)
        .map_err(|e| UiError {
            code: NOT_CONNECTED,
            message: format!("opening {url} in the browser: {e}"),
        })
}

/// The connection state the window shows, kept so a window that loads
/// late can ask for it (`connection_state`) instead of waiting for a change.
#[derive(Debug, Default)]
struct Connection(StdMutex<Option<ConnectionState>>);

impl Connection {
    /// Store and announce a state; repeats are announced only with a new error.
    fn set(&self, app: &AppHandle, next: ConnectionState) {
        let mut cur = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let changed = cur.as_ref().is_none_or(|c| {
            c.connected != next.connected || (next.error.is_some() && c.error != next.error)
        });
        if changed {
            *cur = Some(next.clone());
            let _ = app.emit("daemon://connection", next);
        }
    }

    fn get(&self) -> Option<ConnectionState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[tauri::command]
fn connection_state(conn: tauri::State<'_, Arc<Connection>>) -> Option<ConnectionState> {
    conn.get()
}

/// Follow status and metrics for as long as the app runs, reconnecting
/// (and starting the daemon) when the connection drops.
async fn pump_events(app: AppHandle, conn: Arc<Connection>, target: Target) {
    let mut attempt = 0;
    loop {
        let error = match target.connect().await {
            Ok(mut c) => {
                let end = forward(
                    &mut c,
                    vec![topic::SERVICES.into()],
                    // Not every platform has CPU and memory readings.
                    vec![topic::METRICS.into()],
                    None,
                    || {
                        attempt = 0;
                        conn.set(
                            &app,
                            ConnectionState {
                                connected: true,
                                error: None,
                            },
                        );
                    },
                    |ev| {
                        let _ = app.emit("daemon://event", ev);
                    },
                )
                .await;
                format!("lost the Javal Env service: {end}")
            }
            Err(e) => format!("cannot reach the Javal Env service: {e}"),
        };
        conn.set(
            &app,
            ConnectionState {
                connected: false,
                error: Some(error),
            },
        );
        tokio::time::sleep(backoff(attempt)).await;
        attempt += 1;
    }
}

fn target() -> Result<Target, String> {
    let paths = Paths::from_env().map_err(|e| format!("finding the Javal Env folders: {e}"))?;
    let endpoint = std::env::var("JAVAL_ENV_ENDPOINT")
        .ok()
        .map(Endpoint::new)
        .unwrap_or_else(|| Endpoint::for_paths(&paths));
    // Installed side by side; a dev build without it only connects.
    Ok(Target::new(
        endpoint,
        launch::daemon_next_to_current_exe().ok(),
    ))
}

/// Start the app. Blocks until the last window closes.
pub fn run() {
    let target = match target() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("javal-env-app: {e}");
            std::process::exit(1);
        }
    };
    let conn = Arc::new(Connection::default());
    let result = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(Arc::new(Bridge::new(target.clone())))
        .manage(Logs::default())
        .manage(conn.clone())
        .invoke_handler(tauri::generate_handler![
            rpc,
            follow_log,
            unfollow_log,
            connection_state,
            start_daemon,
            open_url
        ])
        .setup(move |app| {
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(pump_events(handle, conn, target));
            Ok(())
        })
        .run(tauri::generate_context!());
    if let Err(e) = result {
        eprintln!("javal-env-app: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_sites_open() {
        for ok in [
            "http://shop.test/",
            "https://shop.test",
            "http://Shop.TEST:8080/a?b",
            "http://localhost:5173",
            "http://127.0.0.1/x",
            "https://phpmyadmin.localhost#top",
        ] {
            assert!(is_local_site(ok), "{ok}");
        }
        for bad in [
            "https://example.com",
            "http://shop.test.example.com/",
            "http://evil.com/?x=.test",
            "http://shop.test@evil.com/",
            "file:///C:/Windows",
            "javascript:alert(1)",
            "ftp://shop.test",
            "http://shop.test:80x/",
        ] {
            assert!(!is_local_site(bad), "{bad}");
        }
    }
}
