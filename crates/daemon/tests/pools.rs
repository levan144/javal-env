//! PHP pools following site changes while a web server runs, end to end
//! with real child processes.
//!
//! This file has its own `main` (no libtest harness) so the same binary can
//! be copied in as a fake `php-cgi` and a fake `nginx`:
//! - `-b 127.0.0.1:<port> ...` listens on that port until killed (php-cgi);
//! - `-m` names what the `php.ini` cannot load (php-cgi);
//! - `... -s reload` / `... -k graceful` / `... -t` exits at once: 1 when a
//!   site's own rules say `refuse_me`, 0 otherwise (reloads and tests);
//! - `--fake-server` sleeps until killed (nginx or Apache itself).

use std::path::{Path, PathBuf};
use std::time::Duration;

use javal_env_core::paths::Paths;
use javal_env_core::rpc::{
    PhpInfo, PhpResult, Request, Response, ServicesResult, SiteConfig, SiteRemoved, code, method,
};
use javal_env_daemon::supervisor::{ServiceSpec, Status};
use javal_env_daemon::{State, dispatch};
use serde_json::{Value, json};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args
        .iter()
        .any(|a| ["-b", "-m", "reload", "graceful", "-t", "--fake-server"].contains(&a.as_str()))
    {
        fake(&args);
    }
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(pools_follow_sites());
    rt.block_on(php_settings_restart_their_pool());
    rt.block_on(failed_pool_does_not_block_reload());
    rt.block_on(pools_follow_each_server());
    rt.block_on(phpmyadmin_follows_its_module());
    rt.block_on(refused_rules_change_nothing());
    println!("pools: 6 tests passed");
}

