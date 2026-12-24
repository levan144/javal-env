//! The Javal Env daemon: one long-running process per user that owns all
//! state. GUI, CLI and MCP are thin clients that talk to it over local IPC.

// `unsafe` is denied except in `process`, which wraps OS process APIs.
#![deny(unsafe_code)]

pub mod actions;
mod autostart;
mod backend_tls;
pub mod conns;
pub mod dbadmin;
pub mod dbauth;
pub mod dbdump;
pub mod events;
pub mod held;
pub mod hosts;
pub mod installer;
mod listeners;
pub mod metrics;
pub mod modules;
mod newest;
pub mod ondemand;
mod php;
pub mod phpmyadmin;
pub mod plugin_code;
pub mod plugin_registry;
pub mod plugins;
pub mod process;
pub mod proxy;
pub mod service_version;
pub mod services;
pub mod settings;
pub mod sites;
pub mod supervisor;
pub mod templates;
pub mod tls;
pub mod update;
pub mod web;

use std::sync::Arc;
use std::time::{Duration, Instant};

use javal_env_core::ipc::{IpcError, Listener, ServerStream, read_message, write_message};
use javal_env_core::paths::Paths;
use javal_env_core::rpc::{
    DbCreateParams, DbExportParams, DbImportParams, DbPasswordParams, Event, Id, InstallParams,
    InstallResult, InstalledResult, LogsParams, LogsResult, METRICS_INTERVAL_MS,
    MetricsHistoryParams, MetricsHistoryResult, ModuleParams, ModuleSettingsPatch, ModulesResult,
    NewestParams, Notification, OnDemandParams, PhpInfo, PhpResult, PhpSetParams, PingResult,
    PluginIdParams, PluginInstallLocalParams, PluginInstallParams, PluginRemoveParams,
    PluginSourceAddParams, PluginSourceRemoveParams, PluginSourcesResult, PluginsResult,
    ProxyStatus, RemoveParams, Request, Response, RpcError, RunActionParams, ServiceParams,
    ServiceVersionParams, ServicesResult, SettingsPatch, SiteAddParams, SiteConfig,
    SiteCreateParams, SiteDetectParams, SiteInfo, SiteParams, SiteRemoved, SiteRoutesParams,
    SiteRulesParams, SiteUpdateParams, SitesResult, StatusResult, ToolFilter, TopicsParams,
    TopicsResult, code, method,
};
use javal_env_core::site;
use plugin_code::Preparation;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::path::PathBuf;
use supervisor::{ServiceSpec, Status, Supervisor};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::{Mutex, RwLock, watch};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

/// Shared, read-mostly daemon state.
#[derive(Debug)]
pub struct State {
    started: Instant,
    endpoint: String,
    paths: Paths,
    /// The shim executable copied into the shims folder; `None` when it was
    /// not found next to the daemon.
    shim_exe: Option<PathBuf>,
    shutdown: watch::Sender<bool>,
    /// Installs, removals and module switches run one at a time so two
    /// clients cannot race on the same folders.
    changes: Mutex<()>,
    /// Held while the installer of a newer version is downloaded; when it
    /// was started.
    updating: Mutex<Option<Instant>>,
    /// Read by requests that no update may cut short (see [`is_long_work`]),
    /// written while an installer is about to stop this daemon.
    long_work: Arc<RwLock<()>>,
    supervisor: Arc<Supervisor>,
    /// CPU and memory sampling (runs only while followed).
    metrics: Arc<metrics::Metrics>,
    /// Where the hosts helper listens (tests turn it off).
    helper: std::sync::Mutex<hosts::Helper>,
    /// Front proxy on 80/443; listens only while a site server runs behind it.
    proxy: proxy::FrontProxy,
    /// Ports of sleeping on-demand services, held to wake them.
    held: held::HeldPorts,
    /// Services that nothing may wake for now (an action needs them stopped).
    kept_asleep: std::sync::Mutex<Vec<String>>,
    /// This state, for tasks that outlive a request (the idle watch).
    me: std::sync::Weak<State>,
    /// Whether the on-demand idle watch runs.
    idle_watch: std::sync::atomic::AtomicBool,
    /// How long a "minute" of idle time is (tests shorten it).
    idle_minute: std::sync::Mutex<Duration>,
}

impl State {
    pub fn new(endpoint: String, paths: Paths, shim_exe: Option<PathBuf>) -> Arc<Self> {
        let (shutdown, _) = watch::channel(false);
        Arc::new_cyclic(|me| {
            let proxy = proxy::FrontProxy::default();
            // One waker, so a request and a connection share a start.
            let waker = Arc::new(ondemand::DaemonWaker::new(me.clone()));
            proxy.set_waker(waker.clone());
            Self {
                started: Instant::now(),
                endpoint,
                paths,
                shim_exe,
                shutdown,
                changes: Mutex::new(()),
                updating: Mutex::new(None),
                long_work: Arc::default(),
                supervisor: Arc::new(Supervisor::default()),
                metrics: Arc::new(metrics::Metrics::default()),
                helper: std::sync::Mutex::new(hosts::Helper::system()),
                proxy,
                held: held::HeldPorts::new(waker),
                kept_asleep: std::sync::Mutex::default(),
                me: me.clone(),
                idle_watch: std::sync::atomic::AtomicBool::new(false),
                idle_minute: std::sync::Mutex::new(Duration::from_secs(60)),
            }
        })
    }

    /// Make an idle "minute" of on-demand services this long (tests).
    pub fn set_idle_minute(&self, minute: Duration) {
        *self.idle_minute.lock().unwrap_or_else(|e| e.into_inner()) = minute;
    }

    fn idle_minute(&self) -> Duration {
        *self.idle_minute.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Never talk to the machine's hosts helper (tests, so they cannot touch
    /// a developer's real hosts entries).
    pub fn disable_hosts_helper(&self) {
        *self.helper.lock().unwrap_or_else(|e| e.into_inner()) = hosts::Helper::none();
    }

    fn helper(&self) -> hosts::Helper {
        self.helper
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The service supervisor (tests start services through it directly).
    pub fn supervisor(&self) -> &Supervisor {
        &self.supervisor
    }

    /// Ask the daemon to stop accepting work and exit.
    pub fn request_shutdown(&self) {
        let _ = self.shutdown.send(true);
    }

    fn shutdown_signal(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }
}

/// How long open connections get to finish their current reply on shutdown.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// [`serve_with`] nobody waiting yet.
pub async fn serve(listener: Listener, state: Arc<State>) -> Result<(), IpcError> {
    serve_with(listener, Vec::new(), state).await
}

/// Answer the clients in `early`, which connected before the daemon was
/// ready, and accept connections until shutdown is requested; then close
/// every connection and release the endpoint.
pub async fn serve_with(
    mut listener: Listener,
    early: Vec<ServerStream>,
    state: Arc<State>,
) -> Result<(), IpcError> {
    let mut stop = state.shutdown_signal();
    let mut connections = JoinSet::new();
    // Before any request: a start must see databases already running.
    let adopted = services::adopt_running(&state.paths, &state.supervisor).await;
    if !adopted.is_empty() {
        info!(services = ?adopted, "took over services left running");
    }
    info!(endpoint = %state.endpoint, "daemon listening");
    for stream in early {
        connections.spawn(handle_connection(stream, state.clone()));
    }
    // Line up the hosts file once; later syncs follow site changes.
    let paths = state.paths.clone();
    let startup = state.clone();
    tokio::spawn(async move {
        let guard = startup.changes.lock().await;
        let st = hosts::sync(&paths, &startup.helper()).await;
        if st.supported && !st.helper {
            info!(reason = ?st.warnings, "site names not synced to the hosts file");
        }
        // App sites need the front proxy from the start.
        for p in sync_proxy(&startup).await {
            warn!(problem = %p, "front proxy at startup");
        }
        for p in ondemand::sync_ports(&startup).await {
            warn!(problem = %p, "on-demand services at startup");
        }
        drop(guard);
        update::start_again(&startup).await;
    });
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok(stream) => {
                        connections.spawn(handle_connection(stream, state.clone()));
                    }
                    Err(e) => warn!(error = %e, "accept failed"),
                }
                // Reap finished connections so the set does not grow.
                while connections.try_join_next().is_some() {}
            }
            _ = stop.wait_for(|s| *s) => break,
        }
    }
    info!("daemon stopping");
    // Stop accepting first, then let connections finish their last reply.
    drop(listener);
    let drained = tokio::time::timeout(SHUTDOWN_GRACE, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        connections.shutdown().await;
    }
    update::before_stop(&state).await;
    // Nothing may wake a service that is about to stop for good.
    state.held.close().await;
    let keep = settings::keep_databases_running(&state.paths);
    state.supervisor.stop_all(keep).await;
    state.proxy.stop().await;
    Ok(())
}

async fn handle_connection(stream: ServerStream, state: Arc<State>) {
    if let Err(e) = handle_stream(stream, state).await {
        debug!(error = %e, "connection ended with error");
    }
}

