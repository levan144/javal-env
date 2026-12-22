//! PHP pools following site changes while a web server runs, end to end
//! with real child processes.
//!
//! This file has its own `main` (no libtest harness) so the same binary can
//! be copied in as a fake `php-cgi` and a fake `nginx`:
//! - `-b 127.0.0.1:<port> ...` listens on that port until killed (php-cgi);
//! - `... -s reload` / `... -k graceful` exits 0 at once (reloads);
//! - `--fake-server` sleeps until killed (nginx or Apache itself).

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
        .any(|a| a == "-b" || a == "reload" || a == "graceful" || a == "--fake-server")
    {
        fake(&args);
    }
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(pools_follow_sites());
    rt.block_on(failed_pool_does_not_block_reload());
    rt.block_on(pools_follow_each_server());
    rt.block_on(phpmyadmin_follows_its_module());
    println!("pools: 4 tests passed");
}

fn fake(args: &[String]) -> ! {
    if args.iter().any(|a| a == "reload" || a == "graceful") {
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
    start_fake_server(state, paths, "nginx", "nginx").await;
}

/// Start a fake web server `name` (binary `binary`) through the supervisor.
async fn start_fake_server(state: &State, paths: &Paths, name: &str, binary: &str) {
    let version_dir = paths.versions_dir().join(name).join("1.0.0");
    let program = exe(&version_dir, binary);
    std::fs::create_dir_all(version_dir.join("conf")).expect("conf");
    let state_dir = paths.data_dir().join("services").join(name);
    std::fs::create_dir_all(&state_dir).expect("state");
    state
        .supervisor()
        .start(ServiceSpec {
            name: name.into(),
            program,
            args: vec!["--fake-server".into()],
            env: vec![],
            cwd: state_dir,
            stop: None,
            ports: vec![],
            idle_ports: vec![],
            log: paths.logs_dir().join(format!("{name}.log")),
            version_dir: Some(version_dir),
            stop_event: None,
            stop_timeout: None,
            outlive: None,
            after_stop: None,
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
    // PHP sites then answer 503 (not 502 from a dead pool) and say why.
    let conf =
        std::fs::read_to_string(paths.data_dir().join("services/nginx/sites/site-shop.conf"))
            .expect("shop conf");
    assert!(conf.contains("return 503"), "{conf}");
    assert!(!conf.contains("fastcgi_pass"), "{conf}");
    let r = call(&state, method::SITES_LIST, Value::Null).await;
    let sites: javal_env_core::rpc::SitesResult =
        serde_json::from_value(r.result.expect("sites")).expect("sites");
    let shop = sites.sites.iter().find(|s| s.name == "shop").expect("shop");
    assert_eq!(shop.pool, None);
    assert!(
        shop.warnings
            .iter()
            .any(|w| w.contains("PHP module is off")),
        "{:?}",
        shop.warnings
    );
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

    state.supervisor().stop_all(false).await;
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
    state.supervisor().stop_all(false).await;
}

/// A pool runs while a server that has one of its sites runs: an Apache
/// site needs no pool while only Nginx runs, and stopping Nginx keeps the
/// pool that Apache still uses.
async fn pools_follow_each_server() {
    let (_tmp, state, paths, www) = setup().await;
    exe(&paths.versions_dir().join("php").join("8.3.9"), "php-cgi");
    let r = call(&state, method::MODULES_ENABLE, json!({"module": "apache"})).await;
    assert!(r.error.is_none(), "{r:?}");
    start_fake_nginx(&state, &paths).await;

    let r = call(
        &state,
        method::SITES_ADD,
        json!({"name": "shop", "root": www, "php": "8.3", "server": "apache"}),
    )
    .await;
    let info: javal_env_core::rpc::SiteInfo =
        serde_json::from_value(r.result.expect("added")).expect("info");
    assert_eq!(info.server, "apache");
    // The front proxy is on by default, so the URL has no port.
    assert_eq!(info.url, "http://shop.test/");
    assert!(
        info.warnings
            .iter()
            .any(|w| w.contains("jve install apache")),
        "{:?}",
        info.warnings
    );
    assert!(workers(&state).await.is_empty(), "Apache is not running");
    assert!(
        !paths
            .data_dir()
            .join("services/nginx/sites/site-shop.conf")
            .exists(),
        "Nginx does not serve an Apache site"
    );

    start_fake_server(&state, &paths, "apache", "httpd").await;
    let r = call(
        &state,
        method::SITES_ADD,
        json!({"name": "docs", "root": www}),
    )
    .await;
    assert!(r.error.is_none(), "{r:?}");
    assert_eq!(workers(&state).await, ["php-8.3-w1", "php-8.3-w2"]);
    let conf = std::fs::read_to_string(
        paths
            .data_dir()
            .join("services/apache/sites/site-shop.conf"),
    )
    .expect("apache site");
    assert!(conf.contains("balancer://javal_env_php_8_3"), "{conf}");
    assert!(conf.contains("127.0.0.1:8080"), "{conf}");

    // A restart that cannot start Apache again (its newest version has no
    // httpd) leaves no pool running that only Apache needed.
    let r = call(&state, method::SITES_REMOVE, json!({"name": "docs"})).await;
    assert!(r.error.is_none(), "{r:?}");
    std::fs::create_dir_all(paths.versions_dir().join("apache").join("9.9.9")).expect("mkdir");
    let r = call(
        &state,
        method::SERVICES_RESTART,
        json!({"service": "apache"}),
    )
    .await;
    assert!(r.error.is_some(), "{r:?}");
    assert!(workers(&state).await.is_empty());
    std::fs::remove_dir(paths.versions_dir().join("apache").join("9.9.9")).expect("rmdir");
    start_fake_server(&state, &paths, "apache", "httpd").await;
    call(
        &state,
        method::SITES_ADD,
        json!({"name": "docs", "root": www}),
    )
    .await;
    assert_eq!(workers(&state).await.len(), 2);

    // Nginx stops: Apache still needs the pool.
    let r = call(&state, method::SERVICES_STOP, json!({"service": "nginx"})).await;
    assert!(r.error.is_none(), "{r:?}");
    assert_eq!(workers(&state).await.len(), 2);
    // Apache stops: nothing needs it any more.
    let r = call(&state, method::SERVICES_STOP, json!({"service": "apache"})).await;
    assert!(r.error.is_none(), "{r:?}");
    assert!(workers(&state).await.is_empty());
    state.supervisor().stop_all(false).await;
}

/// The built-in phpMyAdmin site comes and goes with its module and its
/// installed versions, and the running server follows.
async fn phpmyadmin_follows_its_module() {
    let (_tmp, state, paths, _www) = setup().await;
    exe(&paths.versions_dir().join("php").join("8.3.9"), "php-cgi");
    let pma = paths.versions_dir().join("phpmyadmin").join("5.2.2");
    std::fs::create_dir_all(&pma).expect("phpmyadmin");
    start_fake_nginx(&state, &paths).await;
    let site_conf = paths
        .data_dir()
        .join("services/nginx/sites/site-phpmyadmin.conf");
    let names = |r: Response| -> Vec<String> {
        let list: javal_env_core::rpc::SitesResult =
            serde_json::from_value(r.result.expect("sites")).expect("sites");
        list.sites.into_iter().map(|s| s.name).collect()
    };

    let r = call(
        &state,
        method::MODULES_ENABLE,
        json!({"module": "phpmyadmin"}),
    )
    .await;
    assert!(r.error.is_none(), "{r:?}");
    assert_eq!(
        names(call(&state, method::SITES_LIST, json!({})).await),
        ["phpmyadmin"]
    );
    assert!(site_conf.is_file(), "site written on enable");
    assert!(pma.join("config.inc.php").is_file(), "config written");
    assert_eq!(workers(&state).await, ["php-8.3-w1", "php-8.3-w2"]);
    let r = call(&state, method::HOSTS_STATUS, json!({})).await;
    let st: javal_env_core::rpc::HostsStatus =
        serde_json::from_value(r.result.expect("hosts")).expect("hosts");
    assert_eq!(st.wanted, ["phpmyadmin.test"]);

    let r = call(&state, method::SITES_REMOVE, json!({"name": "phpmyadmin"})).await;
    assert_eq!(r.error.expect("built in").code, code::INVALID_PARAMS);

    let r = call(
        &state,
        method::VERSIONS_REMOVE,
        json!({"tool": "phpmyadmin", "version": "5.2.2"}),
    )
    .await;
    assert!(r.error.is_none(), "{r:?}");
    assert!(names(call(&state, method::SITES_LIST, json!({})).await).is_empty());
    assert!(!site_conf.exists(), "site dropped with its last version");
    assert!(workers(&state).await.is_empty(), "pool stopped");

    std::fs::create_dir_all(&pma).expect("phpmyadmin again");
    let r = call(
        &state,
        method::MODULES_DISABLE,
        json!({"module": "phpmyadmin"}),
    )
    .await;
    assert!(r.error.is_none(), "{r:?}");
    let r = call(
        &state,
        method::MODULES_ENABLE,
        json!({"module": "phpmyadmin"}),
    )
    .await;
    assert!(r.error.is_none(), "{r:?}");
    assert!(site_conf.is_file(), "back on enable");
    let r = call(
        &state,
        method::MODULES_DISABLE,
        json!({"module": "phpmyadmin"}),
    )
    .await;
    assert!(r.error.is_none(), "{r:?}");
    assert!(!site_conf.exists(), "gone on disable");
    assert!(workers(&state).await.is_empty());
    state.supervisor().stop_all(false).await;
}
