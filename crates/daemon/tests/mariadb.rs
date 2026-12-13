//! MariaDB through `services.start` end to end, with this test binary copied
//! in as a fake `mariadbd` and `mariadb-install-db` (no libtest harness, so
//! the copies can take MariaDB's own arguments). Marker files in the
//! service's state folder make the fakes fail on purpose.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use javal_env_core::paths::Paths;
use javal_env_core::rpc::{Request, Response, ServiceInfo, code, method};
use javal_env_daemon::{State, dispatch};
use serde_json::json;

fn main() {
    let exe = std::env::current_exe().expect("exe");
    match exe.file_stem().and_then(|s| s.to_str()) {
        Some("mariadbd") => fake_server(),
        Some("mariadb-install-db") => fake_install(),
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

fn exe(dir: &Path, name: &str) {
    std::fs::create_dir_all(dir).expect("mkdir");
    let path = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(std::env::current_exe().expect("exe"), path).expect("copy fake");
}

async fn call(state: &State, m: &str) -> Response {
    dispatch(Request::new(1, m, json!({"service": "mariadb"})), state).await
}

async fn first_start_creates_data_and_waits_for_port() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path());
    let bin = paths.versions_dir().join("mariadb/11.4.4/bin");
    exe(&bin, "mariadbd");
    exe(&bin, "mariadb-install-db");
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

    // Then it works, and the answer comes only once the port listens.
    let r = call(&state, method::SERVICES_START).await;
    let info: ServiceInfo = serde_json::from_value(r.result.expect("started")).expect("info");
    assert_eq!(info.status, "running");
    assert!(svc.join("data/mysql").is_dir());
    std::net::TcpStream::connect("127.0.0.1:3307").expect("listening right after start");
    let r = call(&state, method::SERVICES_STOP).await;
    assert!(r.error.is_none(), "{r:?}");

    // A server that dies at once does not hold the call for the full wait.
    std::fs::write(svc.join("crash-server"), "").expect("marker");
    let t = Instant::now();
    call(&state, method::SERVICES_START).await;
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    state.supervisor().stop_all().await;
}
