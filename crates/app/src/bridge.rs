//! The app's link to the daemon, kept free of Tauri types so it is tested
//! like any other crate.
//!
//! - A small pool of connections answers the window's calls (`rpc`), so a
//!   slow call (an install, a UAC prompt) does not hold up the others.
//! - One more connection per followed stream (status and metrics; each
//!   open log) forwards pushed events. Event connections never carry calls,
//!   so a call can never steal an event or the other way round.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use javal_env_core::ipc::{Client, Endpoint, IpcError, connect};
use javal_env_core::launch::{self, DaemonClient};
use javal_env_core::rpc::{Event, RpcError, ServiceInfo, TopicsParams, code, method};
use javal_env_core::site::SERVERS;
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};

/// An error as the window sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, thiserror::Error)]
#[error("{message}")]
pub struct UiError {
    pub code: i64,
    pub message: String,
}

impl From<RpcError> for UiError {
    fn from(e: RpcError) -> Self {
        Self {
            code: e.code,
            message: e.message,
        }
    }
}

/// Code for "cannot reach the daemon" (outside the JSON-RPC range).
pub const NOT_CONNECTED: i64 = -1;

impl From<IpcError> for UiError {
    fn from(e: IpcError) -> Self {
        match e {
            IpcError::Rpc(e) => e.into(),
            other => Self {
                code: NOT_CONNECTED,
                message: format!("cannot reach the Javal Env service: {other}"),
            },
        }
    }
}

/// Areas whose methods the window may call. `events.*` belong to the
/// bridge's own connections, `daemon.*` only reads (the window never stops
/// the daemon), and `helper.*` methods other than install and uninstall are
/// for the hosts helper's pipe, not the daemon.
pub fn check_method(m: &str) -> Result<(), UiError> {
    const AREAS: [&str; 12] = [
        "versions", "modules", "services", "db", "sites", "tls", "hosts", "metrics", "settings",
        "plugins", "proxy", "php",
    ];
    let allowed = match m.split_once('.') {
        Some(("daemon", action)) => matches!(action, "status" | "ping"),
        Some(("app", action)) => action == "newest",
        Some(("helper", action)) => matches!(action, "install" | "uninstall"),
        Some((area, action)) => AREAS.contains(&area) && !action.is_empty(),
        None => false,
    };
    if allowed {
        Ok(())
    } else {
        Err(UiError {
            code: code::METHOD_NOT_FOUND,
            message: format!("the app does not call `{m}`"),
        })
    }
}

/// Methods that only read, so sending one twice is harmless.
pub fn is_read_only(m: &str) -> bool {
    m.rsplit_once('.').is_some_and(|(_, action)| {
        matches!(
            action,
            "list"
                | "status"
                | "ping"
                | "installed"
                | "available"
                | "newest"
                | "history"
                | "logs"
                | "credentials"
                | "get"
                | "detect"
                | "templates"
                | "config"
        )
    })
}

/// Where the daemon lives and how to start it.
#[derive(Debug, Clone)]
pub struct Target {
    pub endpoint: Endpoint,
    /// `javal-envd` to start when none runs; `None` only connects.
    pub daemon: Option<PathBuf>,
    /// Whether a missing daemon may be started. True until the first
    /// connection, then only after the user asks ([`Target::allow_start`]):
    /// a daemon someone stopped on purpose stays stopped.
    autostart: Arc<AtomicBool>,
}

impl Target {
    pub fn new(endpoint: Endpoint, daemon: Option<PathBuf>) -> Self {
        Self {
            endpoint,
            daemon,
            autostart: Arc::new(AtomicBool::new(true)),
        }
    }

    /// Let the next connection start the daemon again.
    pub fn allow_start(&self) {
        self.autostart.store(true, Ordering::SeqCst);
    }

    pub async fn connect(&self) -> Result<DaemonClient, IpcError> {
        let client = match &self.daemon {
            Some(exe) if self.autostart.load(Ordering::SeqCst) => {
                launch::connect_or_start(&self.endpoint, exe).await
            }
            _ => connect(&self.endpoint).await,
        }?;
        self.autostart.store(false, Ordering::SeqCst);
        Ok(client)
    }
}

/// Idle call connections kept for reuse.
const POOL_MAX: usize = 4;

