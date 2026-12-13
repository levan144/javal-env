//! The Javal Env daemon: one long-running process per user that owns all
//! state. GUI, CLI and MCP are thin clients that talk to it over local IPC.

// `unsafe` is denied except in `process`, which wraps OS process APIs.
#![deny(unsafe_code)]

pub mod installer;
pub mod modules;
pub mod process;
pub mod services;
pub mod supervisor;

use std::sync::Arc;
use std::time::{Duration, Instant};

use javal_env_core::ipc::{IpcError, Listener, ServerStream, read_message, write_message};
use javal_env_core::paths::Paths;
use javal_env_core::rpc::{
    Id, InstallParams, InstalledResult, LogsParams, LogsResult, ModuleParams, ModulesResult,
    PingResult, RemoveParams, Request, Response, RpcError, ServiceParams, ServicesResult,
    StatusResult, ToolFilter, code, method,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::path::PathBuf;
use supervisor::Supervisor;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::{Mutex, watch};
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
    supervisor: Supervisor,
}

impl State {
    pub fn new(endpoint: String, paths: Paths, shim_exe: Option<PathBuf>) -> Arc<Self> {
        let (shutdown, _) = watch::channel(false);
        Arc::new(Self {
            started: Instant::now(),
            endpoint,
            paths,
            shim_exe,
            shutdown,
            changes: Mutex::new(()),
            supervisor: Supervisor::default(),
        })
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

/// Accept connections until shutdown is requested, then close every
/// connection and release the endpoint.
pub async fn serve(mut listener: Listener, state: Arc<State>) -> Result<(), IpcError> {
    let mut stop = state.shutdown_signal();
    let mut connections = JoinSet::new();
    info!(endpoint = %state.endpoint, "daemon listening");
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok(stream) => {
                        let state = state.clone();
                        connections.spawn(async move { handle_connection(stream, state).await });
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
    state.supervisor.stop_all().await;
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
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut stream = BufReader::new(stream);
    let mut stop = state.shutdown_signal();
    loop {
        // Replies are written before this point, so a client that asked for
        // shutdown still gets its answer before the connection closes.
        let next = tokio::select! {
            next = read_message(&mut stream) => next,
            _ = stop.wait_for(|s| *s) => return Ok(()),
        };
        let raw: Value = match next {
            Ok(Some(v)) => v,
            Ok(None) => return Ok(()),
            Err(IpcError::Json(e)) => {
                let resp = Response::err(None, RpcError::new(code::PARSE_ERROR, e.to_string()));
                write_message(stream.get_mut(), &resp).await?;
                continue;
            }
            Err(e) => return Err(e),
        };
        let resp = match serde_json::from_value::<Request>(raw) {
            Ok(req) => dispatch(req, &state).await,
            Err(e) => Response::err(None, RpcError::new(code::INVALID_REQUEST, e.to_string())),
        };
        write_message(stream.get_mut(), &resp).await?;
    }
}

/// Route one request to its handler.
pub async fn dispatch(req: Request, state: &State) -> Response {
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
                blocking(move || {
                    let r = installer::install(&paths, &p.tool, p.version.as_deref())?;
                    modules::sync_shims_or_warn(&paths, shim.as_deref());
                    Ok(r)
                })
                .await
                .and_then(to_value)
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
                let paths = state.paths.clone();
                let shim = state.shim_exe.clone();
                blocking(move || {
                    installer::remove(&paths, &p.tool, &p.version)?;
                    modules::sync_shims_or_warn(&paths, shim.as_deref());
                    Ok(())
                })
                .await
                .map(|()| Value::Null)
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
                    let paths = state.paths.clone();
                    let shim = state.shim_exe.clone();
                    let r = blocking(move || {
                        modules::set_enabled(&paths, shim.as_deref(), &p.module, on)
                    })
                    .await;
                    // A module that is off runs no services.
                    if let Ok(m) = &r
                        && !on
                    {
                        for s in services::of_module(&m.id) {
                            state.supervisor.stop(&s).await;
                        }
                    }
                    r.and_then(to_value)
                }
                Err(e) => Err(e),
            }
        }
        method::SERVICES_LIST => services::list(&state.paths, &state.supervisor)
            .await
            .map_err(rpc_err)
            .and_then(|services| to_value(ServicesResult { services })),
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
                blocking(move || services::logs(&paths, &p.service, p.lines.unwrap_or(100)))
                    .await
                    .and_then(|lines| to_value(LogsResult { lines }))
            }
            Err(e) => Err(e),
        },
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

async fn service_action(
    state: &State,
    action: &str,
    name: &str,
) -> Result<javal_env_core::rpc::ServiceInfo, RpcError> {
    let _guard = state.changes.lock().await;
    // Validate the name before touching the supervisor.
    services::get(&state.paths, &state.supervisor, name)
        .await
        .map_err(rpc_err)?;
    if action != method::SERVICES_START {
        state.supervisor.stop(name).await;
    }
    // Starting a running service changes nothing (and must not rewrite its
    // config under it).
    let running = state.supervisor.active_spec(name).await.is_some();
    if action != method::SERVICES_STOP && !running {
        let paths = state.paths.clone();
        let owned = name.to_owned();
        let spec = blocking(move || services::prepare(&paths, &owned)).await?;
        state
            .supervisor
            .start(spec)
            .await
            .map_err(|e| rpc_err(services::map_supervise(e)))?;
    }
    services::get(&state.paths, &state.supervisor, name)
        .await
        .map_err(rpc_err)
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
