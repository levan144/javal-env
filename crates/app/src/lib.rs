//! The Javal Env desktop app. The window (Svelte, in `app/`) shows what the
//! daemon reports; everything it does goes through the daemon's JSON-RPC
//! API, like the CLI.
//!
//! Window <-> Rust:
//! - command `rpc {method, params}` calls the daemon (allowlisted areas).
//! - command `follow_log {service, lines}` / `unfollow_log {service}`.
//! - event `daemon://event`: service status and metrics, as pushed.
//! - event `daemon://connection`: `{connected, error}` when it changes;
//!   command `connection_state` returns the current one (or null before the
//!   first attempt ends).
//! - event `daemon://log`: `{service, lines}` for followed logs.

pub mod bridge;

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

use bridge::{Bridge, Target, UiError, backoff, forward};
use javal_env_core::ipc::Endpoint;
use javal_env_core::launch;
use javal_env_core::paths::Paths;
use javal_env_core::rpc::{Event, topic};
use serde::Serialize;
use serde_json::Value;
use tauri::async_runtime::JoinHandle;
use tauri::{AppHandle, Emitter};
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

/// Log streams the window follows, by service.
#[derive(Debug, Default)]
struct Logs(StdMutex<HashMap<String, JoinHandle<()>>>);

impl Logs {
    fn replace(&self, service: &str, task: Option<JoinHandle<()>>) {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let old = match task {
            Some(t) => map.insert(service.to_string(), t),
            None => map.remove(service),
        };
        if let Some(old) = old {
            old.abort();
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
) {
    let target = bridge.target().clone();
    let name = service.clone();
    let backlog = lines.unwrap_or(200).min(LOG_BACKLOG_MAX);
    let task = tauri::async_runtime::spawn(async move {
        // Backlog only on the first connection; after a reconnect the
        // window keeps what it has and gets new lines.
        let mut want_backlog = Some(backlog);
        let mut attempt = 0;
        loop {
            if let Ok(mut c) = target.connect().await {
                let end = forward(
                    &mut c,
                    vec![format!("{}{name}", topic::LOGS_PREFIX)],
                    want_backlog.take(),
                    || attempt = 0,
                    |ev| {
                        if let Event::Log { service, lines } = ev {
                            let _ = app.emit("daemon://log", LogBatch { service, lines });
                        }
                    },
                )
                .await;
                warn!(service = %name, error = %end, "log stream ended");
            }
            tokio::time::sleep(backoff(attempt)).await;
            attempt += 1;
        }
    });
    logs.replace(&service, Some(task));
}

#[tauri::command]
fn unfollow_log(logs: tauri::State<'_, Logs>, service: String) {
    logs.replace(&service, None);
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
                    vec![topic::SERVICES.into(), topic::METRICS.into()],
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
    Ok(Target {
        endpoint,
        // Installed side by side; a dev build without it only connects.
        daemon: launch::daemon_next_to_current_exe().ok(),
    })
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
        .manage(Arc::new(Bridge::new(target.clone())))
        .manage(Logs::default())
        .manage(conn.clone())
        .invoke_handler(tauri::generate_handler![
            rpc,
            follow_log,
            unfollow_log,
            connection_state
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
