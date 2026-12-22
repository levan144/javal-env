//! On-demand services woken by a connection, end to end: the daemon holds
//! the port of a sleeping service, passes the first connection on, stops
//! the service when nobody is connected any more and holds the port again.
//!
//! This file has its own `main` (no libtest harness) so the same binary can
//! be copied in as the service's program: `--serve <addr>` greets every
//! connection and then echoes what it gets. `--exclusive` binds like Java
//! does on Windows, `--late` binds only after a while, `--crash` exits at
//! once and `--nap` takes a moment (an action).

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::Duration;

use javal_env_core::paths::Paths;
use javal_env_core::rpc::{
    ProxyStatus, Request, Response, ServiceInfo, ServicesResult, code, method,
};
use javal_env_daemon::ondemand::DaemonWaker;
use javal_env_daemon::proxy::{Wake, Waker};
use javal_env_daemon::{State, dispatch};
use serde_json::{Value, json};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--crash") {
        std::process::exit(7);
    }
    if args.iter().any(|a| a == "--nap") {
        std::thread::sleep(Duration::from_secs(2));
        return;
    }
    if let Some(i) = args.iter().position(|a| a == "--serve") {
        let addr = args.get(i + 1).expect("address after --serve");
        if args.iter().any(|a| a == "--late") {
            std::thread::sleep(Duration::from_millis(1500));
        }
        let listener = bind(addr, args.iter().any(|a| a == "--exclusive"));
        for conn in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut out = conn.try_clone().expect("clone");
                let _ = out.write_all(b"welcome\n");
                let mut lines = BufReader::new(conn).lines();
                while let Some(Ok(line)) = lines.next() {
                    if out.write_all(format!("echo {line}\n").as_bytes()).is_err() {
                        return;
                    }
                }
            });
        }
        return;
    }
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(wakes_sleeps_and_wakes_again());
    rt.block_on(other_ways_of_binding());
    rt.block_on(held_ports_follow_changes());
    rt.block_on(what_must_not_wake_a_service());
    rt.block_on(trouble_elsewhere());
    rt.block_on(web_server_module_off_and_on());
    println!("on_demand_ports: 6 tests passed");
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn bind(addr: &str, exclusive: bool) -> TcpListener {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{SO_EXCLUSIVEADDRUSE, SOL_SOCKET, setsockopt};
    if !exclusive {
        return TcpListener::bind(addr).expect("bind fake service");
    }
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let listener = rt.block_on(async {
        let s = tokio::net::TcpSocket::new_v4().expect("socket");
        let on = 1i32;
        // SAFETY: the socket is open, and the value is an i32 of the size
        // given, which the call only reads.
        let r = unsafe {
            setsockopt(
                s.as_raw_socket() as usize,
                SOL_SOCKET,
                SO_EXCLUSIVEADDRUSE,
                (&raw const on).cast(),
                4,
            )
        };
        assert_eq!(r, 0, "SO_EXCLUSIVEADDRUSE");
        s.bind(addr.parse().expect("addr"))
            .expect("bind exclusively");
        s.listen(64).expect("listen").into_std().expect("std")
    });
    listener.set_nonblocking(false).expect("blocking");
    listener
}

#[cfg(unix)]
fn bind(addr: &str, _exclusive: bool) -> TcpListener {
    TcpListener::bind(addr).expect("bind fake service")
}

fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    l.local_addr().expect("addr").port()
}

fn is_free(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

async fn call(state: &State, m: &str, params: Value) -> Response {
    dispatch(Request::new(1, m, params), state).await
}

fn ok<T: serde::de::DeserializeOwned>(r: Response) -> T {
    assert!(r.error.is_none(), "{r:?}");
    serde_json::from_value(r.result.expect("result")).expect("decode")
}

async fn service(state: &State, name: &str) -> ServiceInfo {
    let all: ServicesResult = ok(call(state, method::SERVICES_LIST, Value::Null).await);
    all.services
        .into_iter()
        .find(|s| s.name == name)
        .expect("listed")
}

async fn set_on_demand(state: &State, name: &str, on: bool) -> Response {
    let p = if on {
        json!({"service": name, "enabled": true, "idle_minutes": 1})
    } else {
        json!({"service": name, "enabled": false})
    };
    call(state, method::SERVICES_SET_ON_DEMAND, p).await
}

/// Install plugin `dev.example.<name>` with a service of that name.
async fn install(state: &State, paths: &Paths, tmp: &Path, name: &str, port: u16, extra: &str) {
    let src = tmp.join(format!("src-{name}"));
    std::fs::create_dir_all(&src).expect("mkdir");
    std::fs::write(
        src.join("plugin.toml"),
        format!(
            r#"api = 1
id = "dev.example.{name}"
name = "{name}"
version = "0.1.0"
tool = "{name}"
category = "other"
binaries = ["{name}"]

[description]
en = "A fake service for tests."

[settings.port]
type = "port"
default = {port}
label = {{ en = "Port" }}

[[services]]
name = "{name}"
binary = "{name}"
ports = ["{{settings.port}}"]
{extra}
"#
        ),
    )
    .expect("manifest");
    let _: Value = ok(call(
        state,
        method::PLUGINS_INSTALL_LOCAL,
        json!({ "path": src.display().to_string() }),
    )
    .await);
    let dir = paths.versions_dir().join(name).join("1.0.0");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let exe = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(std::env::current_exe().expect("test exe"), exe).expect("copy fake");
}

const SERVE: &str = r#"args = ["--serve", "127.0.0.1:{settings.port}"]"#;

/// Connect, read the greeting, send a line and read it back.
async fn talk(port: u16) -> TcpStream {
    tokio::task::spawn_blocking(move || {
        let s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(30)))
            .expect("timeout");
        exchange(&s, true);
        s
    })
    .await
    .expect("join")
}