/// Serve one client: read requests, answer each in order.
pub async fn handle_stream<S>(stream: S, state: Arc<State>) -> Result<(), IpcError>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let (read, mut write) = tokio::io::split(stream);
    // Requests are read in their own task: a read is not cancel-safe (a
    // half-read line would be lost), and the loop below also waits for
    // events. One message at a time, so a client cannot queue up work.
    let (req_tx, mut requests) = tokio::sync::mpsc::channel(1);
    let reader = tokio::spawn(async move {
        let mut read = BufReader::new(read);
        loop {
            let next: Result<Option<Value>, IpcError> = read_message(&mut read).await;
            let end = !matches!(next, Ok(Some(_)) | Err(IpcError::Json(_)));
            if req_tx.send(next).await.is_err() || end {
                return;
            }
        }
    });
    let _reader = AbortOnDrop(reader);
    let mut stop = state.shutdown_signal();
    // Events for this connection; written between replies.
    let (tx, mut events) = tokio::sync::mpsc::channel::<Event>(EVENT_QUEUE);
    let mut subs = events::Subscriptions::new(tx);
    loop {
        // Replies are written before this point, so a client that asked for
        // shutdown still gets its answer before the connection closes.
        let next = tokio::select! {
            next = requests.recv() => Incoming::Message(next.unwrap_or(Ok(None))),
            Some(ev) = events.recv() => Incoming::Event(ev),
            _ = stop.wait_for(|s| *s) => return Ok(()),
        };
        let next = match next {
            Incoming::Message(m) => m,
            Incoming::Event(ev) => {
                match Notification::event(&ev) {
                    Ok(n) => write_message(&mut write, &n).await?,
                    Err(e) => warn!(error = %e, "could not encode event"),
                }
                continue;
            }
        };
        let raw: Value = match next {
            Ok(Some(v)) => v,
            Ok(None) => return Ok(()),
            Err(IpcError::Json(e)) => {
                let resp = Response::err(None, RpcError::new(code::PARSE_ERROR, e.to_string()));
                write_message(&mut write, &resp).await?;
                continue;
            }
            Err(e) => return Err(e),
        };
        let resp = match serde_json::from_value::<Request>(raw) {
            Ok(req) if req.method == method::EVENTS_SUBSCRIBE => {
                subscribe(req, &state, &mut subs, true).await
            }
            Ok(req) if req.method == method::EVENTS_UNSUBSCRIBE => {
                subscribe(req, &state, &mut subs, false).await
            }
            Ok(req) => dispatch(req, &state).await,
            Err(e) => Response::err(None, RpcError::new(code::INVALID_REQUEST, e.to_string())),
        };
        write_message(&mut write, &resp).await?;
    }
}

/// Ends a task when dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// What woke a connection up.
enum Incoming {
    Message(Result<Option<Value>, IpcError>),
    Event(Event),
}

/// Events a connection may have waiting before the daemon stops reading
/// sources for it (status changes then arrive as `lagged`).
const EVENT_QUEUE: usize = 256;

/// `events.subscribe` / `events.unsubscribe`, which belong to one
/// connection and so are not in [`dispatch`].
async fn subscribe(
    req: Request,
    state: &Arc<State>,
    subs: &mut events::Subscriptions,
    on: bool,
) -> Response {
    if req.jsonrpc != "2.0" {
        return Response::err(
            Some(req.id),
            RpcError::new(code::INVALID_REQUEST, "jsonrpc must be \"2.0\""),
        );
    }
    let p = match params::<TopicsParams>(req.params) {
        Ok(p) => p,
        Err(e) => return Response::err(Some(req.id), e),
    };
    let done = if on {
        subs.subscribe(state, &p.topics, p.log_lines.unwrap_or(0))
    } else {
        subs.unsubscribe(&p.topics);
        Ok(())
    };
    match done.and_then(|()| {
        to_value(TopicsResult {
            topics: subs.topics(),
        })
    }) {
        Ok(v) => Response::ok(req.id, v),
        Err(e) => Response::err(Some(req.id), e),
    }
}

/// Methods after which other services may be on demand, or other ports
/// theirs (starts, stops and `services.set_on_demand` see to it themselves).
fn may_change_ports(method: &str) -> bool {
    matches!(
        method,
        method::MODULES_ENABLE
            | method::MODULES_DISABLE
            | method::MODULES_SET_SETTINGS
            | method::PLUGINS_INSTALL
            | method::PLUGINS_INSTALL_LOCAL
            | method::PLUGINS_UPDATE
            | method::PLUGINS_REMOVE
            | method::SERVICES_SET_VERSION
            | method::VERSIONS_INSTALL
            | method::VERSIONS_REMOVE
    )
}

/// Route one request to its handler.
pub async fn dispatch(req: Request, state: &State) -> Response {
    let sync = may_change_ports(&req.method);
    let long = is_long_work(&req.method).then(|| state.long_work.try_read());
    if matches!(long, Some(Err(_))) {
        let why = "an update of Javal Env is being installed; try again after it";
        return Response::err(Some(req.id), RpcError::new(code::INSTALL_FAILED, why));
    }
    let resp = handle(req, state).await;
    // Also after a failure, which may have stopped a service first.
    if sync {
        let _guard = state.changes.lock().await;
        for p in ondemand::sync_ports(state).await {
            warn!(problem = %p, "on-demand services after a change");
        }
    }
    resp
}

/// Requests that leave something half done when the daemon stops meanwhile.
fn is_long_work(m: &str) -> bool {
    matches!(
        m,
        method::DB_EXPORT | method::DB_IMPORT | method::SITES_CREATE | method::MODULES_RUN_ACTION
    )
}

