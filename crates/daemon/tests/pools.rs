//! PHP pools following site changes while a web server runs, end to end
//! with real child processes.
//!
//! This file has its own `main` (no libtest harness) so the same binary can
//! be copied in as a fake `php-cgi` and a fake `nginx`:
//! - `-b 127.0.0.1:<port> ...` listens on that port until killed (php-cgi);
//! - `... -s reload` exits 0 at once (nginx reload);
//! - `--fake-nginx` sleeps until killed (nginx itself).

use std::path::{Path, PathBuf};
use std::time::Duration;

use javal_env_core::paths::Paths;
use javal_env_core::rpc::{Request, Response, ServicesResult, SiteRemoved, code, method};
use javal_env_daemon::supervisor::ServiceSpec;
use javal_env_daemon::{State, dispatch};
use serde_json::{Value, json};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args
        .iter()
        .any(|a| a == "-b" || a == "reload" || a == "--fake-nginx")
    {
        fake(&args);
    }
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(pools_follow_sites());
    rt.block_on(failed_pool_does_not_block_reload());
    println!("pools: 2 tests passed");
}

fn fake(args: &[String]) -> ! {
    if args.iter().any(|a| a == "reload") {
        std::process::exit(0);
    }
    if let Some(i) = args.iter().position(|a| a == "-b") {
        let addr = args.get(i + 1).expect("address after -b");
        let listener = std::net::TcpListener::bind(addr).expect("bind fake php-cgi");
        for conn in listener.incoming() {
            drop(conn);
        }
    }
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

fn exe(dir: &Path, name: &str) -> PathBuf {
    std::fs::create_dir_all(dir).expect("mkdir");
    let path = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(std::env::current_exe().expect("test exe"), &path).expect("copy fake");
    path
}

async fn call(state: &State, m: &str, params: Value) -> Response {
    dispatch(Request::new(1, m, params), state).await
}

/// Start a fake nginx straight through the supervisor (no port 80 needed).
async fn start_fake_nginx(state: &State, paths: &Paths) {
    let version_dir = paths.versions_dir().join("nginx").join("1.0.0");
    let program = exe(&version_dir, "nginx");
    std::fs::create_dir_all(version_dir.join("conf")).expect("conf");
    let state_dir = paths.data_dir().join("services").join("nginx");
    std::fs::create_dir_all(&state_dir).expect("state");
    state
        .supervisor()
        .start(ServiceSpec {
            name: "nginx".into(),
            program,
            args: vec!["--fake-nginx".into()],
            env: vec![],
            cwd: state_dir,
            stop: None,
            ports: vec![],
            log: paths.logs_dir().join("nginx.log"),
            version_dir: Some(version_dir),
            stop_event: None,
            stop_timeout: None,
        })
        .await
        .expect("fake nginx");
}

async fn workers(state: &State) -> Vec<String> {
    let mut names: Vec<String> = state
        .supervisor()
        .names()
        .await
        .into_iter()
        .filter(|n| n.starts_with("php-"))
        .collect();
    names.sort();
    names
}

async fn setup() -> (tempfile::TempDir, std::sync::Arc<State>, Paths, String) {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path().join("home"));
    std::fs::create_dir_all(paths.config_dir()).expect("config");
    std::fs::write(paths.config_file(), "[php]\nworkers = 2\n").expect("config");
    let www = tmp.path().join("www");
    std::fs::create_dir_all(&www).expect("www");
    let state = State::new("test".into(), paths.clone(), None);
    state.disable_hosts_helper();
    (tmp, state, paths, www.display().to_string())
}