fn fake(args: &[String]) -> ! {
    if args
        .iter()
        .any(|a| a == "reload" || a == "graceful" || a == "-t")
    {
        // Runs in the server's state folder, like the real one.
        for entry in std::fs::read_dir("sites").into_iter().flatten().flatten() {
            let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
            for rules in text.lines().filter_map(|l| {
                let path = l.trim().strip_prefix("include      \"")?;
                path.strip_suffix("\";")
            }) {
                let text = std::fs::read_to_string(rules).expect("included rules");
                if text.contains("refuse_me") {
                    eprintln!("nginx: [emerg] unknown directive \"refuse_me\" in {rules}:1");
                    std::process::exit(1);
                }
            }
        }
        std::process::exit(0);
    }
    // `php-cgi -c <ini> -m`: cannot load the extension `broken`.
    if args.iter().any(|a| a == "-m") {
        let ini = args.iter().position(|a| a == "-c").expect("-c") + 1;
        let text = std::fs::read_to_string(&args[ini]).expect("ini");
        for line in text.lines().filter(|l| l.starts_with("extension =")) {
            match line.split('"').nth(1).expect("quoted") {
                "broken" => println!("Warning: PHP Startup: broken: Unable to initialize module"),
                name => println!("{name}"),
            }
        }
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

    // An installed version that no site uses is listed too.
    exe(&paths.versions_dir().join("php").join("8.2.1"), "php-cgi");
    let r = call(&state, method::SERVICES_LIST, Value::Null).await;
    let list: ServicesResult = serde_json::from_value(r.result.expect("list")).expect("list");
    let unused = list.services.iter().find(|s| s.name == "php-8.2");
    assert_eq!(unused.expect("unused pool").status, "stopped");
    // Started by hand, it is listed as it runs, also once a newer patch is
    // installed.
    let start = json!({"service": "php-8.2"});
    let r = call(&state, method::SERVICES_START, start.clone()).await;
    assert!(r.error.is_none(), "{r:?}");
    exe(&paths.versions_dir().join("php").join("8.2.5"), "php-cgi");
    let r = call(&state, method::SERVICES_LIST, Value::Null).await;
    let by_hand: ServicesResult = serde_json::from_value(r.result.expect("list")).expect("list");
    let by_hand = by_hand.services.iter().find(|s| s.name == "php-8.2");
    let by_hand = by_hand.expect("pool by hand");
    assert_eq!(by_hand.status, "running");
    assert_eq!(by_hand.version.as_deref(), Some("8.2.1"));
    let r = call(&state, method::SERVICES_STOP, start).await;
    assert!(r.error.is_none(), "{r:?}");
    // Clients that follow services hear when a version comes or goes.
    let mut changes = state.supervisor().subscribe();
    let r = call(
        &state,
        method::VERSIONS_REMOVE,
        json!({"tool": "php", "version": "8.2.1"}),
    )
    .await;
    assert!(r.error.is_none(), "{r:?}");
    assert_eq!(changes.recv().await.expect("change"), "");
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

async fn php_settings_restart_their_pool() {
    let (_tmp, state, paths, www) = setup().await;
    let dir = paths.versions_dir().join("php").join("8.3.9");
    exe(&dir, "php-cgi");
    let library = |name: &str| match cfg!(windows) {
        true => format!("php_{name}.dll"),
        false => format!("{name}.so"),
    };
    std::fs::create_dir_all(dir.join("ext")).expect("ext");
    for name in ["broken", "soap"] {
        std::fs::write(dir.join("ext").join(library(name)), "").expect("extension");
    }
    start_fake_nginx(&state, &paths).await;
    let site = json!({"name": "shop", "root": www, "php": "8.3"});
    let r = call(&state, method::SITES_ADD, site).await;
    assert!(r.error.is_none(), "{r:?}");
    let pid = async || match state.supervisor().status("php-8.3-w1").await {
        Status::Running { pid, .. } => pid,
        other => panic!("not running: {other:?}"),
    };
    let ini = paths.service_dir("php-8.3").join("php.ini");
    let before = (pid().await, std::fs::read_to_string(&ini).expect("ini"));

    // An extension that does not load changes nothing.
    let change = json!({"php": "8.3", "memory_mb": 64, "extensions": {"broken": true}});
    let e = call(&state, method::PHP_SET, change).await.error;
    let e = e.expect("refused").message;
    assert!(e.contains("broken: Unable to initialize"), "{e}");
    let after = (pid().await, std::fs::read_to_string(&ini).expect("ini"));
    assert_eq!(after, before);

    let change = json!({"php": "8.3", "memory_mb": 64, "extensions": {"soap": true}});
    let r = call(&state, method::PHP_SET, change).await;
    let info: PhpInfo = serde_json::from_value(r.result.expect("saved")).expect("info");
    assert_eq!((info.memory_mb, info.message), (64, None));
    assert_ne!(pid().await, before.0, "restarted");
    let text = std::fs::read_to_string(&ini).expect("ini");
    assert!(text.contains("memory_limit = 64M"), "{text}");
    assert!(text.contains("extension = \"soap\""), "{text}");
    let r = call(&state, method::PHP_LIST, Value::Null).await;
    let all: PhpResult = serde_json::from_value(r.result.expect("list")).expect("list");
    assert_eq!(all.versions.len(), 1);
    assert_eq!(all.versions[0].memory_mb, 64);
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

/// The user's own rules reach the site, and rules the server refuses leave
/// everything as it was, whether it runs or not.
async fn refused_rules_change_nothing() {
    let (_tmp, state, paths, www) = setup().await;
    let add = json!({"name": "shop", "root": www});
    assert!(call(&state, method::SITES_ADD, add).await.error.is_none());
    let file = paths.config_dir().join("sites/shop.nginx.conf");
    let site_conf = paths.data_dir().join("services/nginx/sites/site-shop.conf");
    let set = async |rules: &str| {
        let p = json!({"name": "shop", "rules": rules});
        call(&state, method::SITES_SET_CONFIG, p).await
    };
    let config = |r: Response| -> SiteConfig {
        serde_json::from_value(r.result.expect("config")).expect("config")
    };

    // No Nginx yet: saved, and said to be unchecked.
    let c = config(set("gzip on;").await);
    assert_eq!(
        (c.server.as_str(), c.rules.as_str()),
        ("nginx", "gzip on;\n")
    );
    assert!(c.warnings[0].contains("not checked"), "{c:?}");
    assert!(c.file.is_empty(), "{c:?}");

    start_fake_nginx(&state, &paths).await;
    for running in [true, false] {
        if !running {
            let stop = json!({"service": "nginx"});
            let r = call(&state, method::SERVICES_STOP, stop).await;
            assert!(r.error.is_none(), "{r:?}");
        }
        let c = config(set("gzip off;  \n\n").await);
        assert_eq!(c.rules, "gzip off;\n");
        assert!(c.warnings.is_empty(), "{c:?}");
        assert!(c.file.contains("shop.nginx.conf"), "{c:?}");

        let e = set("refuse_me;").await.error.expect("refused");
        assert!(e.message.contains("nothing was changed"), "{e:?}");
        assert!(e.message.contains("unknown directive"), "{e:?}");
        let kept = std::fs::read_to_string(&file).expect("rules");
        assert_eq!(kept, "gzip off;\n", "running: {running}");

        // Blank text removes the rules, and refused ones do not leave a file.
        let c = config(set(" \n").await);
        assert!(c.rules.is_empty() && !file.exists(), "{c:?}");
        assert!(!c.file.contains("shop.nginx.conf"), "{c:?}");
        assert!(set("refuse_me;").await.error.is_some());
        assert!(!file.exists());
        let text = std::fs::read_to_string(&site_conf).expect("site file");
        assert!(!text.contains("shop.nginx.conf"), "{text}");
    }

    // A save that started from something else is refused.
    assert!(set("gzip on;").await.error.is_none());
    for (field, value) in [("server", "apache"), ("was", "gzip off;\n")] {
        let mut p = json!({"name": "shop", "rules": "etag on;"});
        p[field] = value.into();
        let e = call(&state, method::SITES_SET_CONFIG, p).await.error;
        assert_eq!(e.expect(field).code, code::INVALID_PARAMS);
    }
    let p = json!({"name": "shop", "rules": "\u{feff}etag on;", "server": "nginx", "was": "gzip on;\n"});
    let c = config(call(&state, method::SITES_SET_CONFIG, p).await);
    assert_eq!(c.rules, "etag on;\n");

    // With two broken files, each can still be mended.
    let add = json!({"name": "blog", "root": www});
    assert!(call(&state, method::SITES_ADD, add).await.error.is_none());
    std::fs::write(&file, "refuse_me;").expect("break shop");
    std::fs::write(file.with_file_name("blog.nginx.conf"), "refuse_me;").expect("break blog");
    let c = config(set("gzip on;").await);
    assert!(c.warnings[0].contains("not in use yet"), "{c:?}");
    assert_eq!(c.rules, "gzip on;\n");
    let p = json!({"name": "blog", "rules": ""});
    let c = config(call(&state, method::SITES_SET_CONFIG, p).await);
    assert!(c.warnings.is_empty(), "{c:?}");

    // Rules go with their site; app and unknown sites have none.
    assert!(set("gzip on;").await.error.is_none());
    let shop = json!({"name": "shop"});
    let r = call(&state, method::SITES_REMOVE, shop.clone()).await;
    assert!(r.error.is_none() && !file.exists(), "{r:?}");
    let e = call(&state, method::SITES_CONFIG, shop).await.error;
    assert_eq!(e.expect("unknown").code, code::NOT_FOUND);
    let app = json!({"name": "api", "proxy": 5173});
    assert!(call(&state, method::SITES_ADD, app).await.error.is_none());
    let e = call(&state, method::SITES_CONFIG, json!({"name": "api"})).await;
    assert_eq!(e.error.expect("app").code, code::INVALID_PARAMS);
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
