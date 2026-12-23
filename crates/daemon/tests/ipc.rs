//! End-to-end test over the real IPC transport.

use std::time::{Duration, Instant};

use javal_env_core::ipc::{Endpoint, IpcError, Listener, connect};
use javal_env_core::launch;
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

/// A daemon that starts while the last one stops its services waits for it.
#[tokio::test]
async fn a_new_daemon_waits_for_the_last_one() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(tmp.path());
    std::fs::create_dir_all(paths.data_dir()).expect("data folder");
    // Nothing to wait for before the first daemon.
    let me = std::process::id();
    launch::wait_stopped(&paths, me).await.expect("no lock yet");
    let last = launch::hold_data(&paths).await.expect("lock");
    // A daemon that has been replaced is gone.
    launch::wait_stopped(&paths, me + 1)
        .await
        .expect("replaced");

    let endpoint = test_endpoint(tmp.path());
    let mut daemon = std::process::Command::new(env!("CARGO_BIN_EXE_javal-envd"))
        .args(["--endpoint", endpoint.as_str()])
        .env("JAVAL_ENV_HOME", tmp.path())
        .spawn()
        .expect("start the daemon");
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut client = loop {
        match connect(&endpoint).await {
            Ok(c) => break c,
            Err(e) => assert!(Instant::now() < deadline, "{e}"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    // On Windows a pipe that nobody accepts has room for one client only.
    let mut second = connect(&endpoint).await.expect("second client");
    let mut third = connect(&endpoint).await.expect("third client");
    let mut ping = Box::pin(client.call(method::PING, Value::Null));
    let early = tokio::time::timeout(Duration::from_millis(300), &mut ping).await;
    assert!(early.is_err(), "answered next to the last daemon");
    drop(last);
    ping.await.expect("answers once it is alone");
    for c in [&mut second, &mut third] {
        c.call(method::PING, Value::Null).await.expect("ping");
    }
    let pid = daemon.id();
    client
        .call(method::SHUTDOWN, Value::Null)
        .await
        .expect("shutdown");
    launch::wait_stopped(&paths, pid).await.expect("stopped");
    assert!(daemon.wait().expect("exit").success());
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
