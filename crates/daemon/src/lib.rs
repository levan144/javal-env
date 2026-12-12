//! The Javal Env daemon: one long-running process per user that owns all
//! state. GUI, CLI and MCP are thin clients that talk to it over local IPC.

#![forbid(unsafe_code)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use javal_env_core::ipc::{IpcError, Listener, ServerStream, read_message, write_message};
use javal_env_core::rpc::{
    Id, PingResult, Request, Response, RpcError, StatusResult, code, method,
};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

/// Shared, read-mostly daemon state.
#[derive(Debug)]
pub struct State {
    started: Instant,
    endpoint: String,
    data_dir: String,
    shutdown: watch::Sender<bool>,
}

impl State {
    pub fn new(endpoint: String, data_dir: String) -> Arc<Self> {
        let (shutdown, _) = watch::channel(false);
        Arc::new(Self {
            started: Instant::now(),
            endpoint,
            data_dir,
            shutdown,
        })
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
            Ok(req) => dispatch(req, &state),
            Err(e) => Response::err(None, RpcError::new(code::INVALID_REQUEST, e.to_string())),
        };
        write_message(stream.get_mut(), &resp).await?;
    }
}

/// Route one request to its handler.
pub fn dispatch(req: Request, state: &State) -> Response {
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
            data_dir: state.data_dir.clone(),
        }),
        method::SHUTDOWN => {
            state.request_shutdown();
            Ok(Value::Null)
        }
        other => Err(RpcError::new(
            code::METHOD_NOT_FOUND,
            format!("unknown method `{other}`"),
        )),
    };
    respond(req.id, result)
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