/// The calls connections. Each call takes its own connection out of the
/// pool (or opens one), so calls never wait on each other.
#[derive(Debug)]
pub struct Bridge {
    target: Target,
    idle: StdMutex<Vec<DaemonClient>>,
}

impl Bridge {
    pub fn new(target: Target) -> Self {
        Self {
            target,
            idle: StdMutex::new(Vec::new()),
        }
    }

    pub fn target(&self) -> &Target {
        &self.target
    }

    fn take(&self) -> Option<DaemonClient> {
        self.idle.lock().unwrap_or_else(|e| e.into_inner()).pop()
    }

    fn give_back(&self, c: DaemonClient) {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        if idle.len() < POOL_MAX {
            idle.push(c);
        }
    }

    /// Ask a running daemon to shut down (Quit). Never starts one; the page
    /// cannot send this, only the app itself.
    pub async fn shutdown_daemon(&self) -> Result<(), UiError> {
        let asked = self.ask_shutdown().await;
        // The connections it had are of no use to the next daemon's calls.
        self.idle.lock().unwrap_or_else(|e| e.into_inner()).clear();
        asked
    }

    async fn ask_shutdown(&self) -> Result<(), UiError> {
        // A pooled connection may belong to a daemon that has since
        // restarted; asking twice is harmless, so retry on a fresh one.
        if let Some(mut c) = self.take() {
            match c.call(method::SHUTDOWN, Value::Null).await {
                Ok(_) => return Ok(()),
                Err(IpcError::Rpc(e)) => return Err(e.into()),
                Err(_) => {}
            }
        }
        let mut c = connect(&self.target.endpoint).await?;
        c.call(method::SHUTDOWN, Value::Null).await?;
        Ok(())
    }

    /// Call a daemon method. A read-only call that fails on a dropped
    /// connection is sent once more on a fresh one; a call that changes
    /// something is never sent twice, because the daemon may have carried
    /// it out before the connection dropped.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, UiError> {
        check_method(method)?;
        let tries = if is_read_only(method) { 2 } else { 1 };
        let mut last = None;
        for _ in 0..tries {
            let mut c = match self.take() {
                Some(c) => c,
                None => self.target.connect().await?,
            };
            match c.call(method, params.clone()).await {
                Ok(v) => {
                    self.give_back(c);
                    return Ok(v);
                }
                Err(IpcError::Rpc(e)) => {
                    self.give_back(c);
                    return Err(e.into());
                }
                // The connection is dropped with `c`.
                Err(e) => last = Some(e),
            }
        }
        Err(last.map_or_else(
            || UiError {
                code: NOT_CONNECTED,
                message: "cannot reach the Javal Env service".into(),
            },
            UiError::from,
        ))
    }
}

/// What ran and has to be started after the daemon was replaced: databases,
/// then web servers, then the PHP pools (`php-8.4`) those did not bring.
pub fn to_start_again(services: &[ServiceInfo]) -> Vec<String> {
    let mut names: Vec<String> = services
        .iter()
        .filter(|s| matches!(s.status.as_str(), "running" | "restarting"))
        .map(|s| s.name.clone())
        .collect();
    names.sort_by_key(|n| (n.starts_with("php-"), SERVERS.contains(&n.as_str())));
    names
}

/// How a followed stream ended.
#[derive(Debug)]
pub enum StreamEnd {
    /// The connection failed; worth reconnecting.
    Lost(IpcError),
    /// The daemon refused the subscription; reconnecting would not help.
    Refused(RpcError),
}

impl std::fmt::Display for StreamEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Lost(e) => e.fmt(f),
            Self::Refused(e) => e.message.fmt(f),
        }
    }
}

