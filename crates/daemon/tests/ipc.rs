//! End-to-end test over the real IPC transport.

use javal_env_core::ipc::{Endpoint, IpcError, Listener, connect};
use javal_env_core::paths::Paths;
use javal_env_core::rpc::{PingResult, StatusResult, code, method};
use javal_env_daemon::{State, serve};
use serde_json::Value;

fn test_endpoint(dir: &std::path::Path) -> Endpoint {
    #[cfg(unix)]
    {
        Endpoint::new(
            dir.join("run")
                .join("d.sock")
                .to_string_lossy()
                .into_owned(),
        )
    }
    #[cfg(windows)]
    {
        // Tests run in parallel and the clock can read the same for two of
        // them, so a counter keeps every pipe name in this process unique.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let _ = dir;
        Endpoint::new(format!(
            r"\\.\pipe\javal-env-test-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ))
    }
}

#[tokio::test]
async fn ping_status_unknown_and_shutdown() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let endpoint = test_endpoint(tmp.path());
    let listener = Listener::bind(&endpoint).await.expect("bind");
    let state = State::new(endpoint.to_string(), Paths::under(tmp.path()), None);
    let server = tokio::spawn(serve(listener, state));

    let mut client = connect(&endpoint).await.expect("connect");
    let ping: PingResult = client
        .call_as(method::PING, Value::Null)
        .await
        .expect("ping");
    assert_eq!(ping.version, javal_env_core::VERSION);

    let status: StatusResult = client
        .call_as(method::STATUS, Value::Null)
        .await
        .expect("status");
    assert_eq!(status.pid, std::process::id());
    assert_eq!(status.endpoint, endpoint.to_string());

    match client.call("nope.nothing", Value::Null).await {
        Err(IpcError::Rpc(e)) => assert_eq!(e.code, code::METHOD_NOT_FOUND),
        other => panic!("expected method-not-found, got {other:?}"),
    }

    // A second daemon must not take over the same endpoint.
    assert!(matches!(
        Listener::bind(&endpoint).await,
        Err(IpcError::AlreadyRunning(_))
    ));

    client
        .call(method::SHUTDOWN, Value::Null)
        .await
        .expect("shutdown");
    server.await.expect("join").expect("serve");

    assert!(matches!(
        connect(&endpoint).await,
        Err(IpcError::NotRunning(_))
    ));
}
