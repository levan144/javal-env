//! `sites.*` through the RPC dispatcher, and PHP pools stopping with the
//! PHP module. Pool workers are faked with this test binary.

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use javal_env_core::paths::Paths;
use javal_env_core::rpc::{
    Request, Response, ServicesResult, SiteDetected, SiteInfo, SitesResult, code, method,
};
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
        after_stop: None,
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

    // Only what is given changes.
    let r = call(
        &state,
        method::SITES_UPDATE,
        json!({"name": "shop", "server": "apache"}),
    )
    .await;
    let info: SiteInfo = serde_json::from_value(r.result.expect("updated")).expect("info");
    assert_eq!(
        (info.server.as_str(), info.php.as_deref()),
        ("apache", Some("8.3"))
    );
    let r = call(
        &state,
        method::SITES_UPDATE,
        json!({"name": "shop", "sever": "nginx"}),
    )
    .await;
    assert_eq!(r.error.expect("typo").code, code::INVALID_PARAMS);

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

#[tokio::test]
async fn path_rules_through_rpc() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path());
    // With the proxy off nothing binds ports 80/443 in this test.
    std::fs::create_dir_all(paths.config_dir()).expect("config dir");
    std::fs::write(paths.config_file(), "[services]\nfront_proxy = false\n").expect("config");
    let state = State::new("test".into(), paths.clone(), None);
    let www = tmp.path().join("www");
    std::fs::create_dir_all(&www).expect("www");
    let add = json!({"name": "shop", "root": www.display().to_string()});
    let r = call(&state, method::SITES_ADD, add.clone()).await;
    assert!(r.error.is_none(), "{r:?}");

    let rules = json!({"name": "shop", "routes": [{"path": "/socket", "port": 6001}]});
    let r = call(&state, method::SITES_SET_ROUTES, rules).await;
    let info: SiteInfo = serde_json::from_value(r.result.clone().expect("result")).expect("info");
    assert_eq!(info.routes.len(), 1);
    assert!(
        info.warnings
            .iter()
            .any(|w| w.contains("front proxy is off")),
        "{:?}",
        info.warnings
    );

    // Adding the site again keeps its rules unless new ones are given.
    let r = call(&state, method::SITES_ADD, add.clone()).await;
    let info: SiteInfo = serde_json::from_value(r.result.clone().expect("result")).expect("info");
    assert_eq!(info.routes[0].port, 6001, "kept");
    let mut cleared = add;
    cleared["routes"] = json!([]);
    let r = call(&state, method::SITES_ADD, cleared).await;
    let info: SiteInfo = serde_json::from_value(r.result.clone().expect("result")).expect("info");
    assert!(info.routes.is_empty(), "cleared");

    for bad in [
        json!({"name": "nope", "routes": []}),
        json!({"name": "shop", "routes": [{"path": "socket", "port": 6001}]}),
        json!({"name": "shop", "routes": [{"path": "/x", "port": 443}]}),
    ] {
        let r = call(&state, method::SITES_SET_ROUTES, bad.clone()).await;
        assert!(r.error.is_some(), "{bad}");
    }
    let r = call(
        &state,
        method::SITES_SET_ROUTES,
        json!({"name": "nope", "routes": []}),
    )
    .await;
    assert_eq!(r.error.as_ref().map(|e| e.code), Some(code::NOT_FOUND));

    // An app site needs no folder.
    let r = call(
        &state,
        method::SITES_ADD,
        json!({"name": "api", "proxy": 3000}),
    )
    .await;
    let info: SiteInfo = serde_json::from_value(r.result.clone().expect("result")).expect("info");
    assert_eq!(
        (info.proxy, info.server.as_str(), info.root.as_str()),
        (Some(3000), "app", "")
    );
    assert_eq!(info.url, "http://api.test/");
}

#[tokio::test]
async fn on_demand_through_rpc() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path());
    std::fs::create_dir_all(paths.config_dir()).expect("config dir");
    std::fs::write(paths.config_file(), "[services]\nfront_proxy = false\n").expect("config");
    let state = State::new("test".into(), paths.clone(), None);

    let on = json!({"service": "nginx", "enabled": true});
    let r = call(&state, method::SERVICES_SET_ON_DEMAND, on).await;
    let e = r.error.expect("refused without the front proxy");
    assert!(e.message.contains("front proxy"), "{}", e.message);
    let r = call(
        &state,
        method::SERVICES_SET_ON_DEMAND,
        json!({"service": "php-8.3", "enabled": true}),
    )
    .await;
    assert!(r.error.expect("a pool").message.contains("PHP pool"));
    let r = call(
        &state,
        method::SERVICES_SET_ON_DEMAND,
        json!({"service": "nginx", "enabled": false, "extra": 1}),
    )
    .await;
    assert!(r.error.is_some(), "unknown fields are refused");

    let r = call(
        &state,
        method::SERVICES_SET_ON_DEMAND,
        json!({"service": "nginx", "enabled": false}),
    )
    .await;
    let info: javal_env_core::rpc::ServiceInfo =
        serde_json::from_value(r.result.expect("off works")).expect("info");
    assert_eq!((info.status.as_str(), info.on_demand), ("stopped", None));
    assert!(info.on_demand_capable);

    // Set while the proxy was on, then the proxy went off: kept, inactive.
    std::fs::write(
        paths.config_file(),
        "[services]\nfront_proxy = false\n[on_demand.nginx]\nidle_minutes = 7\n",
    )
    .expect("config");
    let r = call(&state, method::SERVICES_LIST, Value::Null).await;
    let list: javal_env_core::rpc::ServicesResult =
        serde_json::from_value(r.result.expect("list")).expect("list");
    let nginx = list
        .services
        .iter()
        .find(|s| s.name == "nginx")
        .expect("nginx");
    assert_eq!(nginx.status, "stopped", "cannot wake, so not sleeping");
    let d = nginx.on_demand.as_ref().expect("kept");
    assert_eq!((d.idle_minutes, d.active), (7, false));
    let maria = list
        .services
        .iter()
        .find(|s| s.name == "mariadb")
        .expect("mariadb");
    assert!(maria.on_demand.is_none(), "off unless asked for");
}

#[tokio::test]
async fn detect_a_project_then_add_it() {
    let dir = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(dir.path());
    let state = State::new("test".into(), paths, None);
    let shop = dir.path().join("My Shop");
    std::fs::create_dir_all(shop.join("public")).expect("public");
    std::fs::write(shop.join("artisan"), "").expect("artisan");
    std::fs::write(shop.join("public/index.php"), "").expect("index");

    let r = call(&state, method::SITES_DETECT, json!({"folder": shop})).await;
    let d: SiteDetected = serde_json::from_value(r.result.expect("found")).expect("detected");
    assert_eq!((d.label.as_deref(), d.php), (Some("Laravel"), true));
    assert_eq!(d.root, shop.join("public").display().to_string());

    let add = json!({"name": d.name, "root": d.root});
    let r = call(&state, method::SITES_ADD, add).await;
    let info: SiteInfo = serde_json::from_value(r.result.expect("added")).expect("info");
    assert_eq!(
        (info.name.as_str(), info.project.as_deref()),
        ("my-shop", Some("Laravel"))
    );
    assert_eq!(info.folder, shop.display().to_string());

    for bad in [
        json!({"folder": "public"}),
        json!({"folder": shop.join("gone")}),
    ] {
        let r = call(&state, method::SITES_DETECT, bad).await;
        assert_eq!(r.error.expect("refused").code, code::INVALID_PARAMS);
    }
}
