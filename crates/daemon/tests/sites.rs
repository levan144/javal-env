//! `sites.*` through the RPC dispatcher, and PHP pools stopping with the
//! PHP module. Pool workers are faked with this test binary.

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use javal_env_core::paths::Paths;
use javal_env_core::rpc::{Request, Response, ServicesResult, SiteInfo, SitesResult, code, method};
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

fn fake_worker(dir: &Path, name: &str) -> ServiceSpec {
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
        version_dir: None,
        stop_event: None,
        stop_timeout: None,
        outlive: None,
    }
}

async fn call(state: &State, m: &str, params: Value) -> Response {
    dispatch(Request::new(1, m, params), state).await
}

fn install_php(paths: &Paths, version: &str) {
    let dir = paths.versions_dir().join("php").join(version);
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(
        dir.join(format!("php-cgi{}", std::env::consts::EXE_SUFFIX)),
        b"",
    )
    .expect("exe");
}

#[tokio::test]
async fn add_list_remove() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path().join("home"));
    let www = tmp.path().join("www");
    std::fs::create_dir_all(&www).expect("www");
    install_php(&paths, "8.3.14");
    let state = State::new("test".into(), paths, None);
    state.disable_hosts_helper();
    let root = www.display().to_string();

    let r = call(
        &state,
        method::SITES_ADD,
        json!({"name": "shop", "root": root, "php": "8.3"}),
    )
    .await;
    let info: SiteInfo = serde_json::from_value(r.result.expect("added")).expect("info");
    assert_eq!(info.pool.as_deref(), Some("php-8.3"));
    // Only the hosts helper and the missing Nginx (neither installed
    // here) may complain.
    assert!(
        info.warnings
            .iter()
            .all(|w| w.contains("will not resolve") || w.contains("jve install nginx")),
        "{:?}",
        info.warnings
    );

    let r = call(
        &state,
        method::SITES_ADD,
        json!({"name": "Bad Name", "root": root}),
    )
    .await;
    assert_eq!(r.error.expect("refused").code, code::INVALID_PARAMS);

    let r = call(&state, method::SITES_LIST, Value::Null).await;
    let list: SitesResult = serde_json::from_value(r.result.expect("list")).expect("sites");
    assert_eq!(list.sites.len(), 1);

    // The pool shows as a service while a site needs it.
    let r = call(&state, method::SERVICES_LIST, Value::Null).await;
    let services: ServicesResult =
        serde_json::from_value(r.result.expect("services")).expect("services");
    let pool = services
        .services
        .iter()
        .find(|s| s.name == "php-8.3")
        .expect("pool listed");
    assert_eq!(pool.status, "stopped");
    assert_eq!(pool.ports.len(), 4);

    let r = call(&state, method::SITES_REMOVE, json!({"name": "shop"})).await;
    assert!(r.error.is_none(), "{r:?}");
    let r = call(&state, method::SITES_REMOVE, json!({"name": "shop"})).await;
    assert_eq!(r.error.expect("gone").code, code::NOT_FOUND);
}

#[tokio::test]
async fn disabling_php_stops_pools() {
    let tmp = tempfile::tempdir().expect("tmp");
    let state = State::new("test".into(), Paths::under(tmp.path()), None);
    state.disable_hosts_helper();
    state
        .supervisor()
        .start(fake_worker(tmp.path(), "php-8.3-w1"))
        .await
        .expect("start fake worker");
    let r = call(&state, method::MODULES_DISABLE, json!({"module": "php"})).await;
    assert!(r.error.is_none(), "{r:?}");
    assert!(state.supervisor().names().await.is_empty());
}
