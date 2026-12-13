//! PostgreSQL through `services.start` / `services.stop` end to end, with
//! this test binary copied in as fake `postgres`, `initdb` and `pg_ctl` (no
//! libtest harness, so the copies can take PostgreSQL's own arguments).

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use javal_env_core::paths::Paths;
use javal_env_core::rpc::{Request, Response, ServiceInfo, code, method};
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

fn exe(dir: &Path, name: &str) {
    std::fs::create_dir_all(dir).expect("mkdir");
    let path = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(std::env::current_exe().expect("exe"), path).expect("copy fake");
}

async fn call(state: &State, m: &str) -> Response {
    dispatch(Request::new(1, m, json!({"service": "postgresql"})), state).await
}

async fn first_start_inits_and_pg_ctl_stops() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path());
    let bin = paths.versions_dir().join("postgresql/16.4/bin");
    for name in ["postgres", "initdb", "pg_ctl"] {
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
    state.supervisor().stop_all().await;
}
