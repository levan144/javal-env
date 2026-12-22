//! `events.subscribe` over a real connection: service status changes, log
//! lines and metrics arrive as pushed events, between ordinary replies.

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use javal_env_core::ipc::{Client, IpcError};
use javal_env_core::paths::Paths;
use javal_env_core::rpc::{Event, MetricsHistoryResult, TopicsResult, code, method, topic};
use javal_env_daemon::supervisor::ServiceSpec;
use javal_env_daemon::{State, handle_stream, services};
use serde_json::json;

const FAKE_ENV: &str = "JAVAL_ENV_TEST_FAKE";

#[test]
fn fake_service_main() {
    if std::env::var(FAKE_ENV).is_err() {
        return;
    }
    println!("fake up");
    let _ = std::io::stdout().flush();
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

fn fake_spec(dir: &Path, name: &str) -> ServiceSpec {
    ServiceSpec {
        name: name.into(),
        program: std::env::current_exe().expect("test exe"),
        args: vec![
            "--exact".into(),
            "fake_service_main".into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
        ],
        env: vec![(FAKE_ENV.into(), "run".into())],
        cwd: dir.to_path_buf(),
        stop: None,
        ports: vec![],
        idle_ports: vec![],
        log: dir.join("fake.log"),
        version_dir: None,
        stop_event: None,
        stop_timeout: None,
        outlive: None,
        after_stop: false,
    }
}

async fn next_event<S>(client: &mut Client<S>) -> Event
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    tokio::time::timeout(Duration::from_secs(10), client.next_event())
        .await
        .expect("an event in time")
        .expect("event")
}

/// Wait for a service event with `status`, skipping other events.
async fn wait_status<S>(client: &mut Client<S>, status: &str)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        if let Event::Service { service } = next_event(client).await
            && service.name == "nginx"
            && service.status == status
        {
            return;
        }
    }
}

#[tokio::test]
async fn subscribe_and_receive_events() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path());
    let state = State::new("test".into(), paths.clone(), None);
    let (a, b) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(handle_stream(b, state.clone()));
    let mut client = Client::new(a);

    // Bad topics are refused, and nothing is followed then.
    let err = client
        .call(
            method::EVENTS_SUBSCRIBE,
            json!({"topics": ["services", "bogus"]}),
        )
        .await
        .expect_err("bogus topic");
    assert!(
        matches!(err, IpcError::Rpc(ref e) if e.code == code::INVALID_PARAMS),
        "{err:?}"
    );
    let err = client
        .call(method::EVENTS_SUBSCRIBE, json!({"topics": ["logs:nope"]}))
        .await
        .expect_err("unknown service");
    assert!(
        matches!(err, IpcError::Rpc(ref e) if e.code == code::INVALID_PARAMS),
        "{err:?}"
    );

    let log = services::log_path(&paths, "nginx");
    std::fs::create_dir_all(log.parent().expect("logs dir")).expect("logs dir");
    std::fs::write(&log, "before\n").expect("log");

    let r: TopicsResult = client
        .call_as(
            method::EVENTS_SUBSCRIBE,
            json!({"topics": [topic::SERVICES, "logs:nginx", topic::SERVICES]}),
        )
        .await
        .expect("subscribe");
    assert_eq!(r.topics, vec!["logs:nginx", "services"]);

    // Status changes.
    state
        .supervisor()
        .start(fake_spec(tmp.path(), "nginx"))
        .await
        .expect("start");
    wait_status(&mut client, "running").await;

    // New log lines only (not the ones written before subscribing).
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&log)
        .expect("open log");
    f.write_all(b"hello\nworld\n").expect("write log");
    let mut got = Vec::new();
    while got.len() < 2 {
        if let Event::Log { service, lines } = next_event(&mut client).await {
            assert_eq!(service, "nginx");
            got.extend(lines);
        }
    }
    assert_eq!(got, vec!["hello", "world"]);

    // A normal call still works while events flow.
    let pong = client.call(method::PING, json!(null)).await.expect("ping");
    assert!(pong.get("version").is_some());

    state.supervisor().stop("nginx").await;
    wait_status(&mut client, "stopped").await;

    // Unsubscribe.
    let r: TopicsResult = client
        .call_as(
            method::EVENTS_UNSUBSCRIBE,
            json!({"topics": ["logs:nginx"]}),
        )
        .await
        .expect("unsubscribe");
    assert_eq!(r.topics, vec!["services"]);

    drop(client);
    let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
    state.supervisor().stop_all(false).await;
}

#[tokio::test]
async fn log_backlog_and_topic_limit() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path());
    let state = State::new("test".into(), paths.clone(), None);
    let (a, b) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(handle_stream(b, state.clone()));
    let mut client = Client::new(a);

    // Too many topics are refused before any is checked.
    let many: Vec<String> = (0..100).map(|i| format!("logs:x{i}")).collect();
    let err = client
        .call(method::EVENTS_SUBSCRIBE, json!({"topics": many}))
        .await
        .expect_err("too many");
    assert!(
        matches!(err, IpcError::Rpc(ref e) if e.message.contains("at most")),
        "{err:?}"
    );

    let log = services::log_path(&paths, "nginx");
    std::fs::create_dir_all(log.parent().expect("logs dir")).expect("logs dir");
    std::fs::write(&log, "one\ntwo\nthree\n").expect("log");
    client
        .call(
            method::EVENTS_SUBSCRIBE,
            json!({"topics": ["logs:nginx"], "log_lines": 2}),
        )
        .await
        .expect("subscribe");
    let Event::Log { lines, .. } = next_event(&mut client).await else {
        panic!("backlog first");
    };
    assert_eq!(lines, vec!["two", "three"]);
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&log)
        .expect("open log");
    f.write_all(b"four\n").expect("write log");
    let Event::Log { lines, .. } = next_event(&mut client).await else {
        panic!("new line");
    };
    assert_eq!(lines, vec!["four"]);

    drop(client);
    let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
}

#[cfg(any(windows, target_os = "linux"))]
#[tokio::test]
async fn metrics_follow_running_services() {
    let tmp = tempfile::tempdir().expect("tmp");
    let state = State::new("test".into(), Paths::under(tmp.path()), None);
    let (a, b) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(handle_stream(b, state.clone()));
    let mut client = Client::new(a);

    state
        .supervisor()
        .start(fake_spec(tmp.path(), "nginx"))
        .await
        .expect("start");
    client
        .call(
            method::EVENTS_SUBSCRIBE,
            json!({"topics": [topic::METRICS]}),
        )
        .await
        .expect("subscribe");
    let sample = loop {
        if let Event::Metrics { samples } = next_event(&mut client).await
            && let Some(s) = samples.into_iter().find(|s| s.service == "nginx")
        {
            break s;
        }
    };
    assert!(sample.processes >= 1, "{sample:?}");
    assert!(sample.memory_bytes > 0, "{sample:?}");

    let h: MetricsHistoryResult = client
        .call_as(method::METRICS_HISTORY, json!({"service": "nginx"}))
        .await
        .expect("history");
    assert!(!h.samples.is_empty());
    assert!(h.samples.iter().all(|s| s.service == "nginx"));

    drop(client);
    let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
    state.supervisor().stop_all(false).await;
}