fn exchange(s: &TcpStream, greeted: bool) {
    let mut r = BufReader::new(s);
    let mut line = String::new();
    if greeted {
        r.read_line(&mut line).expect("greeting");
        assert_eq!(line, "welcome\n");
        line.clear();
    }
    (&mut &*s).write_all(b"ping\n").expect("write");
    r.read_line(&mut line).expect("echo");
    assert_eq!(line, "echo ping\n");
}

async fn wait_status(state: &State, name: &str, want: &str) {
    let mut last = String::new();
    for _ in 0..200 {
        last = service(state, name).await.status;
        if last == want {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{name} is {last}, not {want}");
}

async fn wakes_sleeps_and_wakes_again() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path().join("home"));
    let state = State::new("test".into(), paths.clone(), None);
    let minute = Duration::from_millis(300);
    state.set_idle_minute(minute);
    let port = free_port();
    install(&state, &paths, tmp.path(), "fakedb", port, SERVE).await;
    assert!(service(&state, "fakedb").await.on_demand_capable);

    // No front proxy is needed for this.
    std::fs::write(
        paths.config_file(),
        std::fs::read_to_string(paths.config_file()).unwrap_or_default()
            + "\n[services]\nfront_proxy = false\n",
    )
    .expect("config");
    let info: ServiceInfo = ok(set_on_demand(&state, "fakedb", true).await);
    assert_eq!(info.status, "sleeping", "{info:?}");
    assert!(!is_free(port), "the daemon holds the port");

    // The server speaks first, as MariaDB does: the waiting client gets it.
    let first = talk(port).await;
    assert_eq!(service(&state, "fakedb").await.status, "running");
    // Later connections go to the service directly.
    let second = talk(port).await;
    drop(second);

    // An open connection that says nothing keeps it up.
    tokio::time::sleep(minute * 6).await;
    assert_eq!(service(&state, "fakedb").await.status, "running");
    exchange(&first, false);

    drop(first);
    wait_status(&state, "fakedb", "sleeping").await;
    drop(talk(port).await);
    assert_eq!(service(&state, "fakedb").await.status, "running");

    // Stopped by hand it sleeps again; started by hand it just runs.
    let info: ServiceInfo =
        ok(call(&state, method::SERVICES_STOP, json!({"service": "fakedb"})).await);
    assert_eq!(info.status, "sleeping");
    let info: ServiceInfo =
        ok(call(&state, method::SERVICES_START, json!({"service": "fakedb"})).await);
    assert_eq!(info.status, "running", "{info:?}");
    drop(talk(port).await);
    state.supervisor().stop_all(false).await;
}

async fn other_ways_of_binding() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path().join("home"));
    let state = State::new("test".into(), paths.clone(), None);
    for (name, flag) in [("fakejava", "--exclusive"), ("fakelate", "--late")] {
        let port = free_port();
        let args = format!(r#"args = ["--serve", "127.0.0.1:{{settings.port}}", "{flag}"]"#);
        install(&state, &paths, tmp.path(), name, port, &args).await;
        let _: ServiceInfo = ok(set_on_demand(&state, name, true).await);
        let c = talk(port).await;
        exchange(&c, false);
        println!("woke {name} ({flag})");
    }
    state.supervisor().stop_all(false).await;
}

