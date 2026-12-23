//! The Javal Env desktop app. The window (Svelte, in `app/`) shows what the
//! daemon reports; everything it does goes through the daemon's JSON-RPC
//! API, like the CLI.
//!
//! Window <-> Rust:
//! - command `rpc {method, params}` calls the daemon (allowlisted areas).
//! - command `follow_log {service, lines}` returns a follow id;
//!   `unfollow_log {service, id}` ends that follow (and no newer one).
//! - command `start_daemon` starts the daemon after it was stopped;
//!   `restart_daemon` replaces one of another version.
//! - command `take_notice` returns a message from before the page loaded.
//! - command `open_url {url}` opens a local site in the default browser.
//! - commands `desktop_tools` and `open_site {name, tool}` open a site's
//!   folder in the file manager, a terminal or an editor.
//! - event `daemon://event`: service status and metrics, as pushed.
//! - event `daemon://connection`: `{connected, error, other_version}` when it
//!   changes;
//!   command `connection_state` returns the current one (or null before the
//!   first attempt ends).
//! - event `daemon://log`: `{service, lines}` for followed logs;
//!   `daemon://log-error`: `{service, message}` when the daemon refuses one.

pub mod bridge;
pub mod tray;
mod window;

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use bridge::{Bridge, NOT_CONNECTED, StreamEnd, Target, UiError, backoff, forward};
use javal_env_core::ipc::Endpoint;
use javal_env_core::paths::Paths;
use javal_env_core::rpc::{Event, ServicesResult, SitesResult, StatusResult, method, topic};
use javal_env_core::{desktop, launch};
use serde::Serialize;
use serde_json::Value;
use tauri::async_runtime::JoinHandle;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, WindowEvent};
use tauri_plugin_opener::OpenerExt;
use tracing::warn;
use window::Kept;

/// Most log lines sent when a log view opens.
const LOG_BACKLOG_MAX: usize = 2000;

#[derive(Debug, Clone, Serialize)]
struct ConnectionState {
    connected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// Version of the daemon, when it is not this app's.
    #[serde(skip_serializing_if = "Option::is_none")]
    other_version: Option<String>,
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

    /// End every follow: the page is gone.
    fn clear(&self) {
        let mut map = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        for (_, (_, task)) in map.drain() {
            task.abort();
        }
    }
}

