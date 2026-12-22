//! MariaDB through `services.start` end to end, with this test binary copied
//! in as a fake `mariadbd` and `mariadb-install-db` (no libtest harness, so
//! the copies can take MariaDB's own arguments). Marker files in the
//! service's state folder make the fakes fail on purpose. A fake `mariadb`
//! client logs each admin script next to itself and answers the lookups.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use javal_env_core::paths::Paths;
use javal_env_core::rpc::{
    DbCredentials, DbImported, DbListResult, Request, Response, ServiceInfo, code, method,
};
use javal_env_daemon::{State, dispatch};
use serde_json::json;

fn main() {
    let exe = std::env::current_exe().expect("exe");
    match exe.file_stem().and_then(|s| s.to_str()) {
        Some("mariadbd") => fake_server(),
        Some("mariadb-install-db") => fake_install(),
        Some("mariadb") => fake_client(),
        Some("mariadb-upgrade") => fake_upgrade(),
        Some("mariadb-dump") => fake_dump(),
        _ => {}
    }
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(first_start_creates_data_and_waits_for_port());
    println!("mariadb: 1 test passed");
}

fn arg_value(prefix: &str) -> Option<String> {
    std::env::args().find_map(|a| a.strip_prefix(prefix).map(str::to_owned))
}

fn fake_install() -> ! {
    let cwd = std::env::current_dir().expect("cwd");
    if cwd.join("fail-install").exists() {
        eprintln!("fake install-db: boom");
        std::process::exit(1);
    }
    let data = PathBuf::from(arg_value("--datadir=").expect("--datadir"));
    std::fs::create_dir_all(data.join("mysql")).expect("data");
    std::process::exit(0);
}

fn fake_server() -> ! {
    if std::env::args().any(|a| a == "--bootstrap") {
        fake_bootstrap();
    }
    let ini = arg_value("--defaults-file=").expect("--defaults-file");
    let text = std::fs::read_to_string(&ini).expect("my.ini");
    let state = Path::new(&ini).parent().expect("state");
    if state.join("crash-server").exists() {
        std::process::exit(1);
    }
    let port = text
        .lines()
        .rev()
        .find_map(|l| l.trim().strip_prefix("port="))
        .expect("port line");
    // Start slowly, like a real database, so the start wait matters.
    std::thread::sleep(Duration::from_millis(500));
    let listener = std::net::TcpListener::bind(format!("127.0.0.1:{port}")).expect("bind");
    for conn in listener.incoming() {
        drop(conn);
    }
    std::process::exit(0);
}

/// `mariadbd --bootstrap`: keep the SQL from stdin where the test can see it.
fn fake_bootstrap() -> ! {
    use std::io::Read as _;
    if std::env::current_dir()
        .expect("cwd")
        .join("fail-bootstrap")
        .exists()
    {
        eprintln!("fake bootstrap: no");
        std::process::exit(1);
    }
    let data = PathBuf::from(arg_value("--datadir=").expect("--datadir"));
    let mut sql = String::new();
    std::io::stdin().read_to_string(&mut sql).expect("stdin");
    std::fs::write(data.join("bootstrap.sql"), sql).expect("keep sql");
    std::process::exit(0);
}

/// `mariadb` client: append the password it got and the script to
/// `client.log`. Accounts exist for `root` and names starting with `old`;
/// a database exists when it is called `taken`.
fn fake_client() -> ! {
    use std::io::{Read as _, Write as _};
    let mut sql = String::new();
    std::io::stdin().read_to_string(&mut sql).expect("stdin");
    let exe = std::env::current_exe().expect("exe");
    let log = exe.parent().expect("bin").join("client.log");
    let pwd = std::env::var("MYSQL_PWD").unwrap_or_else(|_| "(none)".into());
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .expect("log");
    writeln!(f, "-- pwd={pwd}\n{sql}").expect("write");
    let exists = sql.contains("User = 'root'") || sql.contains("User = 'old");
    if sql.contains("SELECT Host FROM mysql.global_priv") {
        if exists {
            println!("127.0.0.1\n::1\nlocalhost");
        }
    } else if sql.contains("SELECT COUNT(*) FROM mysql.global_priv") {
        println!("{}", u8::from(exists));
    } else if sql.contains("nonsense") {
        eprintln!("ERROR 1064 (42000) at line 1: near 'nonsense'");
        std::process::exit(1);
    } else if sql.contains("GROUP BY s.SCHEMA_NAME") {
        println!("taken\t2048\nmysql\t1\nblog\t0");
    } else if sql.contains("TABLE_SCHEMA = ") {
        println!("3");
    } else if sql.contains("SCHEMATA") {
        println!("{}", u8::from(sql.contains("'taken'")));
    }
    std::process::exit(0);
}

