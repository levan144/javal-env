//! PostgreSQL through `services.start` / `services.stop` end to end, with
//! this test binary copied in as fake `postgres`, `initdb` and `pg_ctl` (no
//! libtest harness, so the copies can take PostgreSQL's own arguments). A
//! fake `psql` logs each admin script next to itself and answers lookups.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use javal_env_core::paths::Paths;
use javal_env_core::rpc::{DbCredentials, Request, Response, ServiceInfo, code, method};
use javal_env_daemon::{State, dispatch};
use serde_json::json;

/// The manifest's port (GitHub runners have PostgreSQL installed but stopped).
const PORT: u16 = 5432;

fn main() {
    let exe = std::env::current_exe().expect("exe");
    match exe.file_stem().and_then(|s| s.to_str()) {
        Some("postgres") => fake_server(),
        Some("initdb") => fake_initdb(),
        Some("pg_ctl") => fake_pg_ctl(),
        Some("psql") => fake_psql(),
        _ => {}
    }
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(first_start_inits_and_pg_ctl_stops());
    println!("postgres: 1 test passed");
}

/// The value after `flag` on the command line.
fn after(flag: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}

fn fake_initdb() -> ! {
    let cwd = std::env::current_dir().expect("cwd");
    if cwd.join("fail-init").exists() {
        eprintln!("fake initdb: boom");
        std::process::exit(1);
    }
    let args: Vec<String> = std::env::args().collect();
    for want in [
        "-U",
        "postgres",
        "--auth=scram-sha-256",
        "--encoding=UTF8",
        "--no-locale",
    ] {
        assert!(
            args.iter().any(|a| a == want),
            "initdb missing {want}: {args:?}"
        );
    }
    let data = PathBuf::from(after("-D").expect("-D"));
    std::fs::create_dir_all(&data).expect("data");
    // The password comes in a file, never on the command line.
    let pwfile = args
        .iter()
        .find_map(|a| a.strip_prefix("--pwfile="))
        .expect("--pwfile=");
    std::fs::copy(pwfile, data.join("pw-seen")).expect("read pwfile");
    std::fs::write(data.join("PG_VERSION"), "16\n").expect("PG_VERSION");
    std::fs::write(data.join("postgresql.conf"), "port = 1111\n").expect("conf");
    std::process::exit(0);
}

fn fake_server() -> ! {
    let data = PathBuf::from(after("-D").expect("-D"));
    // `-c name=value` settings, in order.
    let args: Vec<String> = std::env::args().collect();
    let settings: Vec<&str> = args
        .windows(2)
        .filter(|w| w[0] == "-c")
        .map(|w| w[1].as_str())
        .collect();
    let conf = settings
        .iter()
        .find_map(|c| c.strip_prefix("config_file="))
        .expect("-c config_file=");
    assert!(
        std::fs::read_to_string(conf)
            .expect("conf")
            .contains("include_dir = 'conf.d'")
    );
    assert!(
        settings.contains(&"listen_addresses=127.0.0.1"),
        "{settings:?}"
    );
    let port = settings
        .iter()
        .find_map(|c| c.strip_prefix("port="))
        .expect("-c port=");
    let listener = std::net::TcpListener::bind(format!("127.0.0.1:{port}")).expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let stop = data.join("fake-stop");
    loop {
        if stop.exists() {
            let _ = std::fs::remove_file(&stop);
            std::fs::write(data.join("fake-stopped-cleanly"), "").expect("mark");
            std::process::exit(0);
        }
        match listener.accept() {
            Ok((conn, _)) => drop(conn),
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => std::process::exit(1),
        }
    }
}