async fn pools_follow_sites() {
    let (_tmp, state, paths, www) = setup().await;
    exe(&paths.versions_dir().join("php").join("8.3.9"), "php-cgi");
    start_fake_nginx(&state, &paths).await;

    let r = call(
        &state,
        method::SITES_ADD,
        json!({"name": "shop", "root": www, "php": "8.3"}),
    )
    .await;
    assert!(r.error.is_none(), "{r:?}");
    assert_eq!(workers(&state).await, ["php-8.3-w1", "php-8.3-w2"]);
    let first = state
        .supervisor()
        .active_spec("php-8.3-w1")
        .await
        .expect("running");
    assert!(
        first
            .program
            .starts_with(paths.versions_dir().join("php/8.3.9"))
    );
    let site_conf = paths.data_dir().join("services/nginx/sites/site-shop.conf");
    assert!(site_conf.is_file(), "site config written");

    // A newer patch: the next change moves the pool onto it.
    exe(&paths.versions_dir().join("php").join("8.3.14"), "php-cgi");
    let r = call(
        &state,
        method::SITES_ADD,
        json!({"name": "docs", "root": www}),
    )
    .await;
    assert!(r.error.is_none(), "{r:?}");
    let moved = state
        .supervisor()
        .active_spec("php-8.3-w1")
        .await
        .expect("running");
    assert!(
        moved
            .program
            .starts_with(paths.versions_dir().join("php/8.3.14"))
    );

    let r = call(&state, method::SERVICES_LIST, Value::Null).await;
    let list: ServicesResult = serde_json::from_value(r.result.expect("list")).expect("list");
    let pool = list
        .services
        .iter()
        .find(|s| s.name == "php-8.3")
        .expect("pool");
    assert_eq!(pool.status, "running");
    assert_eq!(pool.version.as_deref(), Some("8.3.14"));

    // Turning PHP off stops the pool, and site changes do not restart it.
    let r = call(&state, method::MODULES_DISABLE, json!({"module": "php"})).await;
    assert!(r.error.is_none(), "{r:?}");
    assert!(workers(&state).await.is_empty());
    let r = call(
        &state,
        method::SITES_ADD,
        json!({"name": "blog", "root": www}),
    )
    .await;
    assert!(r.error.is_none(), "{r:?}");
    assert!(workers(&state).await.is_empty());
    let r = call(
        &state,
        method::SERVICES_START,
        json!({"service": "php-8.3"}),
    )
    .await;
    assert_eq!(r.error.expect("php off").code, code::MODULE_DISABLED);

    // Back on: removing the last PHP site stops the pool.
    let r = call(&state, method::MODULES_ENABLE, json!({"module": "php"})).await;
    assert!(r.error.is_none(), "{r:?}");
    call(
        &state,
        method::SITES_ADD,
        json!({"name": "docs", "root": www}),
    )
    .await;
    assert_eq!(workers(&state).await.len(), 2);
    let r = call(&state, method::SITES_REMOVE, json!({"name": "shop"})).await;
    let removed: SiteRemoved = serde_json::from_value(r.result.expect("removed")).expect("r");
    assert!(removed.warnings.is_empty(), "{:?}", removed.warnings);
    assert!(workers(&state).await.is_empty());
    assert!(!site_conf.exists());

    state.supervisor().stop_all().await;
}

async fn failed_pool_does_not_block_reload() {
    let (_tmp, state, paths, www) = setup().await;
    // PHP 8.2 is installed but has no php-cgi: its pool cannot start.
    std::fs::create_dir_all(paths.versions_dir().join("php").join("8.2.1")).expect("mkdir");
    exe(&paths.versions_dir().join("php").join("8.3.9"), "php-cgi");
    start_fake_nginx(&state, &paths).await;
    call(
        &state,
        method::SITES_ADD,
        json!({"name": "new", "root": www, "php": "8.3"}),
    )
    .await;
    // The 8.2 site is refused at add time (no php-cgi is fine for the
    // version check), so write it by hand as a user could.
    let site = format!("name = \"old\"\nroot = {:?}\nphp = \"8.2\"\n", www);
    std::fs::write(
        javal_env_core::site::sites_dir(&paths).join("old.toml"),
        site,
    )
    .expect("write site");
    let r = call(
        &state,
        method::SITES_ADD,
        json!({"name": "docs", "root": www}),
    )
    .await;
    let info: javal_env_core::rpc::SiteInfo =
        serde_json::from_value(r.result.expect("still saved")).expect("info");
    assert!(
        info.warnings.iter().any(|w| w.contains("php-8.2")),
        "{:?}",
        info.warnings
    );
    // The healthy pool still runs.
    assert_eq!(workers(&state).await, ["php-8.3-w1", "php-8.3-w2"]);
    state.supervisor().stop_all().await;
}