/// `mariadb-dump`: SQL that names the database, unless a marker says no.
fn fake_dump() -> ! {
    let exe = std::env::current_exe().expect("exe");
    println!("-- dump of {}", std::env::args().next_back().expect("name"));
    if exe.with_file_name("fail-dump").exists() {
        eprintln!("mariadb-dump: Error: lost connection");
        std::process::exit(2);
    }
    std::process::exit(0);
}

/// `mariadb-upgrade`: keep its arguments next to it.
fn fake_upgrade() -> ! {
    let exe = std::env::current_exe().expect("exe");
    if std::env::var_os("MYSQL_PWD").is_none() {
        eprintln!("access denied");
        std::process::exit(1);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::fs::write(exe.with_file_name("upgrade.log"), args.join(" ")).expect("log");
    std::process::exit(0);
}

fn exe(dir: &Path, name: &str) {
    std::fs::create_dir_all(dir).expect("mkdir");
    let path = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(std::env::current_exe().expect("exe"), path).expect("copy fake");
}

async fn call(state: &State, m: &str) -> Response {
    dispatch(Request::new(1, m, json!({"service": "mariadb"})), state).await
}

async fn admin(state: &State, m: &str, mut p: serde_json::Value) -> Response {
    p["service"] = json!("mariadb");
    dispatch(Request::new(1, m, p), state).await
}

/// The last script the fake client ran.
fn last_script(bin: &Path) -> String {
    let log = std::fs::read_to_string(bin.join("client.log")).expect("client ran");
    let i = log.rfind("-- pwd=").expect("an entry");
    log[i..].to_owned()
}

async fn admin_on_a_running_server(state: &State, bin: &Path, svc: &Path) {
    // A new random root password, applied with the old one.
    let r = admin(state, method::DB_SET_PASSWORD, json!({})).await;
    let c: DbCredentials = serde_json::from_value(r.result.expect("set")).expect("creds");
    let root = c.password.expect("password");
    assert_eq!(root.len(), 24);
    assert_eq!(
        std::fs::read_to_string(svc.join("password")).expect("saved"),
        root
    );
    let script = last_script(bin);
    assert!(script.starts_with("-- pwd=Chosen'1\n"), "{script}");
    for host in ["localhost", "127.0.0.1", "::1"] {
        assert!(
            script.contains(&format!("'root'@'{host}' IDENTIFIED BY '{root}'")),
            "{script}"
        );
    }

    // A database with its own user, signed in as root with the new password.
    let r = admin(
        state,
        method::DB_CREATE,
        json!({"database": "shop", "user": "shop"}),
    )
    .await;
    let c: DbCredentials = serde_json::from_value(r.result.expect("create")).expect("creds");
    assert_eq!(
        (c.user.as_str(), c.database.as_deref()),
        ("shop", Some("shop"))
    );
    let pw = c.password.expect("user password");
    assert_eq!(pw.len(), 24);
    assert_eq!(c.url, format!("mysql://shop:{pw}@127.0.0.1:3307/shop"));
    assert!(c.note.is_none());
    let script = last_script(bin);
    assert!(script.starts_with(&format!("-- pwd={root}\n")), "{script}");
    let all = std::fs::read_to_string(bin.join("client.log")).expect("log");
    assert!(all.contains("CREATE DATABASE `shop`"), "{all}");
    assert!(script.contains("GRANT ALL PRIVILEGES ON `shop`.* TO 'shop'@'::1';"));
    assert_eq!(script.matches("ALTER USER").count(), 1, "{script}");

    // Asked for a new user only, an existing one is refused.
    let e = admin(
        state,
        method::DB_CREATE,
        json!({"database": "blog", "user": "olduser", "require_new_user": true}),
    )
    .await
    .error
    .expect("existing user refused");
    assert!(e.message.contains("already exists"), "{}", e.message);

    // An existing user gets the given password, and a warning.
    let r = admin(
        state,
        method::DB_CREATE,
        json!({"database": "blog", "user": "olduser", "password": "p'q"}),
    )
    .await;
    let c: DbCredentials = serde_json::from_value(r.result.expect("create")).expect("creds");
    assert!(c.note.is_some_and(|n| n.contains("already existed")));
    assert!(last_script(bin).contains(r"IDENTIFIED BY 'p\'q';"));

    // Refusals: taken database, bad name, unknown user.
    let e = admin(state, method::DB_CREATE, json!({"database": "taken"}))
        .await
        .error
        .expect("taken");
    assert!(e.message.contains("already exists"), "{}", e.message);
    let e = admin(state, method::DB_CREATE, json!({"database": "Bad-Name"}))
        .await
        .error
        .expect("bad name");
    assert_eq!(e.code, code::INVALID_PARAMS);
    let e = admin(state, method::DB_SET_PASSWORD, json!({"user": "ghost"}))
        .await
        .error
        .expect("no such user");
    assert_eq!(e.code, code::NOT_FOUND);
}

async fn files_of_a_running_server(state: &State, bin: &Path, tmp: &Path) {
    let r = admin(state, method::DB_LIST, json!({})).await;
    let list: DbListResult = serde_json::from_value(r.result.expect("list")).expect("list");
    let names: Vec<_> = list
        .databases
        .iter()
        .map(|d| (d.name.as_str(), d.size_bytes))
        .collect();
    assert_eq!(names, [("blog", 0), ("taken", 2048)]);

    // An export that fails leaves no file, also not half of one.
    let folder = tmp.join("dumps");
    std::fs::create_dir(&folder).expect("folder");
    let file = folder.join("a.sql");
    let export = json!({"database": "taken", "file": file});
    exe(bin, "mariadb-dump");
    std::fs::write(bin.join("fail-dump"), "").expect("marker");
    let e = admin(state, method::DB_EXPORT, export.clone()).await.error;
    let e = e.expect("fails").message;
    assert!(e.contains("lost connection"), "{e}");
    assert_eq!(std::fs::read_dir(&folder).expect("folder").count(), 0);
    std::fs::remove_file(bin.join("fail-dump")).expect("unmark");
    let r = admin(state, method::DB_EXPORT, export.clone()).await;
    assert!(r.error.is_none(), "{r:?}");
    let text = std::fs::read_to_string(&file).expect("dump");
    assert_eq!(text.trim_end(), "-- dump of taken");
    let e = admin(state, method::DB_EXPORT, export.clone()).await.error;
    assert!(e.expect("exists").message.contains("already exists"));
    let mut again = export;
    again["replace"] = json!(true);
    let r = admin(state, method::DB_EXPORT, again).await;
    assert!(r.error.is_none(), "{r:?}");

    // Into a database that exists, and into a new one.
    for (database, created) in [("taken", false), ("fresh", true)] {
        let p = json!({"database": database, "file": file});
        let r = admin(state, method::DB_IMPORT, p).await;
        let done: DbImported = serde_json::from_value(r.result.expect("import")).expect("done");
        assert_eq!((done.created, done.tables), (created, 3));
        let log = std::fs::read_to_string(bin.join("client.log")).expect("log");
        assert!(log.contains("-- dump of taken"), "{log}");
        assert_eq!(log.contains("CREATE DATABASE `fresh`"), created);
    }
    // A new database goes again when its dump does not run.
    std::fs::write(&file, "nonsense").expect("bad dump");
    let p = json!({"database": "half", "file": file});
    let e = admin(state, method::DB_IMPORT, p).await.error;
    let e = e.expect("refused").message;
    assert!(
        e.contains("the new database was removed again: ERROR 1064"),
        "{e}"
    );
    assert!(last_script(bin).contains("DROP DATABASE `half`"));
}

/// A newer release waits until it is chosen, a running server moves to it,
/// and its data cannot go back, unless the newer one never came up.
async fn other_versions(state: &State, paths: &Paths, svc: &Path) {
    let newer = paths.versions_dir().join("mariadb/11.8.2/bin");
    exe(&newer, "mariadbd");
    exe(&newer, "mariadb");
    exe(&newer, "mariadb-upgrade");
    let info = |r: Response| -> ServiceInfo {
        serde_json::from_value(r.result.expect("info")).expect("info")
    };
    let old = info(call(state, method::SERVICES_START).await);
    assert_eq!(old.version.as_deref(), Some("11.4.4"));
    assert_eq!(old.data_version.as_deref(), Some("11.4.4"));

    std::fs::write(svc.join("crash-server"), "").expect("marker");
    let e = admin(
        state,
        method::SERVICES_SET_VERSION,
        json!({"version": "11.8"}),
    )
    .await
    .error
    .expect("dies at once");
    assert!(
        e.message.contains("does not stay up on 11.8.2"),
        "{}",
        e.message
    );
    std::fs::remove_file(svc.join("crash-server")).expect("unmark");
    let r = admin(
        state,
        method::SERVICES_SET_VERSION,
        json!({"version": "11.4"}),
    )
    .await;
    assert!(r.error.is_none(), "{r:?}");
    let old = info(call(state, method::SERVICES_START).await);
    assert_eq!(old.version.as_deref(), Some("11.4.4"));
    assert!(!newer.join("upgrade.log").exists());

    // Without the password the system tables cannot follow yet.
    let password = svc.join("password");
    let kept = std::fs::read(&password).expect("password");
    std::fs::remove_file(&password).expect("hide");
    let new = info(
        admin(
            state,
            method::SERVICES_SET_VERSION,
            json!({"version": "11.8"}),
        )
        .await,
    );
    let problem = new.message.expect("told");
    assert!(problem.contains("access denied"), "{problem}");
    std::fs::write(&password, kept).expect("show");
    let new = info(call(state, method::SERVICES_RESTART).await);
    assert_eq!(new.message, None);
    assert_eq!(new.status, "running", "{new:?}");
    assert_eq!(new.version.as_deref(), Some("11.8.2"));
    assert_eq!(new.chosen_version.as_deref(), Some("11.8"));
    assert_eq!(new.data_version.as_deref(), Some("11.8.2"));
    assert_ne!(new.pid, old.pid);
    let log = std::fs::read_to_string(newer.join("upgrade.log")).expect("system tables");
    assert!(
        log.contains("--upgrade-system-tables") && log.contains("--port=3307"),
        "{log}"
    );
    let e = admin(
        state,
        method::SERVICES_SET_VERSION,
        json!({"version": "11.4"}),
    )
    .await
    .error
    .expect("older release");
    assert!(e.message.contains("cannot go back"), "{}", e.message);
    // The same version by another name does not restart it.
    let same = info(admin(state, method::SERVICES_SET_VERSION, json!({})).await);
    assert_eq!((same.pid, same.chosen_version), (new.pid, None));
    let r = call(state, method::SERVICES_STOP).await;
    assert_eq!(info(r).version.as_deref(), Some("11.8.2"));
}

async fn first_start_creates_data_and_waits_for_port() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path());
    let bin = paths.versions_dir().join("mariadb/11.4.4/bin");
    exe(&bin, "mariadbd");
    exe(&bin, "mariadb-install-db");
    exe(&bin, "mariadb");
    let svc = paths.data_dir().join("services/mariadb");
    std::fs::create_dir_all(&svc).expect("state");
    let state = State::new("test".into(), paths.clone(), None);

    // A failed first setup leaves nothing half made.
    std::fs::write(svc.join("fail-install"), "").expect("marker");
    let r = call(&state, method::SERVICES_START).await;
    let e = r.error.expect("install fails");
    assert_eq!(e.code, code::INSTALL_FAILED);
    assert!(e.message.contains("boom"), "{}", e.message);
    assert!(!svc.join("data").exists() && !svc.join("data.tmp").exists());
    std::fs::remove_file(svc.join("fail-install")).expect("unmark");

    // Not running yet: nothing to create in.
    let e = admin(&state, method::DB_CREATE, json!({"database": "shop"}))
        .await
        .error
        .expect("not running");
    assert!(e.message.contains("not running"), "{}", e.message);

    // A root password chosen before the first start waits for it.
    let r = admin(
        &state,
        method::DB_SET_PASSWORD,
        json!({"password": "Chosen'1"}),
    )
    .await;
    let c: DbCredentials = serde_json::from_value(r.result.expect("pending")).expect("creds");
    assert_eq!(c.password.as_deref(), Some("Chosen'1"));

    // So does a failed root password step: no data, no password file, and
    // the chosen password still waits.
    std::fs::write(svc.join("fail-bootstrap"), "").expect("marker");
    let e = call(&state, method::SERVICES_START)
        .await
        .error
        .expect("bootstrap fails");
    assert!(e.message.contains("root password"), "{}", e.message);
    assert!(e.message.contains("mariadb-bootstrap.log"), "{}", e.message);
    assert!(!svc.join("data").exists() && !svc.join("data.tmp").exists());
    assert!(!svc.join("password").exists());
    assert!(svc.join("password.next").exists());
    std::fs::remove_file(svc.join("fail-bootstrap")).expect("unmark");

    // Then it works, and the answer comes only once the port listens.
    let r = call(&state, method::SERVICES_START).await;
    let info: ServiceInfo = serde_json::from_value(r.result.expect("started")).expect("info");
    assert_eq!(info.status, "running");
    assert!(svc.join("data/mysql").is_dir());
    // Root got the chosen password, through stdin, never the command line.
    let password = std::fs::read_to_string(svc.join("password")).expect("password file");
    assert_eq!(password, "Chosen'1");
    assert!(!svc.join("password.next").exists());
    let sql = std::fs::read_to_string(svc.join("data/bootstrap.sql")).expect("bootstrap ran");
    assert!(
        sql.contains(r"'root'@'localhost' IDENTIFIED BY 'Chosen\'1'"),
        "{sql}"
    );
    let r = dispatch(
        Request::new(1, method::DB_CREDENTIALS, json!({"service": "mariadb"})),
        &state,
    )
    .await;
    let creds: javal_env_core::rpc::DbCredentials =
        serde_json::from_value(r.result.expect("creds")).expect("creds");
    assert_eq!(creds.password.as_deref(), Some(password.as_str()));
    assert_eq!(creds.user, "root");
    std::net::TcpStream::connect("127.0.0.1:3307").expect("listening right after start");
    admin_on_a_running_server(&state, &bin, &svc).await;
    files_of_a_running_server(&state, &bin, tmp.path()).await;
    let r = call(&state, method::SERVICES_STOP).await;
    assert!(r.error.is_none(), "{r:?}");

    // A command for a sleeping server starts it, or says why it cannot.
    let r = admin(
        &state,
        method::SERVICES_SET_ON_DEMAND,
        json!({"enabled": true}),
    )
    .await;
    let info: ServiceInfo = serde_json::from_value(r.result.expect("set")).expect("info");
    assert_eq!(info.status, "sleeping");
    let r = admin(&state, method::DB_CREATE, json!({"database": "naptime"})).await;
    assert!(r.error.is_none(), "{r:?}");
    let r = call(&state, method::SERVICES_STOP).await;
    let info: ServiceInfo = serde_json::from_value(r.result.expect("stopped")).expect("info");
    assert_eq!(info.status, "sleeping");
    let r = admin(
        &state,
        method::SERVICES_SET_ON_DEMAND,
        json!({"enabled": false}),
    )
    .await;
    assert!(r.error.is_none(), "{r:?}");

    other_versions(&state, &paths, &svc).await;

    // A server that dies at once does not hold the call for the full wait.
    std::fs::write(svc.join("crash-server"), "").expect("marker");
    let t = Instant::now();
    call(&state, method::SERVICES_START).await;
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    state.supervisor().stop_all(false).await;
}