/// Subscribe on `client` and hand every event to `emit` until the
/// connection fails. `optional` topics are subscribed in a second call
/// whose refusal is ignored (metrics where the platform has none).
/// Returns why it ended.
pub async fn forward<S>(
    client: &mut Client<S>,
    topics: Vec<String>,
    optional: Vec<String>,
    log_lines: Option<usize>,
    mut subscribed: impl FnMut(),
    mut emit: impl FnMut(Event),
) -> StreamEnd
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    async fn subscribe<S: AsyncRead + AsyncWrite + Unpin>(
        client: &mut Client<S>,
        topics: Vec<String>,
        log_lines: Option<usize>,
    ) -> Result<(), StreamEnd> {
        let params = serde_json::to_value(TopicsParams { topics, log_lines })
            .map_err(|e| StreamEnd::Lost(e.into()))?;
        match client.call(method::EVENTS_SUBSCRIBE, params).await {
            Ok(_) => Ok(()),
            Err(IpcError::Rpc(e)) => Err(StreamEnd::Refused(e)),
            Err(e) => Err(StreamEnd::Lost(e)),
        }
    }
    if let Err(end) = subscribe(client, topics, log_lines).await {
        return end;
    }
    if !optional.is_empty() {
        match subscribe(client, optional, None).await {
            Ok(()) | Err(StreamEnd::Refused(_)) => {}
            Err(end) => return end,
        }
    }
    subscribed();
    loop {
        match client.next_event().await {
            Ok(ev) => emit(ev),
            Err(e) => return StreamEnd::Lost(e),
        }
    }
}

/// Delay before reconnect attempt `n` (from 0): 0.5 s doubling to 10 s.
pub fn backoff(n: u32) -> Duration {
    Duration::from_millis(500u64.saturating_mul(1 << n.min(5))).min(Duration::from_secs(10))
}

#[cfg(test)]
mod tests {
    use super::*;
    use javal_env_core::ipc::{read_message, write_message};
    use javal_env_core::rpc::{Notification, Request, Response};
    use serde_json::json;
    use tokio::io::BufReader;

    #[test]
    fn what_ran_is_started_again_databases_first() {
        let s = |name: &str, status: &str| -> ServiceInfo {
            serde_json::from_value(json!({
                "name": name, "module": "m", "module_enabled": true,
                "status": status, "ports": [], "log": "",
            }))
            .expect("service")
        };
        let list = [
            s("nginx", "running"),
            s("apache", "stopped"),
            s("mariadb", "running"),
            s("mailpit", "sleeping"),
            s("php-8.4", "running"),
            s("redis", "restarting"),
        ];
        assert_eq!(
            to_start_again(&list),
            ["mariadb", "redis", "nginx", "php-8.4"]
        );
    }

    #[test]
    fn method_allowlist() {
        for ok in [
            "services.start",
            "sites.add",
            "metrics.history",
            "helper.install",
            "daemon.status",
            "daemon.ping",
            "app.newest",
            "settings.get",
            "settings.set",
            "proxy.status",
            "plugins.install",
            "plugins.sources.add",
        ] {
            assert!(check_method(ok).is_ok(), "{ok}");
        }
        for bad in [
            "events.subscribe",
            "helper.set_hosts",
            "helper.ping",
            "daemon.shutdown",
            "daemon.anything",
            "nope.x",
            "services",
            "services.",
            "",
        ] {
            let e = check_method(bad).expect_err(bad);
            assert_eq!(e.code, code::METHOD_NOT_FOUND);
        }
    }

    #[test]
    fn only_reads_are_retried() {
        for m in [
            "services.list",
            "daemon.status",
            "app.newest",
            "metrics.history",
            "db.credentials",
            "proxy.status",
            "plugins.sources.list",
            "plugins.available",
        ] {
            assert!(is_read_only(m), "{m}");
        }
        for m in [
            "sites.add",
            "services.restart",
            "db.create",
            "db.export",
            "db.import",
            "versions.install",
            "list",
        ] {
            assert!(!is_read_only(m), "{m}");
        }
    }