fn fake_pg_ctl() -> ! {
    let args: Vec<String> = std::env::args().skip(1).collect();
    assert_eq!(args.first().map(String::as_str), Some("stop"), "{args:?}");
    assert!(args.windows(2).any(|w| w == ["-m", "fast"]), "{args:?}");
    let data = PathBuf::from(after("-D").expect("-D"));
    std::fs::write(data.join("fake-stop"), "").expect("ask to stop");
    for _ in 0..250 {
        if !data.join("fake-stop").exists() {
            std::process::exit(0);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    std::process::exit(1);
}

/// `psql`: append the password it got and the script to `client.log`.
/// Roles exist when their name starts with `old`; a database exists when
/// it is called `taken`. A script with `fail_me` fails like the server.
fn fake_psql() -> ! {
    use std::io::{Read as _, Write as _};
    let args: Vec<String> = std::env::args().collect();
    for want in ["-X", "-t", "-A", "-w", "ON_ERROR_STOP=1"] {
        assert!(
            args.iter().any(|a| a == want),
            "psql missing {want}: {args:?}"
        );
    }
    let mut sql = String::new();
    std::io::stdin().read_to_string(&mut sql).expect("stdin");
    let exe = std::env::current_exe().expect("exe");
    let pwd = std::env::var("PGPASSWORD").unwrap_or_else(|_| "(none)".into());
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(exe.parent().expect("bin").join("client.log"))
        .expect("log");
    writeln!(f, "-- pwd={pwd}\n{sql}").expect("write");
    if sql.contains("FROM pg_roles") {
        println!("{}", u8::from(sql.contains("rolname = 'old")));
    } else if sql.contains("FROM pg_database") {
        println!("{}", u8::from(sql.contains("'taken'")));
    } else if sql.contains("CREATE DATABASE \"fail_me\"") {
        eprintln!("ERROR:  boom");
        std::process::exit(3);
    }
    std::process::exit(0);
}

fn exe(dir: &Path, name: &str) {
    std::fs::create_dir_all(dir).expect("mkdir");
    let path = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(std::env::current_exe().expect("exe"), path).expect("copy fake");
}

async fn call(state: &State, m: &str) -> Response {
    dispatch(Request::new(1, m, json!({"service": "postgresql"})), state).await
}

async fn admin(state: &State, m: &str, mut p: serde_json::Value) -> Response {
    p["service"] = json!("postgresql");
    dispatch(Request::new(1, m, p), state).await
}

fn log(bin: &Path) -> String {
    std::fs::read_to_string(bin.join("client.log")).unwrap_or_default()
}

async fn admin_on_a_running_server(state: &State, bin: &Path, svc: &Path) {
    // New superuser password: sent as a SCRAM verifier, never in clear.
    let r = admin(
        state,
        method::DB_SET_PASSWORD,
        json!({"password": "Next'2"}),
    )
    .await;
    let c: DbCredentials = serde_json::from_value(r.result.expect("set")).expect("creds");
    assert_eq!(c.password.as_deref(), Some("Next'2"));
    assert_eq!(
        std::fs::read_to_string(svc.join("password")).expect("saved"),
        "Next'2"
    );
    let text = log(bin);
    assert!(text.contains("-- pwd=Mine$1\n"), "{text}");
    assert!(
        text.contains("ALTER ROLE \"postgres\" PASSWORD 'SCRAM-SHA-256$4096:"),
        "{text}"
    );
    assert!(!text.contains("Next'2\n"), "password in clear: {text}");

    // Database with a new owner role.
    let r = admin(
        state,
        method::DB_CREATE,
        json!({"database": "shop", "user": "app"}),
    )
    .await;
    let c: DbCredentials = serde_json::from_value(r.result.expect("create")).expect("creds");
    assert_eq!(
        (c.user.as_str(), c.database.as_deref()),
        ("app", Some("shop"))
    );
    assert!(c.url.ends_with("@127.0.0.1:5432/shop"), "{}", c.url);
    let text = log(bin);
    assert!(text.contains("CREATE ROLE \"app\" LOGIN PASSWORD 'SCRAM-SHA-256$"));
    assert!(text.contains("CREATE DATABASE \"shop\" OWNER \"app\""));
    assert!(text.contains("-- pwd=Next'2\n"));

    // An existing role is altered, and the answer says so.
    let r = admin(
        state,
        method::DB_CREATE,
        json!({"database": "blog", "user": "olduser"}),
    )
    .await;
    let c: DbCredentials = serde_json::from_value(r.result.expect("create")).expect("creds");
    assert!(c.note.is_some_and(|n| n.contains("already existed")));
    assert!(log(bin).contains("ALTER ROLE \"olduser\" LOGIN PASSWORD"));

    // A failing database step drops the role it just made.
    let e = admin(
        state,
        method::DB_CREATE,
        json!({"database": "fail_me", "user": "newbie"}),
    )
    .await
    .error
    .expect("fails");
    assert!(e.message.contains("boom"), "{}", e.message);
    assert!(log(bin).contains("DROP ROLE \"newbie\";"));

    // Refusals.
    let e = admin(state, method::DB_CREATE, json!({"database": "taken"}))
        .await
        .error
        .expect("taken");
    assert!(e.message.contains("already exists"), "{}", e.message);
    let e = admin(state, method::DB_SET_PASSWORD, json!({"user": "ghost"}))
        .await
        .error
        .expect("no role");
    assert_eq!(e.code, code::NOT_FOUND);
    let e = admin(
        state,
        method::DB_SET_PASSWORD,
        json!({"user": "pg_monitor"}),
    )
    .await
    .error
    .expect("reserved");
    assert_eq!(e.code, code::INVALID_PARAMS);
}

async fn first_start_inits_and_pg_ctl_stops() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path());
    let bin = paths.versions_dir().join("postgresql/16.4/bin");
    for name in ["postgres", "initdb", "pg_ctl", "psql"] {
        exe(&bin, name);
    }
    let svc = paths.data_dir().join("services/postgresql");
    std::fs::create_dir_all(&svc).expect("state");
    let state = State::new("test".into(), paths.clone(), None);
    let r = dispatch(
        Request::new(1, method::MODULES_ENABLE, json!({"module": "postgresql"})),
        &state,
    )
    .await;
    assert!(r.error.is_none(), "{r:?}");

    // A superuser password chosen before the first start is used by it,
    // even after a failed attempt.
    let r = admin(
        &state,
        method::DB_SET_PASSWORD,
        json!({"password": "Mine$1"}),
    )
    .await;
    assert!(r.error.is_none(), "{r:?}");

    // A failed initdb leaves nothing half made.
    std::fs::write(svc.join("fail-init"), "").expect("marker");
    let r = call(&state, method::SERVICES_START).await;
    let e = r.error.expect("init fails");
    assert_eq!(e.code, code::INSTALL_FAILED);
    assert!(e.message.contains("boom"), "{}", e.message);
    assert!(!svc.join("data").exists() && !svc.join("data.tmp").exists());
    std::fs::remove_file(svc.join("fail-init")).expect("unmark");

    let r = call(&state, method::SERVICES_START).await;
    let info: ServiceInfo = serde_json::from_value(r.result.expect("started")).expect("info");
    assert_eq!(info.status, "running");
    assert!(svc.join("data/PG_VERSION").is_file());
    let password = std::fs::read_to_string(svc.join("password")).expect("password file");
    assert_eq!(password, "Mine$1");
    assert!(!svc.join("password.next").exists());
    assert_eq!(
        std::fs::read_to_string(svc.join("data/pw-seen")).expect("seen"),
        format!("{password}\n")
    );
    assert!(
        !svc.join(".initdb-password").exists(),
        "password file for initdb is removed"
    );
    assert!(svc.join("conf.d/custom.conf").is_file());
    std::net::TcpStream::connect(("127.0.0.1", PORT)).expect("listening right after start");
    admin_on_a_running_server(&state, &bin, &svc).await;

    // Stop goes through pg_ctl, which lets the server shut down cleanly.
    let r = call(&state, method::SERVICES_STOP).await;
    assert!(r.error.is_none(), "{r:?}");
    assert!(
        svc.join("data/fake-stopped-cleanly").exists(),
        "pg_ctl was not used"
    );

    // A newer major does not take over a data folder made by an older one.
    let newer = paths.versions_dir().join("postgresql/17.2/bin");
    for name in ["postgres", "initdb", "pg_ctl"] {
        exe(&newer, name);
    }
    let r = call(&state, method::SERVICES_START).await;
    let info: ServiceInfo = serde_json::from_value(r.result.expect("started")).expect("info");
    assert_eq!(info.version.as_deref(), Some("16.4"), "{info:?}");
    assert!(call(&state, method::SERVICES_STOP).await.error.is_none());
    std::fs::remove_dir_all(paths.versions_dir().join("postgresql/16.4")).expect("rm 16");
    let e = call(&state, method::SERVICES_START)
        .await
        .error
        .expect("no 16");
    assert!(
        e.message.contains("jve install postgresql 16"),
        "{}",
        e.message
    );

    // A data folder that is not a database is never deleted.
    std::fs::remove_file(svc.join("data/PG_VERSION")).expect("rm PG_VERSION");
    std::fs::write(svc.join("data/precious.txt"), "keep").expect("file");
    let e = call(&state, method::SERVICES_START)
        .await
        .error
        .expect("refused");
    assert!(
        e.message.contains("not a PostgreSQL data folder"),
        "{}",
        e.message
    );
    assert!(svc.join("data/precious.txt").exists());
    state.supervisor().stop_all(false).await;
}