async fn held_ports_follow_changes() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path().join("home"));
    let state = State::new("test".into(), paths.clone(), None);
    let port = free_port();
    install(&state, &paths, tmp.path(), "fakedb", port, SERVE).await;
    let never = format!("{SERVE}\non_demand = \"never\"");
    install(&state, &paths, tmp.path(), "worker", port, &never).await;

    let e = set_on_demand(&state, "worker", true).await.error;
    let e = e.expect("refused").message;
    assert!(e.contains("must not sleep"), "{e}");
    assert!(!service(&state, "worker").await.on_demand_capable);

    // Another program has the port: said so, and not called sleeping.
    let other = TcpListener::bind(("127.0.0.1", port)).expect("bind");
    let info: ServiceInfo = ok(set_on_demand(&state, "fakedb", true).await);
    assert_eq!(info.status, "stopped");
    assert!(!info.on_demand.as_ref().expect("set").active);
    let why = service(&state, "fakedb").await.message.expect("message");
    assert!(why.contains("in use by another program"), "{why}");
    drop(other);

    // A new port moves the listener.
    let moved = free_port();
    let _: Value = ok(call(
        &state,
        method::MODULES_SET_SETTINGS,
        json!({"module": "dev.example.fakedb", "values": {"port": moved}}),
    )
    .await);
    assert_eq!(service(&state, "fakedb").await.status, "sleeping");
    assert!(is_free(port) && !is_free(moved));

    // A service that wants a held port hears whose it is.
    let _: Value = ok(call(
        &state,
        method::MODULES_SET_SETTINGS,
        json!({"module": "dev.example.worker", "values": {"port": moved}}),
    )
    .await);
    let e = call(&state, method::SERVICES_START, json!({"service": "worker"})).await;
    let e = e.error.expect("port is held");
    assert_eq!(e.code, code::PORT_IN_USE);
    assert!(e.message.contains("jve on-demand fakedb off"), "{e:?}");

    // Module off and on again, then on demand off.
    let module = json!({"module": "dev.example.fakedb"});
    let _: Value = ok(call(&state, method::MODULES_DISABLE, module.clone()).await);
    assert!(is_free(moved));
    let _: Value = ok(call(&state, method::MODULES_ENABLE, module).await);
    assert!(!is_free(moved));
    let info: ServiceInfo = ok(set_on_demand(&state, "fakedb", false).await);
    assert_eq!(info.status, "stopped");
    assert!(is_free(moved));

    // Removing the plugin lets go as well.
    let _: ServiceInfo = ok(set_on_demand(&state, "fakedb", true).await);
    assert!(!is_free(moved));
    let _: Value = ok(call(
        &state,
        method::PLUGINS_REMOVE,
        json!({"id": "dev.example.fakedb", "purge": true}),
    )
    .await);
    assert!(is_free(moved));
}

/// Connect and expect to be turned away without a greeting.
async fn turned_away(port: u16) {
    let got = tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("held");
        s.set_read_timeout(Some(Duration::from_secs(20)))
            .expect("timeout");
        let mut out = Vec::new();
        // A reset is as good as an end here.
        let _ = s.read_to_end(&mut out);
        out
    })
    .await
    .expect("join");
    assert!(got.is_empty(), "{got:?}");
}

async fn what_must_not_wake_a_service() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path().join("home"));
    let state = State::new("test".into(), paths.clone(), None);

    // An action that needs it stopped is running.
    let port = free_port();
    let with_action = format!(
        "{SERVE}\n[[actions]]\nid = \"nap\"\nlabel = \"Nap\"\nbinary = \"fakedb\"\n\
         args = [\"--nap\"]\nrequires_stopped = true\n"
    );
    install(&state, &paths, tmp.path(), "fakedb", port, &with_action).await;
    let _: ServiceInfo = ok(set_on_demand(&state, "fakedb", true).await);
    let nap = json!({"module": "dev.example.fakedb", "action": "nap"});
    let action = {
        let (state, nap) = (state.clone(), nap.clone());
        tokio::spawn(async move { call(&state, method::MODULES_RUN_ACTION, nap).await })
    };
    tokio::time::sleep(Duration::from_millis(700)).await;
    turned_away(port).await;
    assert_eq!(service(&state, "fakedb").await.status, "sleeping");
    let r = action.await.expect("join");
    assert!(r.error.is_none(), "{r:?}");
    // Right after it, a connection wakes the service again.
    drop(talk(port).await);
    let r = call(&state, method::MODULES_RUN_ACTION, nap).await;
    assert!(r.error.expect("it runs").message.contains("stopped"));

    // It keeps crashing: the client is turned away, the service ends up
    // failed, and its port is not held for the next round.
    let port = free_port();
    let args = r#"args = ["--crash"]"#;
    install(&state, &paths, tmp.path(), "broken", port, args).await;
    let _: ServiceInfo = ok(set_on_demand(&state, "broken", true).await);
    state.set_idle_minute(Duration::from_millis(200));
    turned_away(port).await;
    for _ in 0..600 {
        if service(&state, "broken").await.status == "failed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let info = service(&state, "broken").await;
    assert_eq!(info.status, "failed", "{info:?}");
    assert!(is_free(port), "not held");
    let info: ServiceInfo =
        ok(call(&state, method::SERVICES_STOP, json!({"service": "broken"})).await);
    assert_eq!(info.status, "sleeping", "the user said so");
    state.supervisor().stop_all(false).await;
}