#[tauri::command]
async fn rpc(
    bridge: tauri::State<'_, Arc<Bridge>>,
    kept: tauri::State<'_, Kept>,
    method: String,
    params: Option<Value>,
) -> Result<Value, UiError> {
    let _call = kept.call();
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

/// Replace a daemon of another version, left running over an update, with
/// the one that came with this app, and start what ran again.
#[tauri::command]
async fn restart_daemon(
    bridge: tauri::State<'_, Arc<Bridge>>,
    kept: tauri::State<'_, Kept>,
) -> Result<(), UiError> {
    let _call = kept.call();
    let fail = |message: String| UiError {
        code: NOT_CONNECTED,
        message,
    };
    let bad_reply = |e: serde_json::Error| fail(format!("unexpected reply: {e}"));
    if bridge.target().daemon.is_none() {
        return Err(fail(
            "javal-envd is not next to the app, so it cannot be started again".into(),
        ));
    }
    let paths = Paths::from_env().map_err(|e| fail(e.to_string()))?;
    let status = bridge.call(method::STATUS, Value::Null).await?;
    let status: StatusResult = serde_json::from_value(status).map_err(bad_reply)?;
    let list = bridge.call(method::SERVICES_LIST, Value::Null).await?;
    let list: ServicesResult = serde_json::from_value(list).map_err(bad_reply)?;
    bridge.shutdown_daemon().await?;
    launch::wait_stopped(&paths, status.pid)
        .await
        .map_err(|e| fail(e.to_string()))?;
    bridge.target().allow_start();
    bridge.call(method::PING, Value::Null).await?;
    let mut failed = Vec::new();
    for name in bridge::to_start_again(&list.services) {
        let params = serde_json::json!({ "service": name });
        if let Err(e) = bridge.call(method::SERVICES_START, params).await {
            failed.push(format!("{}: {}", tray::service_label(&name), e.message));
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(fail(failed.join("; ")))
    }
}

/// A message from before this page was loaded.
#[tauri::command]
fn take_notice(kept: tauri::State<'_, Kept>) -> Option<window::Notice> {
    kept.listen()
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

/// Whether `url` is a plain `https://` web page (a plugin's homepage): a
/// host, no user name, no spaces or control characters.
fn is_web_page(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    url.len() <= 2048
        && !authority.is_empty()
        && !authority.contains('@')
        && authority
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Open a local site, or a plugin's https homepage, in the default browser.
#[tauri::command]
fn open_url(app: AppHandle, url: String) -> Result<(), UiError> {
    if !is_local_site(&url) && !is_web_page(&url) {
        return Err(UiError {
            code: javal_env_core::rpc::code::INVALID_PARAMS,
            message: format!("the app opens only local sites and https pages, not `{url}`"),
        });
    }
    app.opener()
        .open_url(&url, None::<&str>)
        .map_err(|e| UiError {
            code: NOT_CONNECTED,
            message: format!("opening {url} in the browser: {e}"),
        })
}

/// Programs that can open a site's folder (see [`desktop`]).
#[tauri::command(async)]
fn desktop_tools() -> Vec<desktop::Tool> {
    desktop::tools()
}

/// Open the folder of the site `name` with a tool from [`desktop_tools`].
/// The page names a site, never a path, so it can only open folders the
/// user added.
#[tauri::command]
async fn open_site(
    bridge: tauri::State<'_, Arc<Bridge>>,
    name: String,
    tool: String,
) -> Result<(), UiError> {
    let fail = |message: String| UiError {
        code: javal_env_core::rpc::code::INVALID_PARAMS,
        message,
    };
    let sites = bridge.call(method::SITES_LIST, Value::Null).await?;
    let sites: SitesResult =
        serde_json::from_value(sites).map_err(|e| fail(format!("reading the sites: {e}")))?;
    let site = sites
        .sites
        .into_iter()
        .find(|s| s.name == name && !s.folder.is_empty())
        .ok_or_else(|| fail(format!("no site with a folder named `{name}`")))?;
    tauri::async_runtime::spawn_blocking(move || desktop::open(&tool, Path::new(&site.folder)))
        .await
        .map_err(|e| fail(e.to_string()))?
        .map_err(|e| fail(e.to_string()))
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
async fn pump_events(app: AppHandle, conn: Arc<Connection>, bridge: Arc<Bridge>) {
    let target = bridge.target().clone();
    let tray_services = app.state::<Arc<tray::Services>>().inner().clone();
    let mut attempt = 0;
    loop {
        let error = match target.connect().await {
            Ok(mut c) => {
                let other_version = c
                    .call_as::<StatusResult>(method::STATUS, Value::Null)
                    .await
                    .ok()
                    .map(|s| s.version)
                    .filter(|v| v != javal_env_core::VERSION);
                let end = forward(
                    &mut c,
                    vec![topic::SERVICES.into()],
                    Vec::new(),
                    None,
                    || {
                        attempt = 0;
                        conn.set(
                            &app,
                            ConnectionState {
                                connected: true,
                                error: None,
                                other_version: other_version.clone(),
                            },
                        );
                        load_tray(app.clone(), bridge.clone());
                    },
                    |ev| {
                        match &ev {
                            Event::Service { service } => {
                                if tray_services.update(service) {
                                    refresh_tray(&app);
                                }
                            }
                            Event::Lagged { of } if of != topic::METRICS => {
                                load_tray(app.clone(), bridge.clone())
                            }
                            _ => {}
                        }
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
                other_version: None,
            },
        );
        if tray_services.disconnected() {
            refresh_tray(&app);
        }
        tokio::time::sleep(backoff(attempt)).await;
        attempt += 1;
    }
}

/// Fill the tray's service list from `services.list`.
fn load_tray(app: AppHandle, bridge: Arc<Bridge>) {
    let load = app.state::<Arc<tray::Services>>().begin_load();
    tauri::async_runtime::spawn(async move {
        match bridge.call("services.list", Value::Null).await {
            Ok(v) => match serde_json::from_value::<javal_env_core::rpc::ServicesResult>(v) {
                Ok(r) => {
                    if app
                        .state::<Arc<tray::Services>>()
                        .set_all(load, &r.services)
                    {
                        refresh_tray(&app);
                    }
                }
                Err(e) => warn!(error = %e, "unexpected services.list reply"),
            },
            Err(e) => warn!(error = %e, "tray could not list services"),
        }
    });
}

const TRAY_ID: &str = "main";

/// Rebuild the tray menu from the current service list.
fn refresh_tray(app: &AppHandle) {
    let Some(icon) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    match build_menu(app) {
        Ok(menu) => {
            if let Err(e) = icon.set_menu(Some(menu)) {
                warn!(error = %e, "updating the tray menu");
            }
        }
        Err(e) => warn!(error = %e, "building the tray menu"),
    }
}

fn build_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let menu = Menu::new(app)?;
    for entry in app.state::<Arc<tray::Services>>().entries() {
        match entry {
            tray::Entry::Item { action, label } => menu.append(&MenuItem::with_id(
                app,
                action.id(),
                label,
                true,
                None::<&str>,
            )?)?,
            tray::Entry::Note(text) => {
                menu.append(&MenuItem::new(app, text, false, None::<&str>)?)?
            }
            tray::Entry::Separator => menu.append(&PredefinedMenuItem::separator(app)?)?,
        }
    }
    Ok(menu)
}

/// CPU and memory samples for the window, on their own connection, only
/// while the window is shown: a window hidden in the tray costs the daemon
/// no sampling.
#[derive(Debug, Default)]
struct MetricsFeed(StdMutex<Option<JoinHandle<()>>>);

impl MetricsFeed {
    fn start(&self, app: &AppHandle) {
        let mut task = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if task.is_some() {
            return;
        }
        let app = app.clone();
        let target = app.state::<Arc<Bridge>>().target().clone();
        *task = Some(tauri::async_runtime::spawn(async move {
            let mut attempt = 0;
            loop {
                if let Ok(mut c) = target.connect().await {
                    let end = forward(
                        &mut c,
                        vec![topic::METRICS.into()],
                        Vec::new(),
                        None,
                        || {
                            attempt = 0;
                            // Samples were missed while hidden or
                            // disconnected: the page reloads the history.
                            let _ = app.emit(
                                "daemon://event",
                                Event::Lagged {
                                    of: topic::METRICS.into(),
                                },
                            );
                        },
                        |ev| {
                            let _ = app.emit("daemon://event", ev);
                        },
                    )
                    .await;
                    if let StreamEnd::Refused(_) = end {
                        // No readings on this platform.
                        return;
                    }
                }
                tokio::time::sleep(backoff(attempt)).await;
                attempt += 1;
            }
        }));
    }

    fn stop(&self) {
        if let Some(task) = self.0.lock().unwrap_or_else(|e| e.into_inner()).take() {
            task.abort();
        }
    }
}

fn on_tray_action(app: &AppHandle, action: tray::Action) {
    use tray::Action;
    let (method, params, what) = match action {
        Action::Open => return window::show(app),
        Action::Quit => return quit(app),
        Action::StartDaemon => {
            let bridge = app.state::<Arc<Bridge>>().inner().clone();
            bridge.target().allow_start();
            (
                "daemon.ping",
                Value::Null,
                "starting the Javal Env service".to_string(),
            )
        }
        Action::Start(s) => (
            "services.start",
            serde_json::json!({ "service": s }),
            format!("starting {}", tray::service_label(&s)),
        ),
        Action::Stop(s) => (
            "services.stop",
            serde_json::json!({ "service": s }),
            format!("stopping {}", tray::service_label(&s)),
        ),
    };
    let app = app.clone();
    let bridge = app.state::<Arc<Bridge>>().inner().clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = bridge.call(method, params).await {
            // Bring the window up so the reason is seen; the menu follows
            // the status events.
            window::show_error(&app, format!("{what}: {}", e.message));
        }
    });
}

/// Quit: the daemon shuts down too, stopping its services (databases stay
/// up only with the "keep databases running" setting), then the app exits.
fn quit(app: &AppHandle) {
    let app = app.clone();
    let bridge = app.state::<Arc<Bridge>>().inner().clone();
    tauri::async_runtime::spawn(async move {
        // The daemon answers before it stops its services; do not hang on
        // one that is not there.
        let asked =
            tokio::time::timeout(std::time::Duration::from_secs(3), bridge.shutdown_daemon()).await;
        if !matches!(asked, Ok(Ok(_))) {
            warn!("could not ask the service to stop; quitting anyway");
        }
        app.exit(0);
    });
}

/// Create the tray icon. Returns whether closing the window may hide it
/// there. Not on Linux: the icon is created even on desktops that show no
/// tray (stock GNOME), where a hidden window could not be brought back.
fn create_tray(app: &tauri::App) -> bool {
    let handle = app.handle();
    let built = build_menu(handle).and_then(|menu| {
        let mut b = TrayIconBuilder::with_id(TRAY_ID)
            .tooltip("Javal Env")
            .menu(&menu)
            .show_menu_on_left_click(false)
            .on_menu_event(|app, ev| {
                if let Some(action) = tray::Action::parse(ev.id().as_ref()) {
                    on_tray_action(app, action);
                }
            })
            .on_tray_icon_event(|icon, ev| {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = ev
                {
                    window::show(icon.app_handle());
                }
            });
        if let Some(icon) = handle.default_window_icon() {
            b = b.icon(icon.clone());
        }
        b.build(handle)
    });
    match built {
        Ok(_) => cfg!(not(target_os = "linux")),
        Err(e) => {
            warn!(error = %e, "no tray icon; closing the window quits the app");
            false
        }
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

/// Whether the app was started for its tray icon only, as it is when the
/// user signs in to Windows (the daemon writes that entry).
fn in_tray(args: &[String]) -> bool {
    args.iter().any(|a| a == "--tray")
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
    let bridge = Arc::new(Bridge::new(target));
    let has_tray = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let tray_flag = has_tray.clone();
    let result = tauri::Builder::default()
        // First: a second launch shows this instance's window and exits.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if !in_tray(&args) {
                window::show(app)
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(bridge.clone())
        .manage(Logs::default())
        .manage(conn.clone())
        .manage(Arc::new(tray::Services::default()))
        .manage(MetricsFeed::default())
        .manage(Kept::default())
        .on_window_event(move |window, event| {
            // With a tray the app goes on without its window; quit from the
            // tray. Without one, closing is quitting, so the daemon stops too.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                if tray_flag.load(Ordering::Relaxed) {
                    window::close(window);
                } else {
                    quit(window.app_handle());
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            rpc,
            follow_log,
            unfollow_log,
            connection_state,
            start_daemon,
            restart_daemon,
            take_notice,
            open_url,
            desktop_tools,
            open_site
        ])
        .setup(move |app| {
            has_tray.store(create_tray(app), Ordering::Relaxed);
            let handle = app.handle().clone();
            // Without a tray nothing could open the window later.
            let args: Vec<String> = std::env::args().collect();
            if !(in_tray(&args) && has_tray.load(Ordering::Relaxed)) {
                window::first(&handle)?;
            }
            tauri::async_runtime::spawn(pump_events(handle, conn, bridge));
            Ok(())
        })
        .build(tauri::generate_context!());
    match result {
        Ok(app) => app.run(|_, event| {
            // The closed window was destroyed. Quitting has a code.
            if let RunEvent::ExitRequested {
                api, code: None, ..
            } = event
            {
                api.prevent_exit();
            }
        }),
        Err(e) => {
            eprintln!("javal-env-app: {e}");
            std::process::exit(1);
        }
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
        assert!(is_web_page("https://mailpit.axllent.org/docs?x=1"));
        for bad in [
            "http://example.com",
            "https://",
            "https://u@example.com/",
            "https://exa mple.com/",
            "https://example.com/\n",
            "javascript:alert(1)",
            "file:///C:/Windows",
        ] {
            assert!(!is_web_page(bad), "{bad}");
        }
    }
}