async fn handle(req: Request, state: &State) -> Response {
    if req.jsonrpc != "2.0" {
        return Response::err(
            Some(req.id),
            RpcError::new(code::INVALID_REQUEST, "jsonrpc must be \"2.0\""),
        );
    }
    debug!(method = %req.method, "request");
    let result = match req.method.as_str() {
        method::PING => to_value(PingResult {
            version: javal_env_core::VERSION.into(),
        }),
        method::STATUS => to_value(StatusResult {
            version: javal_env_core::VERSION.into(),
            pid: std::process::id(),
            uptime_secs: state.started.elapsed().as_secs(),
            endpoint: state.endpoint.clone(),
            data_dir: state.paths.data_dir().display().to_string(),
        }),
        method::SHUTDOWN => {
            state.request_shutdown();
            Ok(Value::Null)
        }
        method::VERSIONS_INSTALLED => match params::<ToolFilter>(req.params) {
            Ok(p) => {
                let paths = state.paths.clone();
                blocking(move || installer::installed(&paths, p.tool.as_deref()))
                    .await
                    .and_then(|versions| to_value(InstalledResult { versions }))
            }
            Err(e) => Err(e),
        },
        method::APP_NEWEST => match params::<NewestParams>(req.params) {
            Ok(p) => {
                let paths = state.paths.clone();
                blocking(move || newest::get(&paths, p.refresh))
                    .await
                    .and_then(to_value)
            }
            Err(e) => Err(e),
        },
        method::APP_UPDATE => update::install(state).await.and_then(to_value),
        method::VERSIONS_AVAILABLE => match params::<ToolFilter>(req.params) {
            Ok(p) => {
                let paths = state.paths.clone();
                blocking(move || installer::available(&paths, p.tool.as_deref()))
                    .await
                    .and_then(to_value)
            }
            Err(e) => Err(e),
        },
        method::VERSIONS_INSTALL => match params::<InstallParams>(req.params) {
            Ok(p) => {
                let _guard = state.changes.lock().await;
                let paths = state.paths.clone();
                let shim = state.shim_exe.clone();
                let r = blocking(move || {
                    let r = installer::install(&paths, &p.tool, p.version.as_deref())?;
                    modules::sync_shims_or_warn(&paths, shim.as_deref());
                    Ok(r)
                })
                .await;
                match r {
                    Ok(r) => turn_on_installed(state, r).await.and_then(to_value),
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        },
        method::VERSIONS_REMOVE => match params::<RemoveParams>(req.params) {
            Ok(p) => {
                let _guard = state.changes.lock().await;
                let dir = state.paths.versions_dir().join(&p.tool).join(&p.version);
                let busy = state.supervisor.using_dir(&dir).await;
                if !busy.is_empty() {
                    return respond(
                        req.id,
                        Err(RpcError::new(
                            code::INVALID_PARAMS,
                            format!(
                                "{} {} is in use by {}; stop it first",
                                p.tool,
                                p.version,
                                busy.join(", ")
                            ),
                        )),
                    );
                }
                if let Some(why) = php::extension_in_use(&state.paths, &p.tool, &p.version) {
                    return respond(req.id, Err(RpcError::new(code::INVALID_PARAMS, why)));
                }
                let paths = state.paths.clone();
                let shim = state.shim_exe.clone();
                let tool = p.tool.clone();
                let r = blocking(move || {
                    installer::remove(&paths, &p.tool, &p.version)?;
                    modules::sync_shims_or_warn(&paths, shim.as_deref());
                    Ok(())
                })
                .await;
                if r.is_ok() {
                    after_tool_change(state, &tool).await;
                }
                r.map(|()| Value::Null)
            }
            Err(e) => Err(e),
        },
        method::MODULES_LIST => {
            let paths = state.paths.clone();
            blocking(move || modules::list(&paths))
                .await
                .and_then(|modules| to_value(ModulesResult { modules }))
        }
        method::MODULES_ENABLE | method::MODULES_DISABLE => {
            let on = req.method == method::MODULES_ENABLE;
            match params::<ModuleParams>(req.params) {
                Ok(p) => {
                    let _guard = state.changes.lock().await;
                    switch_module(state, p.module, on).await.and_then(to_value)
                }
                Err(e) => Err(e),
            }
        }
        method::SERVICES_LIST => services::list(&state.paths, &state.supervisor)
            .await
            .map_err(rpc_err)
            .and_then(|mut services| {
                for s in &mut services {
                    ondemand::note_held(state, s);
                }
                to_value(ServicesResult { services })
            }),
        method::PHP_LIST => {
            let paths = state.paths.clone();
            blocking(move || php::list(&paths))
                .await
                .and_then(|versions| to_value(PhpResult { versions }))
        }
        method::PHP_SET => match params::<PhpSetParams>(req.params) {
            Ok(p) => set_php(state, p).await.and_then(to_value),
            Err(e) => Err(e),
        },
        method::SERVICES_START | method::SERVICES_STOP | method::SERVICES_RESTART => {
            match params::<ServiceParams>(req.params) {
                Ok(p) => service_action(state, &req.method, &p.service)
                    .await
                    .and_then(to_value),
                Err(e) => Err(e),
            }
        }
        method::SERVICES_LOGS => match params::<LogsParams>(req.params) {
            Ok(p) => {
                let paths = state.paths.clone();
                blocking(move || services::logs(&paths, &p))
                    .await
                    .and_then(|lines| to_value(LogsResult { lines }))
            }
            Err(e) => Err(e),
        },
        method::METRICS_HISTORY => match params::<MetricsHistoryParams>(req.params) {
            Ok(p) => to_value(MetricsHistoryResult {
                interval_ms: METRICS_INTERVAL_MS,
                samples: state.metrics.history(p.service.as_deref()),
            }),
            Err(e) => Err(e),
        },
        method::SITES_LIST => {
            let paths = state.paths.clone();
            blocking(move || sites::list(&paths))
                .await
                .and_then(|sites| to_value(SitesResult { sites }))
        }
        method::SITES_DETECT => match params::<SiteDetectParams>(req.params) {
            Ok(p) => blocking(move || sites::detect(&p.folder))
                .await
                .and_then(to_value),
            Err(e) => Err(e),
        },
        method::SITES_ADD => match params::<SiteAddParams>(req.params) {
            Ok(p) => save_site(state, move |paths| sites::add(paths, p))
                .await
                .and_then(to_value),
            Err(e) => Err(e),
        },
        method::SITES_TEMPLATES => {
            let paths = state.paths.clone();
            blocking(move || templates::list(&paths))
                .await
                .and_then(to_value)
        }
        method::SITES_CREATE => match params::<SiteCreateParams>(req.params) {
            Ok(p) => templates::create(state, p).await.and_then(to_value),
            Err(e) => Err(e),
        },
        method::SITES_UPDATE => match params::<SiteUpdateParams>(req.params) {
            Ok(p) => save_site(state, move |paths| sites::update(paths, p))
                .await
                .and_then(to_value),
            Err(e) => Err(e),
        },
        method::SITES_REMOVE => match params::<SiteParams>(req.params) {
            Ok(p) => {
                let _guard = state.changes.lock().await;
                let paths = state.paths.clone();
                match blocking(move || sites::remove(&paths, &p.name)).await {
                    // The site is gone either way; problems are warnings.
                    Ok(()) => {
                        let warnings = apply_sites(state).await;
                        // Drops the name; nothing to say if the helper is absent.
                        hosts::sync(&state.paths, &state.helper()).await;
                        to_value(SiteRemoved { warnings })
                    }
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        },
        method::SERVICES_SET_VERSION => match params::<ServiceVersionParams>(req.params) {
            Ok(p) => set_service_version(state, p).await.and_then(to_value),
            Err(e) => Err(e),
        },
        method::SERVICES_SET_ON_DEMAND => match params::<OnDemandParams>(req.params) {
            Ok(p) => set_on_demand(state, p).await.and_then(to_value),
            Err(e) => Err(e),
        },
        method::SITES_SET_ROUTES => match params::<SiteRoutesParams>(req.params) {
            Ok(p) => {
                let _guard = state.changes.lock().await;
                let paths = state.paths.clone();
                match blocking(move || sites::set_routes(&paths, &p.name, p.routes)).await {
                    // Only the proxy reads path rules; servers are untouched.
                    Ok(mut info) => {
                        info.warnings.extend(sync_proxy(state).await);
                        to_value(info)
                    }
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        },
        method::SITES_CONFIG => match params::<SiteParams>(req.params) {
            Ok(p) => {
                let paths = state.paths.clone();
                blocking(move || sites::config(&paths, &p.name))
                    .await
                    .and_then(to_value)
            }
            Err(e) => Err(e),
        },
        method::SITES_SET_CONFIG => match params::<SiteRulesParams>(req.params) {
            Ok(p) => set_site_config(state, p).await.and_then(to_value),
            Err(e) => Err(e),
        },
        method::HOSTS_STATUS => to_value(hosts::current(&state.paths, &state.helper()).await),
        method::HOSTS_SYNC => {
            let _guard = state.changes.lock().await;
            to_value(hosts::sync(&state.paths, &state.helper()).await)
        }
        method::HOSTS_LEAVE => {
            let last = {
                let _guard = state.changes.lock().await;
                hosts::leave(&state.paths, &state.helper()).await
            };
            let paths = state.paths.clone();
            let removed = if last {
                blocking(move || hosts::run_installer(&paths, false)).await
            } else {
                Ok(())
            };
            match removed {
                Ok(()) => to_value(hosts::current(&state.paths, &state.helper()).await),
                Err(e) => Err(e),
            }
        }
        method::HELPER_INSTALL | method::HELPER_UNINSTALL => {
            let install = req.method == method::HELPER_INSTALL;
            // Waits for the user to answer the admin prompt.
            let paths = state.paths.clone();
            match blocking(move || hosts::run_installer(&paths, install)).await {
                Ok(()) if install => {
                    // The service needs a moment to open its pipe.
                    let _guard = state.changes.lock().await;
                    let helper = state.helper();
                    let mut st = hosts::sync(&state.paths, &helper).await;
                    for _ in 0..20 {
                        if st.helper {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        st = hosts::sync(&state.paths, &helper).await;
                    }
                    to_value(st)
                }
                Ok(()) => to_value(hosts::current(&state.paths, &state.helper()).await),
                Err(e) => Err(e),
            }
        }
        method::DB_CREDENTIALS => match params::<ServiceParams>(req.params) {
            Ok(p) => {
                let paths = state.paths.clone();
                blocking(move || dbauth::credentials(&paths, &p.service))
                    .await
                    .and_then(to_value)
            }
            Err(e) => Err(e),
        },
        // Like starts and stops, so a first start that is creating the
        // data folder (and choosing its password) never races a change.
        method::DB_SET_PASSWORD => match params::<DbPasswordParams>(req.params) {
            Ok(p) => {
                let guard = state.changes.lock().await;
                // Before the first start the password is only kept.
                let has_data = services::state_dir(&state.paths, &p.service)
                    .join("data")
                    .exists();
                let woken = if has_data {
                    wake_database(state, &guard, &p.service).await
                } else {
                    Ok(())
                };
                match woken {
                    Ok(()) => dbadmin::set_password(&state.paths, &state.supervisor, p)
                        .await
                        .map_err(rpc_err)
                        .and_then(to_value),
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        },
        method::DB_CREATE => match params::<DbCreateParams>(req.params) {
            Ok(p) => {
                let guard = state.changes.lock().await;
                match wake_database(state, &guard, &p.service).await {
                    Ok(()) => dbadmin::create(&state.paths, &state.supervisor, p)
                        .await
                        .map_err(rpc_err)
                        .and_then(to_value),
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        },
        // These can take long, so they hold no lock: other changes go on.
        method::DB_LIST => match params::<ServiceParams>(req.params) {
            Ok(p) => match wake_unlocked(state, &p.service).await {
                Ok(()) => dbdump::list(&state.paths, &state.supervisor, &p.service)
                    .await
                    .map_err(rpc_err)
                    .and_then(to_value),
                Err(e) => Err(e),
            },
            Err(e) => Err(e),
        },
        method::DB_EXPORT => match params::<DbExportParams>(req.params) {
            Ok(p) => match wake_unlocked(state, &p.service).await {
                Ok(()) => dbdump::export(&state.paths, &state.supervisor, p)
                    .await
                    .map_err(rpc_err)
                    .and_then(to_value),
                Err(e) => Err(e),
            },
            Err(e) => Err(e),
        },
        method::DB_IMPORT => match params::<DbImportParams>(req.params) {
            Ok(p) => match wake_unlocked(state, &p.service).await {
                Ok(()) => dbdump::import(&state.paths, &state.supervisor, p)
                    .await
                    .map_err(rpc_err)
                    .and_then(to_value),
                Err(e) => Err(e),
            },
            Err(e) => Err(e),
        },
        method::SETTINGS_GET => {
            let paths = state.paths.clone();
            blocking(move || settings::get(&paths))
                .await
                .and_then(to_value)
        }
        method::SETTINGS_SET => match params::<SettingsPatch>(req.params) {
            Ok(p) => set_settings(state, p).await.and_then(to_value),
            Err(e) => Err(e),
        },
        method::PROXY_STATUS => proxy_status(state).await.and_then(to_value),
        method::PLUGINS_LIST => {
            let paths = state.paths.clone();
            blocking(move || plugins::list(&paths))
                .await
                .and_then(|plugins| to_value(PluginsResult { plugins }))
        }
        method::PLUGINS_INSTALL_LOCAL => match params::<PluginInstallLocalParams>(req.params) {
            Ok(p) => install_plugin(state, PluginFrom::Local(PathBuf::from(p.path), p.expected))
                .await
                .and_then(to_value),
            Err(e) => Err(e),
        },
        method::PLUGINS_REMOVE => match params::<PluginRemoveParams>(req.params) {
            Ok(p) => {
                let _guard = state.changes.lock().await;
                let paths = state.paths.clone();
                let id = p.id.clone();
                match blocking(move || plugins::service_names(&paths, &id)).await {
                    Ok(services) => {
                        let pages_before = web_pages(state).await;
                        let had_pages = pages_before.iter().any(|pg| pg.module == p.id);
                        for s in &services {
                            state.supervisor.stop(s).await;
                        }
                        let paths = state.paths.clone();
                        let shim = state.shim_exe.clone();
                        let r = blocking(move || {
                            plugins::remove(&paths, shim.as_deref(), &p.id, p.purge, &services)
                        })
                        .await;
                        // Its services stopped even if the removal failed.
                        if had_pages || web_pages(state).await != pages_before {
                            web_pages_changed(state).await;
                        }
                        r.and_then(to_value)
                    }
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        },
        method::PLUGINS_AVAILABLE => {
            let paths = state.paths.clone();
            blocking(move || plugin_registry::available(&paths))
                .await
                .and_then(to_value)
        }
        method::PLUGINS_INSTALL => match params::<PluginInstallParams>(req.params) {
            Ok(p) => {
                let paths = state.paths.clone();
                match blocking(move || {
                    plugin_registry::fetch(&paths, &p.id, p.version.as_deref(), p.source.as_deref())
                })
                .await
                {
                    Ok(pkg) => install_plugin(state, PluginFrom::Registry(pkg))
                        .await
                        .and_then(to_value),
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        },
        method::PLUGINS_UPDATE => match params::<PluginIdParams>(req.params) {
            Ok(p) => {
                let paths = state.paths.clone();
                let id = p.id.clone();
                match blocking(move || plugin_registry::fetch_update(&paths, &id)).await {
                    Ok(Some(pkg)) => install_plugin(state, PluginFrom::Registry(pkg))
                        .await
                        .and_then(to_value),
                    Ok(None) => {
                        let paths = state.paths.clone();
                        blocking(move || plugins::list(&paths))
                            .await
                            .and_then(|all| {
                                let mut info =
                                    all.into_iter().find(|i| i.id == p.id).ok_or_else(|| {
                                        rpc_err(installer::InstallError::NotFound(format!(
                                            "plugin {} is not installed",
                                            p.id
                                        )))
                                    })?;
                                info.warnings.push("already the newest version".to_owned());
                                to_value(info)
                            })
                    }
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(e),
        },
        method::PLUGINS_SOURCES_LIST => {
            let paths = state.paths.clone();
            blocking(move || plugin_registry::sources(&paths))
                .await
                .and_then(|sources| to_value(PluginSourcesResult { sources }))
        }
        method::PLUGINS_SOURCES_ADD => match params::<PluginSourceAddParams>(req.params) {
            Ok(p) => {
                let _guard = state.changes.lock().await;
                let paths = state.paths.clone();
                blocking(move || plugin_registry::add_source(&paths, &p))
                    .await
                    .and_then(|sources| to_value(PluginSourcesResult { sources }))
            }
            Err(e) => Err(e),
        },
        method::PLUGINS_SOURCES_REMOVE => match params::<PluginSourceRemoveParams>(req.params) {
            Ok(p) => {
                let _guard = state.changes.lock().await;
                let paths = state.paths.clone();
                blocking(move || plugin_registry::remove_source(&paths, &p.source))
                    .await
                    .and_then(|sources| to_value(PluginSourcesResult { sources }))
            }
            Err(e) => Err(e),
        },
        method::PLUGINS_INSPECT_LOCAL => match params::<PluginInstallLocalParams>(req.params) {
            Ok(p) => {
                let paths = state.paths.clone();
                blocking(move || plugins::inspect_local(&paths, &PathBuf::from(p.path)))
                    .await
                    .and_then(to_value)
            }
            Err(e) => Err(e),
        },
        method::MODULES_SETTINGS => match params::<ModuleParams>(req.params) {
            Ok(p) => {
                let paths = state.paths.clone();
                blocking(move || plugins::settings(&paths, &p.module))
                    .await
                    .and_then(to_value)
            }
            Err(e) => Err(e),
        },
        method::MODULES_SET_SETTINGS => match params::<ModuleSettingsPatch>(req.params) {
            Ok(p) => set_module_settings(state, p).await.and_then(to_value),
            Err(e) => Err(e),
        },
        method::MODULES_ACTIONS => match params::<ModuleParams>(req.params) {
            Ok(p) => {
                let paths = state.paths.clone();
                blocking(move || actions::list(&paths, &p.module))
                    .await
                    .and_then(to_value)
            }
            Err(e) => Err(e),
        },
        method::MODULES_RUN_ACTION => match params::<RunActionParams>(req.params) {
            Ok(p) => actions::run(state, p)
                .await
                .map_err(rpc_err)
                .and_then(to_value),
            Err(e) => Err(e),
        },
        method::TLS_STATUS => {
            let paths = state.paths.clone();
            blocking(move || Ok(tls::status(&paths)))
                .await
                .and_then(to_value)
        }
        method::TLS_TRUST | method::TLS_UNTRUST => {
            let paths = state.paths.clone();
            let add = req.method == method::TLS_TRUST;
            // certutil waits for the user to answer Windows' dialog.
            match blocking(move || {
                if add {
                    tls::trust(&paths)
                } else {
                    tls::untrust(&paths)
                }
            })
            .await
            {
                Ok(mut st) => {
                    if add {
                        // trust may have created or renewed the CA: reissue
                        // site certificates and reload a running server.
                        let _guard = state.changes.lock().await;
                        st.warnings.extend(apply_sites(state).await);
                    }
                    to_value(st)
                }
                Err(e) => Err(e),
            }
        }
        other => Err(RpcError::new(
            code::METHOD_NOT_FOUND,
            format!("unknown method `{other}`"),
        )),
    };
    respond(req.id, result)
}

fn rpc_err(e: installer::InstallError) -> RpcError {
    RpcError::new(e.code(), e.to_string())
}

/// Add or change a site with `save`, then bring the web servers, the front
/// proxy and the hosts file in line. The site is saved even when that part
/// has problems; they come back as warnings.
async fn save_site(
    state: &State,
    save: impl FnOnce(&Paths) -> Result<SiteInfo, installer::InstallError> + Send + 'static,
) -> Result<SiteInfo, RpcError> {
    let _guard = state.changes.lock().await;
    let paths = state.paths.clone();
    let mut info = blocking(move || save(&paths)).await?;
    info.warnings.extend(apply_sites(state).await);
    let st = hosts::sync(&state.paths, &state.helper()).await;
    info.warnings.extend(hosts::site_warning(&st, &info.domain));
    Ok(info)
}

/// Web servers that serve sites (and so need the PHP pools).
const SITE_SERVERS: &[&str] = javal_env_core::site::SERVERS;

/// Services among `names` that are running now.
async fn running_of(state: &State, names: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for n in names {
        if matches!(state.supervisor.status(n).await, Status::Running { .. }) {
            out.push(n.clone());
        }
    }
    out
}

/// Where a plugin is installed from.
enum PluginFrom {
    /// A folder on this computer (unsigned, for plugin authors), with what
    /// the user reviewed.
    Local(PathBuf, Option<javal_env_core::rpc::PluginExpected>),
    /// A downloaded and verified registry package.
    Registry(plugin_registry::Package),
}

/// Install or update a plugin. Services of an older copy are stopped first
/// and started again afterwards.
async fn install_plugin(
    state: &State,
    from: PluginFrom,
) -> Result<javal_env_core::rpc::PluginInfo, RpcError> {
    // Compiling can take seconds: done before other changes have to wait.
    let paths = state.paths.clone();
    let from = blocking(move || {
        match &from {
            PluginFrom::Local(src, _) if src.is_absolute() => {
                plugins::compile_code(&paths, src, false)?;
            }
            // Refused below.
            PluginFrom::Local(..) => {}
            PluginFrom::Registry(pkg) => {
                plugins::compile_code(&paths, &pkg.dir, pkg.meta.is_official())?;
            }
        }
        Ok(from)
    })
    .await?;
    let guard = state.changes.lock().await;
    let pages_before = web_pages(state).await;
    let paths = state.paths.clone();
    let (old, m, from) = blocking(move || {
        let (m, _) = match &from {
            PluginFrom::Local(src, _) => plugins::check_local(&paths, src)?,
            PluginFrom::Registry(pkg) => plugins::check_dir(&paths, &pkg.dir, &pkg.meta)?,
        };
        let old = match plugins::service_names(&paths, &m.id) {
            Ok(names) => names,
            Err(installer::InstallError::NotFound(_)) => Vec::new(),
            Err(e) => return Err(e),
        };
        Ok((old, m, from))
    })
    .await?;
    let was_running = running_of(state, &old).await;
    for s in &old {
        state.supervisor.stop(s).await;
    }
    let paths = state.paths.clone();
    let shim = state.shim_exe.clone();
    let result = blocking(move || match from {
        PluginFrom::Local(src, expected) => {
            plugins::install_local(&paths, shim.as_deref(), &src, expected.as_ref())
        }
        PluginFrom::Registry(pkg) => {
            let mut meta = pkg.meta.clone();
            meta.installed_at = plugins::now_secs();
            plugins::install_dir(&paths, shim.as_deref(), &pkg.dir, meta)
        }
    })
    .await;
    if web_pages(state).await != pages_before {
        web_pages_changed(state).await;
    }
    drop(guard);
    if was_running.is_empty() {
        return result;
    }
    // Start again what ran before: on success the new copy's services with
    // the same names, plus services it added; on failure the old copy,
    // which was put back.
    let to_start: Vec<String> = match &result {
        Ok(_) => services::of_module(&state.paths, &m.id)
            .into_iter()
            .filter(|n| was_running.contains(n) || !old.contains(n))
            .collect(),
        Err(_) => was_running.clone(),
    };
    let mut warnings = Vec::new();
    for s in &to_start {
        if let Err(e) = service_action(state, method::SERVICES_START, s).await {
            warn!(service = %s, error = %e.message, "could not start again after a plugin update");
            warnings.push(format!("{s} did not start: {}", e.message));
        }
    }
    result.map(|mut info| {
        info.warnings = warnings;
        info
    })
}

/// Save module settings and restart the module's running services.
async fn set_module_settings(
    state: &State,
    p: ModuleSettingsPatch,
) -> Result<javal_env_core::rpc::ModuleSettings, RpcError> {
    let guard = state.changes.lock().await;
    let pages_before = web_pages(state).await;
    let paths = state.paths.clone();
    let (mut out, services) =
        blocking(move || plugins::set_settings(&paths, &p.module, &p.values)).await?;
    let running = running_of(state, &services).await;
    // A page's port or name may come from a setting.
    if web_pages(state).await != pages_before {
        web_pages_changed(state).await;
    }
    drop(guard);
    for s in running {
        match service_action(state, method::SERVICES_RESTART, &s).await {
            Ok(_) => out.restarted.push(s),
            Err(e) => out
                .problems
                .push(format!("{s} did not restart: {}", e.message)),
        }
    }
    Ok(out)
}

/// Start, stop or restart a service because someone asked for it.
async fn service_action(
    state: &State,
    action: &str,
    name: &str,
) -> Result<javal_env_core::rpc::ServiceInfo, RpcError> {
    let guard = state.changes.lock().await;
    // Between two tries after a crash, a start runs now and with the settings
    // of now. Looked up under the lock: the try may have worked meanwhile.
    // Wake-ups on demand do not come here, or their retries would keep a
    // broken service from ever counting as failed.
    let retrying = action == method::SERVICES_START
        && service_info(state, name)
            .await
            .is_ok_and(|i| i.status == "restarting");
    let action = if retrying {
        method::SERVICES_RESTART
    } else {
        action
    };
    service_action_locked(state, &guard, action, name).await
}

/// [`service_action`] for a caller that holds the change lock (`_held`).
async fn service_action_locked(
    state: &State,
    _held: &tokio::sync::MutexGuard<'_, ()>,
    action: &str,
    name: &str,
) -> Result<javal_env_core::rpc::ServiceInfo, RpcError> {
    let mut done = run_service_action(state, action, name).await;
    // Whatever came of it, the ports of what sleeps now are held.
    if !services::is_pool(name) {
        for p in ondemand::sync_ports(state).await {
            warn!(problem = %p, "on-demand services after {action} {name}");
        }
    }
    if let Ok(info) = &mut done {
        ondemand::note_held(state, info);
    }
    done
}

/// Start database `name` if it sleeps, for a command that needs it.
async fn wake_database(
    state: &State,
    held: &tokio::sync::MutexGuard<'_, ()>,
    name: &str,
) -> Result<(), RpcError> {
    // The command itself reports unknown services and ones not running.
    let asleep = service_info(state, name)
        .await
        .is_ok_and(|i| i.status == "sleeping");
    if asleep {
        service_action_locked(state, held, method::SERVICES_START, name).await?;
    }
    Ok(())
}

/// [`wake_database`] for work that then goes on without the change lock.
async fn wake_unlocked(state: &State, name: &str) -> Result<(), RpcError> {
    let guard = state.changes.lock().await;
    wake_database(state, &guard, name).await
}

/// One service as clients see it.
async fn service_info(
    state: &State,
    name: &str,
) -> Result<javal_env_core::rpc::ServiceInfo, RpcError> {
    let mut info = services::get(&state.paths, &state.supervisor, name)
        .await
        .map_err(rpc_err)?;
    ondemand::note_held(state, &mut info);
    Ok(info)
}

/// The work of [`service_action_locked`].
async fn run_service_action(
    state: &State,
    action: &str,
    name: &str,
) -> Result<javal_env_core::rpc::ServiceInfo, RpcError> {
    // Validate the name before touching the supervisor.
    services::get(&state.paths, &state.supervisor, name)
        .await
        .map_err(rpc_err)?;
    if services::is_pool(name) {
        if action != method::SERVICES_START {
            stop_pool(state, name).await;
        }
        if action != method::SERVICES_STOP {
            let paths = state.paths.clone();
            let owned = name.to_owned();
            let pool = blocking(move || {
                modules::require_enabled(&paths, "php")?;
                sites::pool_by_name(&paths, &owned)
            })
            .await?;
            start_pool(state, &pool).await?;
        }
    } else {
        let serves_sites = SITE_SERVERS.contains(&name);
        // Site servers and services with a web page sit behind the proxy.
        let behind_proxy = serves_sites || {
            let (paths, owned) = (state.paths.clone(), name.to_owned());
            blocking(move || web::pages(&paths))
                .await
                .is_ok_and(|pages| pages.iter().any(|p| p.service == owned))
        };
        if action != method::SERVICES_START {
            note_running(state, name).await;
            state.supervisor.stop(name).await;
            // A restart lines the pools and the proxy up when it starts again.
            if action == method::SERVICES_STOP {
                if serves_sites {
                    for p in sync_pools(state, None).await {
                        warn!(problem = %p, "PHP pools after stopping {name}");
                    }
                }
                if behind_proxy {
                    for p in sync_proxy(state).await {
                        warn!(problem = %p, "front proxy after stopping {name}");
                    }
                }
            }
        }
        // Starting a running service changes nothing (and must not rewrite
        // its config under it).
        let running = state.supervisor.active_spec(name).await.is_some();
        if action != method::SERVICES_STOP && !running {
            let paths = state.paths.clone();
            let owned = name.to_owned();
            let started = async {
                // Free or take ports 80/443 before the config is written, so
                // it sees which ports are really free.
                if serves_sites {
                    // A server that cannot start must not take ports 80/443.
                    let (paths, owned) = (state.paths.clone(), name.to_owned());
                    blocking(move || services::check_startable(&paths, &owned)).await?;
                    ports_for_site_server(state, name).await?;
                }
                let (spec, mut problems) =
                    blocking(move || services::prepare_with_notes(&paths, &owned)).await?;
                // PHP first, so the first request already finds it. A broken
                // pool must not keep the web server (and static sites) down.
                if serves_sites {
                    problems.extend(sync_pools(state, Some(name)).await);
                }
                let targets: Vec<(String, u16)> = spec
                    .ports
                    .iter()
                    .filter(|p| !spec.idle_ports.contains(p))
                    .map(|p| (spec.name.clone(), *p))
                    .collect();
                let version_dir = spec.version_dir.clone();
                let prepares = if version_dir.is_some() {
                    let (paths, owned) = (state.paths.clone(), name.to_owned());
                    blocking(move || plugin_code::preparation(&paths, &owned)).await?
                } else {
                    Preparation::None
                };
                // The daemon may hold its ports; let go at the last moment,
                // so that connections wait instead of being refused. That is
                // before the hook only if the hook may use them itself.
                if prepares != Preparation::Files {
                    state.held.release(name).await;
                }
                for port in &spec.ports {
                    if let Some(other) = state.held.holder_of(*port).filter(|o| o != name) {
                        return Err(RpcError::new(
                            code::PORT_IN_USE,
                            format!(
                                "port {port} is kept for {other}, which sleeps until someone \
                                 connects; turn that off with `jve on-demand {other} off`"
                            ),
                        ));
                    }
                }
                // Last, so that data is only prepared for a start that can
                // happen.
                if prepares != Preparation::None
                    && let Some(dir) = version_dir.clone()
                {
                    let (paths, spec) = (state.paths.clone(), spec.clone());
                    let held = state.held.holds(name);
                    blocking(move || {
                        // Ports the daemon holds are taken by nobody else;
                        // it does not hold those of port ranges.
                        let mut unsure = spec.clone();
                        if held {
                            unsure.ports.clone_from(&spec.idle_ports);
                        }
                        supervisor::check_ports(&unsure).map_err(services::map_supervise)?;
                        plugin_code::before_start(&paths, &spec.name, &dir)
                    })
                    .await?;
                }
                state.held.release(name).await;
                state
                    .supervisor
                    .start(spec)
                    .await
                    .map_err(|e| rpc_err(services::map_supervise(e)))?;
                // Routes and certificates now, so the proxy does not answer
                // "no such site" while the server comes up.
                if behind_proxy {
                    problems.extend(sync_proxy(state).await);
                }
                Ok::<_, RpcError>((targets, problems, version_dir))
            }
            .await;
            let (targets, mut problems, version_dir) = match started {
                Ok(v) => v,
                Err(e) => {
                    // The server is down (a restart stopped it, or it never
                    // started): pools that only it needed go too, and so does
                    // the proxy if nothing else runs behind it.
                    if serves_sites {
                        for p in sync_pools(state, None).await {
                            warn!(problem = %p, "PHP pools after {name} did not start");
                        }
                    }
                    if behind_proxy {
                        for p in sync_proxy(state).await {
                            warn!(problem = %p, "front proxy after {name} did not start");
                        }
                    }
                    return Err(e);
                }
            };
            // Report back once it accepts connections (databases take a
            // moment), so a script can use it right after `jve start`.
            wait_listening(state, &targets, Duration::from_secs(15)).await;
            let version = version_dir.as_deref().and_then(dir_name);
            problems.extend(wait_healthy(state, name, version_dir).await);
            if let Some(version) = version
                && matches!(state.supervisor.status(name).await, Status::Running { .. })
            {
                problems.extend(finish_move(state, name, version).await);
            }
            let mut info = services::get(&state.paths, &state.supervisor, name)
                .await
                .map_err(rpc_err)?;
            if !problems.is_empty() {
                info.message = Some(format!("started, but {}", problems.join("; ")));
            }
            return Ok(info);
        }
    }
    services::get(&state.paths, &state.supervisor, name)
        .await
        .map_err(rpc_err)
}

/// Start every worker of `pool` that is not running yet.
async fn start_pool(state: &State, pool: &sites::Pool) -> Result<(), RpcError> {
    let paths = state.paths.clone();
    let owned = pool.clone();
    let specs = blocking(move || sites::pool_specs(&paths, &owned)).await?;
    for spec in specs {
        if state.supervisor.active_spec(&spec.name).await.is_none() {
            // Clear a failed entry left from an earlier run.
            state.supervisor.stop(&spec.name).await;
            if let Err(e) = state.supervisor.start(spec).await {
                // All or nothing: a half pool would look healthy.
                stop_pool(state, &pool.name).await;
                return Err(rpc_err(services::map_supervise(e)));
            }
        }
    }
    let targets: Vec<(String, u16)> = pool
        .ports
        .iter()
        .enumerate()
        .map(|(i, p)| (pool.worker(i), *p))
        .collect();
    wait_listening(state, &targets, Duration::from_secs(5)).await;
    Ok(())
}

/// Wait (bounded) until each service's ports accept connections, so the
/// caller's next step finds it ready. Gives up early once a service is no
/// longer running (it crashed); the supervisor reports that, not this.
async fn wait_listening(state: &State, targets: &[(String, u16)], limit: Duration) {
    let deadline = tokio::time::Instant::now() + limit;
    for (name, port) in targets {
        while tokio::net::TcpStream::connect(("127.0.0.1", *port))
            .await
            .is_err()
        {
            if !matches!(state.supervisor.status(name).await, Status::Running { .. }) {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                warn!(service = %name, port, "service is not listening yet");
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

/// Wait (bounded) until the plugin's own `health` hook, if it has one, says
/// the service is ready. Returns what it still waits for otherwise.
async fn wait_healthy(state: &State, name: &str, version_dir: Option<PathBuf>) -> Option<String> {
    let (paths, sup, name) = (
        state.paths.clone(),
        state.supervisor.clone(),
        name.to_owned(),
    );
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let running = || matches!(runtime.block_on(sup.status(&name)), Status::Running { .. });
        plugin_code::wait_healthy(&paths, &name, version_dir.as_deref(), &running)
    })
    .await
    .unwrap_or_else(|e| Some(format!("its health check failed: {e}")))
}

async fn stop_pool(state: &State, pool: &str) {
    for w in services::pool_workers(&state.supervisor, pool).await {
        state.supervisor.stop(&w).await;
    }
}

/// Make the running pools match what the sites need: start missing ones,
/// restart ones whose version or worker count changed, stop the rest.
/// Returns problems instead of failing, so one bad pool does not take the
/// web server or other pools down with it.
///
/// Only sites whose web server runs need a pool; `starting` counts as
/// running.
async fn sync_pools(state: &State, starting: Option<&str>) -> Vec<String> {
    let mut servers = Vec::new();
    for server in SITE_SERVERS {
        if Some(*server) == starting || state.supervisor.active_spec(server).await.is_some() {
            servers.push((*server).to_owned());
        }
    }
    let paths = state.paths.clone();
    let wanted = blocking(move || {
        // With the PHP module off no pool runs.
        if servers.is_empty() || modules::require_enabled(&paths, "php").is_err() {
            return Ok(Vec::new());
        }
        sites::needed_pools(&paths, &servers)
    })
    .await;
    let mut problems = Vec::new();
    let needed = match wanted {
        Ok(n) => n,
        Err(e) => {
            problems.push(e.message);
            Vec::new()
        }
    };
    for name in state.supervisor.names().await {
        let Some(pool) = sites::pool_of_worker(&name) else {
            continue;
        };
        let keep = match needed.iter().find(|p| p.name == pool) {
            Some(p) => {
                let spec = state.supervisor.active_spec(&name).await;
                p.workers().contains(&name)
                    && spec.is_some_and(|s| s.version_dir.as_ref() == Some(&p.version_dir))
            }
            None => false,
        };
        if !keep {
            state.supervisor.stop(&name).await;
        }
    }
    for pool in &needed {
        if let Err(e) = start_pool(state, pool).await {
            warn!(pool = %pool.name, error = %e.message, "PHP pool did not start");
            problems.push(format!("{} did not start: {}", pool.name, e.message));
        }
    }
    problems
}

/// After `tool` was installed, removed, turned on or off: if sites depend
/// on it (phpMyAdmin brings a built-in site that runs on the newest PHP;
/// PHP sites answer 503 until their PHP is installed), write the sites
/// again and update the hosts file. Problems are logged; the change itself
/// already happened.
async fn after_tool_change(state: &State, tool: &str) {
    if tool == phpmyadmin::NAME || tool == "php" {
        for p in apply_sites(state).await {
            warn!(problem = %p, tool, "sites after a tool change");
        }
    }
    if tool == phpmyadmin::NAME {
        let st = hosts::sync(&state.paths, &state.helper()).await;
        for w in st.warnings {
            warn!(problem = %w, "hosts after a phpMyAdmin change");
        }
    }
    // Last, so that the list they get is the final one.
    state.supervisor.notify_list();
}

/// Turn a module on or off, with everything that follows from it. Call with
/// the change lock held.
async fn switch_module(
    state: &State,
    module: String,
    on: bool,
) -> Result<javal_env_core::rpc::ModuleInfo, RpcError> {
    let paths = state.paths.clone();
    let shim = state.shim_exe.clone();
    let m = blocking(move || modules::set_enabled(&paths, shim.as_deref(), &module, on)).await?;
    // A module that is off runs no services.
    if !on {
        for s in services::of_module(&state.paths, &m.id) {
            state.supervisor.stop(&s).await;
        }
        // PHP pools need both PHP and a web server.
        if m.tool == "php" || SITE_SERVERS.contains(&m.tool.as_str()) {
            for p in sync_pools(state, None).await {
                warn!(problem = %p, "PHP pools after turning a module off");
            }
        }
    }
    // The proxy lets go of 80/443 when no server is left, and wakes an
    // on-demand one that is back.
    if SITE_SERVERS.contains(&m.tool.as_str()) {
        for p in sync_proxy(state).await {
            warn!(problem = %p, "front proxy after a module change");
        }
    }
    after_tool_change(state, &m.tool).await;
    // Its web pages gain or lose their names.
    if !m.web.is_empty() {
        web_pages_changed(state).await;
    }
    Ok(m)
}

/// Who installs a tool wants to use it: turn its module on when it is off.
async fn turn_on_installed(state: &State, mut r: InstallResult) -> Result<InstallResult, RpcError> {
    let paths = state.paths.clone();
    let tool = r.installed.tool.clone();
    let turned_on = match blocking(move || modules::off_module(&paths, &tool)).await {
        Ok(Some(module)) => switch_module(state, module, true).await.map(|_| true),
        Ok(None) => Ok(false),
        Err(e) => Err(e),
    };
    match turned_on {
        // The switch did the rest already.
        Ok(true) => r.turned_on = true,
        Ok(false) => after_tool_change(state, &r.installed.tool).await,
        Err(mut e) => {
            state.supervisor.notify_list();
            e.message = format!(
                "{} {} is installed, but its module could not be turned on: {}",
                r.installed.tool, r.installed.version, e.message
            );
            return Err(e);
        }
    }
    Ok(r)
}

/// The module web pages now; empty when they cannot be read.
async fn web_pages(state: &State) -> Vec<web::Page> {
    let paths = state.paths.clone();
    blocking(move || web::pages(&paths))
        .await
        .unwrap_or_default()
}

/// After module web pages came or went (a module switched, a plugin
/// installed, removed or given new settings): new names for the proxy and
/// the hosts file. Problems are logged; the change already happened. Call
/// with the change lock held.
async fn web_pages_changed(state: &State) {
    for p in sync_proxy(state).await {
        warn!(problem = %p, "front proxy after a web page change");
    }
    let st = hosts::sync(&state.paths, &state.helper()).await;
    for w in st.warnings {
        warn!(problem = %w, "hosts after a web page change");
    }
}

/// Rewrite the site files of the web server that runs as `spec`. Returns
/// problems that did not stop it.
async fn rewrite_sites(state: &State, spec: &ServiceSpec) -> Result<Vec<String>, RpcError> {
    let Some(version_dir) = spec.version_dir.clone() else {
        return Ok(Vec::new());
    };
    let paths = state.paths.clone();
    let server = spec.name.clone();
    let server_state = services::state_dir(&paths, &server);
    // Keep what the running server listens on: behind the proxy if it
    // has its internal port, HTTPS only if it has its HTTPS port. A
    // changed setting applies on the next start.
    let (layout, https) = site::running_layout(&server, &spec.ports);
    blocking(move || {
        sites::render_sites(&paths, &server, &server_state, &version_dir, layout, https)
    })
    .await
    .map(|r| r.warnings)
}

/// Ask the web server that runs as `spec` to use its rewritten files.
async fn reload_server(state: &State, spec: &ServiceSpec) -> Result<(), installer::InstallError> {
    let pid = match state.supervisor.status(&spec.name).await {
        Status::Running { pid, .. } => Some(pid),
        _ => None,
    };
    services::reload(spec, &state.paths, pid).await
}

/// Replace the user's own rules of a site, if the web server accepts them.
/// When it refuses them, the old rules are back and nothing has changed.
async fn set_site_config(state: &State, p: SiteRulesParams) -> Result<SiteConfig, RpcError> {
    let _guard = state.changes.lock().await;
    let write = async |p: &SiteRulesParams| {
        let (paths, p) = (state.paths.clone(), p.clone());
        blocking(move || sites::write_rules(&paths, &p)).await
    };
    let old = write(&p).await?;
    let server = old.server.clone();
    let own_file = format!("/{}.{server}.conf", p.name);
    let warnings = match use_rules(state, &server).await {
        Ok(warnings) => warnings,
        Err(e) => {
            blocking(move || old.put_back()).await?;
            // Were the files fine before? This also writes them back.
            let fine_before = use_rules(state, &server).await.is_ok();
            if fine_before || e.message.replace('\\', "/").contains(&own_file) {
                return Err(RpcError::new(
                    e.code,
                    format!("nothing was changed: {}", e.message),
                ));
            }
            // Another site's rules are broken too. Refusing would leave no
            // way to mend one after the other.
            let anyway = SiteRulesParams {
                was: None,
                ..p.clone()
            };
            write(&anyway).await?;
            vec![format!("saved, but not in use yet: {}", e.message)]
        }
    };
    let paths = state.paths.clone();
    let mut config = blocking(move || sites::config(&paths, &p.name)).await?;
    config.warnings = warnings;
    Ok(config)
}

/// Write the site files of `server`, let it test them,
/// and reload it if it runs. Returns problems that do not come from rules.
async fn use_rules(state: &State, server: &str) -> Result<Vec<String>, RpcError> {
    let running = matches!(
        state.supervisor.status(server).await,
        Status::Running { .. }
    );
    let (spec, warnings) = match state.supervisor.active_spec(server).await {
        Some(spec) if running => {
            let warnings = rewrite_sites(state, &spec).await?;
            (spec, warnings)
        }
        _ => {
            let paths = state.paths.clone();
            let owned = server.to_owned();
            let ready = blocking(move || {
                services::check_startable(&paths, &owned)?;
                services::prepare_with_notes(&paths, &owned)
            });
            match ready.await {
                Ok(ready) => ready,
                // Not installed or turned off: nothing can read them yet.
                Err(e) => return Ok(vec![format!("saved, but not checked: {}", e.message)]),
            }
        }
    };
    services::check_config(&spec, &state.paths)
        .await
        .map_err(rpc_err)?;
    if running {
        reload_server(state, &spec).await.map_err(rpc_err)?;
    }
    Ok(warnings)
}

/// After a site change: if a web server runs, rewrite its site files,
/// line up the PHP pools and reload it. Returns what went wrong.
async fn apply_sites(state: &State) -> Vec<String> {
    let mut problems = Vec::new();
    let mut reload = Vec::new();
    for server in SITE_SERVERS {
        let Some(spec) = state.supervisor.active_spec(server).await else {
            continue;
        };
        if spec.version_dir.is_none() {
            continue;
        }
        match rewrite_sites(state, &spec).await {
            Ok(warnings) => problems.extend(warnings),
            Err(e) => {
                problems.push(format!("{server} config not written: {}", e.message));
                continue;
            }
        }
        reload.push(spec);
    }
    // PHP first, so the reloaded servers find their pools. With no server
    // running, pools started by hand are left alone.
    if !reload.is_empty() {
        problems.extend(sync_pools(state, None).await);
    }
    for spec in reload {
        if let Err(e) = reload_server(state, &spec).await {
            problems.push(e.to_string());
        }
    }
    // New names and certificates for the proxy; app sites need it even with
    // no web server running.
    problems.extend(sync_proxy(state).await);
    problems
}

/// Site servers that run behind the front proxy now, with their internal
/// ports.
async fn proxied_servers(state: &State) -> Vec<(String, (u16, u16))> {
    let mut out = Vec::new();
    for server in SITE_SERVERS {
        let (http, https) = site::backend_ports(server);
        if let Some(spec) = state.supervisor.active_spec(server).await
            && let (site::Layout::Proxied, has_https) = site::running_layout(server, &spec.ports)
        {
            // Started without certificates it has only the first port: better
            // reached without knowing the scheme than not at all.
            let ports = (http, if has_https { https } else { http });
            out.push(((*server).to_owned(), ports));
        }
    }
    out
}

fn proxy_addrs() -> (std::net::SocketAddr, std::net::SocketAddr) {
    let local = std::net::Ipv4Addr::LOCALHOST;
    (
        (local, site::PROXY_HTTP_PORT).into(),
        (local, site::PROXY_HTTPS_PORT).into(),
    )
}

/// Before site server `name` starts: with the front proxy on, take ports
/// 80/443 for it; with it off, make the proxy let go of them. Refuses when
/// the other site server runs in the other layout, since both would want
/// port 80.
async fn ports_for_site_server(state: &State, name: &str) -> Result<(), RpcError> {
    let paths = state.paths.clone();
    let layout = blocking(move || services::site_layout(&paths)).await?;
    let mut other_layout = None;
    for server in SITE_SERVERS.iter().filter(|s| **s != name) {
        if let Some(spec) = state.supervisor.active_spec(server).await {
            let proxied = spec.ports.contains(&site::backend_port(server));
            if proxied != (layout == site::Layout::Proxied) {
                other_layout = Some(*server);
            }
        }
    }
    if let Some(other) = other_layout {
        return Err(RpcError::new(
            javal_env_core::rpc::code::PORT_IN_USE,
            format!(
                "{other} still runs {} the front proxy and holds port {}; restart {other} too",
                if layout == site::Layout::Proxied {
                    "without"
                } else {
                    "behind"
                },
                site::PROXY_HTTP_PORT
            ),
        ));
    }
    match layout {
        site::Layout::Proxied => start_proxy(state).await.map(|_| ()),
        site::Layout::Direct => {
            state.proxy.stop().await;
            Ok(())
        }
    }
}

/// Listen on 80/443 (no-op when already listening; retries HTTPS when its
/// port was taken before).
async fn start_proxy(state: &State) -> Result<proxy::Listening, RpcError> {
    let (http, https) = proxy_addrs();
    state.proxy.start(http, https).await.map_err(|e| {
        let code = match e {
            proxy::ProxyError::PortInUse { .. } => javal_env_core::rpc::code::PORT_IN_USE,
            _ => javal_env_core::rpc::code::INSTALL_FAILED,
        };
        RpcError::new(code, e.to_string())
    })
}

/// Make the front proxy match what needs it (site servers behind it,
/// running services with a web page, app sites, path rules): stopped when
/// nothing does, otherwise listening with current routes and certificates.
/// Returns problems (HTTPS off, a site file that does not load).
async fn sync_proxy(state: &State) -> Vec<String> {
    let running = proxied_servers(state).await;
    let paths = state.paths.clone();
    let mut problems = Vec::new();
    // App sites, path rules (which work while their site's server is
    // stopped) and module web pages need the proxy too, but only while the
    // setting is on; site servers already behind it keep it either way.
    // Sleeping on-demand services need it to wake them.
    let others = blocking(move || {
        if services::site_layout(&paths)? != site::Layout::Proxied {
            return Ok((false, Vec::new(), Vec::new()));
        }
        let apps = sites::load_sites(&paths)?
            .iter()
            .any(|s| s.is_app() || !s.routes.is_empty());
        let pages: Vec<String> = web::pages(&paths)?
            .into_iter()
            .filter(|p| p.problem.is_none())
            .map(|p| p.service)
            .collect();
        let on_demand: Vec<String> = ondemand::wakeable(&paths)?
            .into_iter()
            .filter(|w| w.proxy)
            .map(|w| w.name)
            .collect();
        Ok((apps, pages, on_demand))
    })
    .await;
    let (apps, page_services, on_demand) = match others {
        Ok(v) => v,
        Err(e) => {
            problems.push(format!("front proxy routes not updated: {}", e.message));
            (false, Vec::new(), Vec::new())
        }
    };
    let mut services = Vec::new();
    for name in page_services {
        if !services.contains(&name) && state.supervisor.active_spec(&name).await.is_some() {
            services.push(name);
        }
    }
    if running.is_empty() && !apps && services.is_empty() && on_demand.is_empty() {
        state.proxy.stop().await;
        return problems;
    }
    let mut awake = false;
    for name in &on_demand {
        awake |= state.supervisor.active_spec(name).await.is_some();
    }
    let paths = state.paths.clone();
    problems.extend(
        match blocking(move || proxy::plan(&paths, &running, &services, &on_demand)).await {
            Ok(plan) => {
                state.proxy.set_routes(plan.routes);
                state.proxy.set_tls(plan.tls);
                plan.warnings
            }
            Err(e) => vec![format!("front proxy routes not updated: {}", e.message)],
        },
    );
    match start_proxy(state).await {
        Ok(l) if l.https.is_none() => problems.push(format!(
            "port {} is in use by {}, so sites are served over HTTP only",
            site::PROXY_HTTPS_PORT,
            listeners::on(site::PROXY_HTTPS_PORT)
        )),
        Ok(_) => {}
        Err(e) => problems.push(e.message),
    }
    if awake {
        ondemand::watch_idle(state);
    }
    problems
}

fn dir_name(dir: &std::path::Path) -> Option<String> {
    dir.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// `version` of a server came up on its data: update the system tables of an
/// older release, and note the version. Returns what went wrong.
async fn finish_move(state: &State, name: &str, version: String) -> Option<String> {
    let (paths, owned, now) = (state.paths.clone(), name.to_owned(), version.clone());
    let updated = match blocking(move || service_version::old_tables(&paths, &owned, &now)).await {
        Ok(None) => Ok(()),
        Ok(Some(from)) => {
            info!(service = %name, %from, to = %version, "updating the system tables");
            dbadmin::upgrade_system_tables(&state.paths, &state.supervisor, name)
                .await
                .map_err(|e| format!("its system tables are still those of {from}: {e}; the next start tries again"))
        }
        Err(e) => Err(e.message),
    };
    let noted = note_version(state, name, version, updated.is_ok()).await;
    let problem = updated.and(noted).err();
    if let Some(p) = &problem {
        warn!(service = %name, problem = %p, "database version");
    }
    problem
}

/// Note the version a running service has on its data, whichever way it came
/// up: by itself after a crash, or before this daemon started.
async fn note_running(state: &State, name: &str) {
    if matches!(state.supervisor.status(name).await, Status::Running { .. })
        && let Some(spec) = state.supervisor.active_spec(name).await
        && let Some(version) = spec.version_dir.as_deref().and_then(dir_name)
        && let Err(problem) = note_version(state, name, version, false).await
    {
        warn!(service = %name, %problem, "database version");
    }
}

async fn note_version(
    state: &State,
    name: &str,
    version: String,
    tables_done: bool,
) -> Result<(), String> {
    let (paths, owned) = (state.paths.clone(), name.to_owned());
    let changed =
        blocking(move || service_version::note_used(&paths, &owned, &version, tables_done))
            .await
            .map_err(|e| e.message)?;
    if changed {
        // Clients ask before they move data to a newer release.
        state.supervisor.notify(name);
    }
    Ok(())
}

/// `services.set_version`: save the choice, and move a running service to it.
/// An error after that says that the choice is saved.
async fn set_service_version(
    state: &State,
    p: ServiceVersionParams,
) -> Result<javal_env_core::rpc::ServiceInfo, RpcError> {
    let guard = state.changes.lock().await;
    let (paths, service) = (state.paths.clone(), p.service.clone());
    note_running(state, &service).await;
    blocking(move || service_version::set(&paths, &p)).await?;
    // Clients show the choice, also of a service whose status stays.
    state.supervisor.notify(&service);
    let running = state
        .supervisor
        .active_spec(&service)
        .await
        .and_then(|s| s.version_dir.as_deref().and_then(dir_name));
    let Some(running) = running else {
        return service_info(state, &service).await;
    };
    let saved = |e: RpcError, what: &str| {
        RpcError::new(
            e.code,
            format!("the choice is saved, but {service} {what}: {}", e.message),
        )
    };
    // Checked before the stop: a service that could not start again stays up.
    let (paths, name) = (state.paths.clone(), service.clone());
    let next = blocking(move || services::check_startable(&paths, &name))
        .await
        .map_err(|e| saved(e, &format!("still runs {running}")))?;
    if next == running {
        return service_info(state, &service).await;
    }
    let info = service_action_locked(state, &guard, method::SERVICES_RESTART, &service)
        .await
        .map_err(|e| saved(e, "did not start again"))?;
    if info.status != "running" {
        let why = RpcError::new(
            code::INSTALL_FAILED,
            info.message
                .unwrap_or_else(|| format!("see its log, {}", info.log)),
        );
        return Err(saved(why, &format!("does not stay up on {next}")));
    }
    Ok(info)
}

/// `php.set`: try the change, save it and restart the version's workers.
async fn set_php(state: &State, p: PhpSetParams) -> Result<PhpInfo, RpcError> {
    let _guard = state.changes.lock().await;
    let paths = state.paths.clone();
    let change = blocking(move || php::plan(&paths, &p)).await?;
    php::check(&state.paths, &change).await.map_err(rpc_err)?;
    let pool = change.pool.clone();
    let paths = state.paths.clone();
    let mut info = blocking(move || {
        php::save(&paths, &change)?;
        php::info(&paths, &change.pool)
    })
    .await?;
    if !services::pool_workers(&state.supervisor, &pool.name)
        .await
        .is_empty()
    {
        stop_pool(state, &pool.name).await;
        if let Err(e) = start_pool(state, &pool).await {
            info.message = Some(format!(
                "saved, but {} did not start: {}",
                pool.name, e.message
            ));
        }
    }
    Ok(info)
}

/// `services.set_on_demand`: save the setting, then let the proxy know
/// (it keeps running for a sleeping service, and wakes it).
async fn set_on_demand(
    state: &State,
    p: OnDemandParams,
) -> Result<javal_env_core::rpc::ServiceInfo, RpcError> {
    let _guard = state.changes.lock().await;
    let paths = state.paths.clone();
    let service = p.service.clone();
    blocking(move || ondemand::set(&paths, &p)).await?;
    let mut problems = sync_proxy(state).await;
    problems.extend(ondemand::sync_ports(state).await);
    let mut info = service_info(state, &service).await?;
    if !problems.is_empty() {
        info.message = Some(format!("saved, but {}", problems.join("; ")));
    }
    Ok(info)
}

async fn proxy_status(state: &State) -> Result<ProxyStatus, RpcError> {
    let paths = state.paths.clone();
    let enabled = blocking(move || services::site_layout(&paths))
        .await
        .map(|l| l == site::Layout::Proxied)?;
    let listening = state.proxy.listening().await;
    let mut warnings = Vec::new();
    if let Some(l) = &listening {
        if l.https.is_none() {
            warnings.push(format!(
                "port {} is in use by {}, so sites are served over HTTP only",
                site::PROXY_HTTPS_PORT,
                listeners::on(site::PROXY_HTTPS_PORT)
            ));
        } else if !state.proxy.has_tls() {
            warnings.push("HTTPS certificates did not load; see the daemon log".to_owned());
        }
    }
    Ok(ProxyStatus {
        enabled,
        running: listening.is_some(),
        http_port: listening.map(|l| l.http.port()),
        https_port: listening.and_then(|l| l.https).map(|a| a.port()),
        routes: if listening.is_some() {
            state.proxy.routes().list()
        } else {
            Vec::new()
        },
        warnings,
    })
}

/// `settings.set`. Turning the front proxy on or off restarts the site
/// servers that run, so they move to their new ports at once.
async fn set_settings(
    state: &State,
    p: SettingsPatch,
) -> Result<javal_env_core::rpc::Settings, RpcError> {
    let before = {
        let _guard = state.changes.lock().await;
        let paths = state.paths.clone();
        let before = blocking({
            let paths = paths.clone();
            move || settings::get(&paths)
        })
        .await?;
        blocking(move || settings::set(&paths, &p)).await?;
        before
    };
    let paths = state.paths.clone();
    let after = blocking(move || settings::get(&paths)).await?;
    if after.front_proxy != before.front_proxy {
        // Stop all of them first: one still running on the old ports would
        // hold 80/443 against the other.
        let mut running = Vec::new();
        for server in SITE_SERVERS {
            if state.supervisor.active_spec(server).await.is_some() {
                running.push(*server);
                let _ = service_action(state, method::SERVICES_STOP, server).await;
            }
        }
        let mut problems = Vec::new();
        for server in running {
            if let Err(e) = service_action(state, method::SERVICES_START, server).await {
                problems.push(format!("{server} did not start again: {}", e.message));
            }
        }
        // App sites and web pages follow the setting even with no server;
        // web page names come and go with it.
        let _guard = state.changes.lock().await;
        problems.extend(sync_proxy(state).await);
        hosts::sync(&state.paths, &state.helper()).await;
        // The setting is saved either way; report what did not follow it.
        let mut after = after;
        after.warnings = problems;
        return Ok(after);
    }
    Ok(after)
}

/// Decode params; missing params count as `{}`.
fn params<T: DeserializeOwned>(raw: Value) -> Result<T, RpcError> {
    let raw = if raw.is_null() {
        Value::Object(Default::default())
    } else {
        raw
    };
    serde_json::from_value(raw).map_err(|e| RpcError::new(code::INVALID_PARAMS, e.to_string()))
}

/// Run blocking installer work off the async workers.
async fn blocking<T, F>(f: F) -> Result<T, RpcError>
where
    F: FnOnce() -> Result<T, installer::InstallError> + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(RpcError::new(e.code(), e.to_string())),
        Err(e) => Err(RpcError::new(code::INTERNAL_ERROR, e.to_string())),
    }
}

fn to_value<T: serde::Serialize>(v: T) -> Result<Value, RpcError> {
    serde_json::to_value(v).map_err(|e| RpcError::new(code::INTERNAL_ERROR, e.to_string()))
}

fn respond(id: Id, result: Result<Value, RpcError>) -> Response {
    match result {
        Ok(v) => Response::ok(id, v),
        Err(e) => Response::err(Some(id), e),
    }
}
