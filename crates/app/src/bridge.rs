//! The app's link to the daemon, kept free of Tauri types so it is tested
//! like any other crate.
//!
//! - One connection answers the window's calls (`rpc`), reconnecting (and
//!   starting the daemon) when it drops.
//! - One more connection per followed stream (status and metrics; each
//!   open log) forwards pushed events. Event connections never carry calls,
//!   so a call can never steal an event or the other way round.

use std::path::PathBuf;
use std::time::Duration;

use javal_env_core::ipc::{Client, Endpoint, IpcError, connect};
use javal_env_core::launch::{self, DaemonClient};
use javal_env_core::rpc::{Event, RpcError, TopicsParams, code, method};
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Mutex;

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
/// bridge's own connections, and `helper.*` methods other than install and
/// uninstall are for the hosts helper's pipe, not the daemon.
pub fn check_method(m: &str) -> Result<(), UiError> {
    const AREAS: [&str; 9] = [
        "daemon", "versions", "modules", "services", "db", "sites", "tls", "hosts", "metrics",
    ];
    let allowed = match m.split_once('.') {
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

/// Where the daemon lives and how to start it.
#[derive(Debug, Clone)]
pub struct Target {
    pub endpoint: Endpoint,
    /// `javal-envd` to start when none runs; `None` only connects.
    pub daemon: Option<PathBuf>,
}

impl Target {
    pub async fn connect(&self) -> Result<DaemonClient, IpcError> {
        match &self.daemon {
            Some(exe) => launch::connect_or_start(&self.endpoint, exe).await,
            None => connect(&self.endpoint).await,
        }
    }
}

/// The calls connection.
#[derive(Debug)]
pub struct Bridge {
    target: Target,
    conn: Mutex<Option<DaemonClient>>,
}

impl Bridge {
    pub fn new(target: Target) -> Self {
        Self {
            target,
            conn: Mutex::new(None),
        }
    }

    pub fn target(&self) -> &Target {
        &self.target
    }

    /// Call a daemon method. A dropped connection is replaced once, so a
    /// daemon restart between calls goes unnoticed.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, UiError> {
        check_method(method)?;
        let mut conn = self.conn.lock().await;
        let mut last = None;
        for _ in 0..2 {
            if conn.is_none() {
                *conn = Some(self.target.connect().await?);
            }
            let Some(c) = conn.as_mut() else { break };
            match c.call(method, params.clone()).await {
                Ok(v) => return Ok(v),
                Err(IpcError::Rpc(e)) => return Err(e.into()),
                Err(e) => {
                    *conn = None;
                    last = Some(e);
                }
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

/// Subscribe on `client` and hand every event to `emit` until the
/// connection fails. Returns why it ended.
pub async fn forward<S>(
    client: &mut Client<S>,
    topics: Vec<String>,
    log_lines: Option<usize>,
    mut subscribed: impl FnMut(),
    mut emit: impl FnMut(Event),
) -> IpcError
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let params = TopicsParams { topics, log_lines };
    let params = match serde_json::to_value(params) {
        Ok(p) => p,
        Err(e) => return e.into(),
    };
    if let Err(e) = client.call(method::EVENTS_SUBSCRIBE, params).await {
        return e;
    }
    subscribed();
    loop {
        match client.next_event().await {
            Ok(ev) => emit(ev),
            Err(e) => return e,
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
    fn method_allowlist() {
        for ok in [
            "services.start",
            "sites.add",
            "metrics.history",
            "helper.install",
            "daemon.status",
        ] {
            assert!(check_method(ok).is_ok(), "{ok}");
        }
        for bad in [
            "events.subscribe",
            "helper.set_hosts",
            "helper.ping",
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
            Some(5),
            || ready = true,
            |ev| got.push(ev),
        )
        .await;
        assert!(ready);
        assert!(matches!(end, IpcError::Closed | IpcError::Io(_)), "{end:?}");
        assert_eq!(got.len(), 2);
        server.await.expect("server");
    }

    #[tokio::test]
    async fn calls_report_a_missing_daemon() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = javal_env_core::paths::Paths::under(dir.path());
        let bridge = Bridge::new(Target {
            endpoint: Endpoint::for_paths(&paths),
            daemon: None,
        });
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