async fn trouble_elsewhere() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path().join("home"));
    let state = State::new("test".into(), paths.clone(), None);
    state.set_idle_minute(Duration::from_millis(200));
    let port = free_port();
    install(&state, &paths, tmp.path(), "fakedb", port, SERVE).await;

    // Woken just now, but only while it runs.
    let _: ServiceInfo = ok(set_on_demand(&state, "fakedb", true).await);
    let waker = DaemonWaker::new(std::sync::Arc::downgrade(&state));
    assert!(!waker.just_woke("fakedb").await);
    let mut progress = waker.wake("fakedb");
    let end = progress.wait_for(|w| *w != Wake::Starting).await;
    assert_eq!(*end.expect("a result"), Wake::Ready);
    assert!(waker.just_woke("fakedb").await);
    state.supervisor().stop("fakedb").await;
    assert!(!waker.just_woke("fakedb").await);
    let _: ServiceInfo = ok(set_on_demand(&state, "fakedb", false).await);
    assert!(is_free(port));

    // The program that has the port goes away: noticed without a change.
    let other = TcpListener::bind(("127.0.0.1", port)).expect("bind");
    let info: ServiceInfo = ok(set_on_demand(&state, "fakedb", true).await);
    assert_eq!(info.status, "stopped");
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(other);
    wait_status(&state, "fakedb", "sleeping").await;

    // A site file that does not load is no reason to stay down, and on
    // demand can still be turned off.
    let sites = paths.config_dir().join("sites");
    std::fs::create_dir_all(&sites).expect("mkdir");
    std::fs::write(sites.join("shop.toml"), "oops = [").expect("site");
    let info: ServiceInfo =
        ok(call(&state, method::SERVICES_START, json!({"service": "fakedb"})).await);
    assert_eq!(info.status, "running");
    let _: ServiceInfo =
        ok(call(&state, method::SERVICES_STOP, json!({"service": "fakedb"})).await);
    assert_eq!(service(&state, "fakedb").await.status, "sleeping");
    drop(talk(port).await);
    wait_status(&state, "fakedb", "sleeping").await;
    let _: ServiceInfo = ok(set_on_demand(&state, "fakedb", false).await);
    assert!(is_free(port));
    state.supervisor().stop_all(false).await;
}

/// Turning a web server's module off and on again leaves it asleep with the
/// proxy ready to wake it.
async fn web_server_module_off_and_on() {
    if !is_free(80) {
        println!("skipped: port 80 is not available here");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path().join("home"));
    let state = State::new("test".into(), paths.clone(), None);
    let www = tmp.path().join("www");
    std::fs::create_dir_all(&www).expect("mkdir");
    let bin = paths.versions_dir().join("nginx").join("1.0.0");
    std::fs::create_dir_all(&bin).expect("mkdir");
    let exe = bin.join(format!("nginx{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(std::env::current_exe().expect("test exe"), exe).expect("copy fake");
    let r = call(
        &state,
        method::SITES_ADD,
        json!({"name": "shop", "root": www}),
    )
    .await;
    assert!(r.error.is_none(), "{r:?}");
    let _: ServiceInfo = ok(set_on_demand(&state, "nginx", true).await);
    let sleeping = async || {
        let p: ProxyStatus = ok(call(&state, method::PROXY_STATUS, Value::Null).await);
        p.routes
            .iter()
            .any(|r| r.domain == "shop.test" && r.sleeping)
    };
    assert!(sleeping().await);
    let module = json!({"module": "nginx"});
    let r = call(&state, method::MODULES_DISABLE, module.clone()).await;
    assert!(r.error.is_none(), "{r:?}");
    assert!(!sleeping().await);
    let r = call(&state, method::MODULES_ENABLE, module).await;
    assert!(r.error.is_none(), "{r:?}");
    assert!(sleeping().await);
    // Nothing on demand is left, so the proxy lets go of port 80.
    let _: ServiceInfo = ok(set_on_demand(&state, "nginx", false).await);
    assert!(is_free(80));
}
