//! `services.*` through the RPC dispatcher, with the supervisor running a
//! fake service (this test binary run again with `JAVAL_ENV_TEST_FAKE`).

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use javal_env_core::paths::Paths;
use javal_env_core::rpc::{Request, Response, ServicesResult, code, method};
use javal_env_daemon::supervisor::ServiceSpec;
use javal_env_daemon::{State, dispatch};
use serde_json::{Value, json};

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

fn fake_spec(dir: &Path, name: &str, version_dir: Option<&Path>) -> ServiceSpec {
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
        log: dir.join("logs").join(format!("{name}.log")),
        version_dir: version_dir.map(Path::to_path_buf),
        stop_event: None,
        stop_timeout: None,
        outlive: None,
        after_stop: None,
    }
}

async fn call(state: &State, m: &str, params: Value) -> Response {
    dispatch(Request::new(1, m, params), state).await
}

fn err_code(r: &Response) -> i64 {
    r.error.as_ref().map(|e| e.code).expect("an error")
}

fn nginx_status(r: &Response) -> String {
    let list: ServicesResult =
        serde_json::from_value(r.result.clone().expect("result")).expect("services result");
    list.services
        .iter()
        .find(|s| s.name == "nginx")
        .map(|s| s.status.clone())
        .expect("nginx listed")
}

#[tokio::test]
async fn list_start_errors_and_logs() {
    let tmp = tempfile::tempdir().expect("tmp");
    let state = State::new("test".into(), Paths::under(tmp.path()), None);

    let r = call(&state, method::SERVICES_LIST, Value::Null).await;
    assert_eq!(nginx_status(&r), "stopped");

    // Not installed yet.
    let r = call(&state, method::SERVICES_START, json!({"service": "nginx"})).await;
    assert_eq!(err_code(&r), code::NOT_FOUND, "{r:?}");

    // Unknown service.
    let r = call(&state, method::SERVICES_START, json!({"service": "nope"})).await;
    assert_eq!(err_code(&r), code::NOT_FOUND, "{r:?}");

    // Module off.
    let r = call(&state, method::MODULES_DISABLE, json!({"module": "nginx"})).await;
    assert!(r.error.is_none(), "{r:?}");
    let r = call(&state, method::SERVICES_START, json!({"service": "nginx"})).await;
    assert_eq!(err_code(&r), code::MODULE_DISABLED, "{r:?}");

    // Logs of a service that never ran: empty, not an error.
    let r = call(&state, method::SERVICES_LOGS, json!({"service": "nginx"})).await;
    assert!(r.error.is_none(), "{r:?}");
}

#[tokio::test]
async fn disabling_a_module_stops_its_services() {
    let tmp = tempfile::tempdir().expect("tmp");
    let state = State::new("test".into(), Paths::under(tmp.path()), None);
    state
        .supervisor()
        .start(fake_spec(tmp.path(), "nginx", None))
        .await
        .expect("start fake");

    let r = call(&state, method::SERVICES_LIST, Value::Null).await;
    assert_eq!(nginx_status(&r), "running");

    let r = call(&state, method::MODULES_DISABLE, json!({"module": "nginx"})).await;
    assert!(r.error.is_none(), "{r:?}");
    let r = call(&state, method::SERVICES_LIST, Value::Null).await;
    assert_eq!(nginx_status(&r), "stopped");
}

#[tokio::test]
async fn a_start_between_two_tries_starts_afresh() {
    let tmp = tempfile::tempdir().expect("tmp");
    let state = State::new("test".into(), Paths::under(tmp.path()), None);
    // Without the variable the fake ends at once, like a server that crashes.
    let mut spec = fake_spec(tmp.path(), "nginx", None);
    spec.env.clear();
    state.supervisor().start(spec).await.expect("start fake");
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while nginx_status(&call(&state, method::SERVICES_LIST, Value::Null).await) != "restarting" {
        assert!(std::time::Instant::now() < deadline, "it never crashed");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Nginx itself is not installed: only a new start can say so.
    let r = call(&state, method::SERVICES_START, json!({"service": "nginx"})).await;
    assert_eq!(err_code(&r), code::NOT_FOUND, "{r:?}");
}

#[tokio::test]
async fn version_in_use_cannot_be_removed() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path());
    let vdir = paths.versions_dir().join("nginx").join("1.0.0");
    std::fs::create_dir_all(&vdir).expect("version dir");
    let state = State::new("test".into(), paths, None);
    state
        .supervisor()
        .start(fake_spec(tmp.path(), "nginx", Some(&vdir)))
        .await
        .expect("start fake");

    let r = call(
        &state,
        method::VERSIONS_REMOVE,
        json!({"tool": "nginx", "version": "1.0.0"}),
    )
    .await;
    assert_eq!(err_code(&r), code::INVALID_PARAMS, "{r:?}");
    assert!(vdir.exists());

    state.supervisor().stop_all(false).await;
}