    #[test]
    fn errors_for_the_window() {
        let e: UiError = IpcError::Rpc(RpcError::new(code::NOT_FOUND, "no site")).into();
        assert_eq!((e.code, e.message.as_str()), (code::NOT_FOUND, "no site"));
        let e: UiError = IpcError::Closed.into();
        assert_eq!(e.code, NOT_CONNECTED);
        assert!(e.message.contains("cannot reach"), "{}", e.message);
        assert_eq!(
            serde_json::to_value(&e).expect("json")["code"],
            json!(NOT_CONNECTED)
        );
    }

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff(0), Duration::from_millis(500));
        assert_eq!(backoff(1), Duration::from_secs(1));
        assert_eq!(backoff(4), Duration::from_secs(8));
        assert_eq!(backoff(5), Duration::from_secs(10));
        assert_eq!(backoff(40), Duration::from_secs(10));
    }

    #[tokio::test]
    async fn forward_subscribes_then_emits_until_the_connection_ends() {
        let (a, b) = tokio::io::duplex(4096);
        let server = tokio::spawn(async move {
            let mut r = BufReader::new(b);
            let req: Request = read_message(&mut r).await.expect("read").expect("request");
            assert_eq!(req.method, method::EVENTS_SUBSCRIBE);
            assert_eq!(
                req.params,
                json!({"topics": ["logs:nginx"], "log_lines": 5})
            );
            let w = r.get_mut();
            write_message(w, &Response::ok(req.id, json!({"topics": ["logs:nginx"]})))
                .await
                .expect("reply");
            for line in ["a", "b"] {
                let ev = Event::Log {
                    service: "nginx".into(),
                    lines: vec![line.into()],
                };
                write_message(w, &Notification::event(&ev).expect("encode"))
                    .await
                    .expect("event");
            }
            // Dropping the stream ends the connection.
        });
        let mut client = Client::new(a);
        let mut got = Vec::new();
        let mut ready = false;
        let end = forward(
            &mut client,
            vec!["logs:nginx".into()],
            Vec::new(),
            Some(5),
            || ready = true,
            |ev| got.push(ev),
        )
        .await;
        assert!(ready);
        assert!(
            matches!(end, StreamEnd::Lost(IpcError::Closed | IpcError::Io(_))),
            "{end:?}"
        );
        assert_eq!(got.len(), 2);
        server.await.expect("server");
    }

    /// Answer subscribe requests in order with `replies` (`None` = refuse),
    /// then end the connection.
    async fn subscribe_server(b: tokio::io::DuplexStream, replies: Vec<bool>) -> Vec<Value> {
        let mut r = BufReader::new(b);
        let mut seen = Vec::new();
        for ok in replies {
            let req: Request = read_message(&mut r).await.expect("read").expect("request");
            seen.push(req.params.clone());
            let resp = if ok {
                Response::ok(req.id, json!({}))
            } else {
                Response::err(
                    Some(req.id),
                    RpcError::new(code::INTERNAL_ERROR, "not here"),
                )
            };
            write_message(r.get_mut(), &resp).await.expect("reply");
        }
        seen
    }

    #[tokio::test]
    async fn a_refused_optional_topic_still_streams() {
        let (a, b) = tokio::io::duplex(4096);
        let server = tokio::spawn(subscribe_server(b, vec![true, false]));
        let mut client = Client::new(a);
        let mut ready = false;
        let end = forward(
            &mut client,
            vec!["services".into()],
            vec!["metrics".into()],
            None,
            || ready = true,
            |_| {},
        )
        .await;
        assert!(ready, "metrics refusal must not stop the stream");
        assert!(matches!(end, StreamEnd::Lost(_)), "{end:?}");
        let seen = server.await.expect("server");
        assert_eq!(seen[1]["topics"], json!(["metrics"]));
    }

    #[tokio::test]
    async fn a_refused_subscription_is_not_a_lost_connection() {
        let (a, b) = tokio::io::duplex(4096);
        let server = tokio::spawn(subscribe_server(b, vec![false]));
        let mut client = Client::new(a);
        let mut ready = false;
        let end = forward(
            &mut client,
            vec!["logs:gone".into()],
            Vec::new(),
            Some(5),
            || ready = true,
            |_| {},
        )
        .await;
        assert!(!ready);
        assert!(matches!(end, StreamEnd::Refused(_)), "{end:?}");
        server.await.expect("server");
    }

    #[tokio::test]
    async fn calls_report_a_missing_daemon() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = javal_env_core::paths::Paths::under(dir.path());
        let bridge = Bridge::new(Target::new(Endpoint::for_paths(&paths), None));
        let e = bridge
            .call("daemon.status", Value::Null)
            .await
            .expect_err("no daemon");
        assert_eq!(e.code, NOT_CONNECTED);
        let e = bridge
            .call("events.subscribe", Value::Null)
            .await
            .expect_err("not allowed");
        assert_eq!(e.code, code::METHOD_NOT_FOUND);
    }
}
