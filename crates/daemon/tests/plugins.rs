//! Plugins end to end: install from a folder, start the plugin's service
//! (templates rendered, setup step run), change a setting, update, remove.
//!
//! This file has its own `main` (no libtest harness) so the same binary can
//! be copied in as the plugin's program:
//! - `--init <dir>` creates that folder and exits;
//! - `--listen <addr> ...` listens there until killed.

use std::path::{Path, PathBuf};
use std::time::Duration;

use javal_env_core::paths::Paths;
use javal_env_core::rpc::{
    ModuleSettings, PluginInfo, PluginsResult, Request, Response, ServiceInfo, code, method,
};
use javal_env_daemon::{State, dispatch};
use serde_json::{Value, json};

const ID: &str = "dev.example.fakesvc";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--init") {
        let dir = args.get(i + 1).expect("folder after --init");
        std::fs::create_dir_all(dir).expect("create init folder");
        std::fs::write(Path::new(dir).join("made-by-init"), "yes").expect("write");
        std::process::exit(0);
    }
    if let Some(i) = args.iter().position(|a| a == "--listen") {
        let addr = args.get(i + 1).expect("address after --listen");
        let listener = std::net::TcpListener::bind(addr).expect("bind fake service");
        for conn in listener.incoming() {
            drop(conn);
        }
        std::process::exit(0);
    }
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(plugin_lifecycle());
    rt.block_on(unsafe_plugins_are_refused());
    println!("plugins: 2 tests passed");
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port()
}

fn manifest(version: &str, port: u16) -> String {
    format!(
        r#"api = 1
id = "{ID}"
name = "Fake service"
version = "{version}"
tool = "fakesvc"
category = "other"
binaries = ["fakesvc"]

[description]
en = "A fake service for tests."

[settings.port]
type = "port"
default = {port}
label = {{ en = "Port" }}

[settings.greeting]
type = "string"
default = "hello"

[[services]]
name = "fakesvc"
binary = "fakesvc"
args = ["--listen", "127.0.0.1:{{settings.port}}", "--conf", "{{state}}/conf/app.conf"]
ports = ["{{settings.port}}"]

[[services.files]]
template = "templates/app.conf"
dest = "{{state}}/conf/app.conf"

[[services.init]]
binary = "fakesvc"
args = ["--init", "{{state}}/data"]
creates = "{{state}}/data"
"#
    )
}

fn write_source(dir: &Path, text: &str) {
    std::fs::create_dir_all(dir.join("templates")).expect("mkdir");
    std::fs::write(dir.join("plugin.toml"), text).expect("manifest");
    std::fs::write(
        dir.join("templates").join("app.conf"),
        "port = {settings.port}\nstate = {state}\ngreeting = {settings.greeting}\n",
    )
    .expect("template");
}

fn install_fake_version(paths: &Paths) -> PathBuf {
    let dir = paths.versions_dir().join("fakesvc").join("1.0.0");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let exe = dir.join(format!("fakesvc{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(std::env::current_exe().expect("test exe"), &exe).expect("copy fake");
    exe
}

async fn call(state: &State, m: &str, params: Value) -> Response {
    dispatch(Request::new(1, m, params), state).await
}

fn ok<T: serde::de::DeserializeOwned>(r: Response) -> T {
    assert!(r.error.is_none(), "{r:?}");
    serde_json::from_value(r.result.expect("result")).expect("decode")
}

async fn wait_for_port(port: u16) {
    for _ in 0..100 {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("nothing listens on {port}");
}

async fn plugin_lifecycle() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path().join("home"));
    let src = tmp.path().join("src");
    let port = free_port();
    write_source(&src, &manifest("0.1.0", port));
    let state = State::new("test".into(), paths.clone(), None);

    // Install: copied, switched on, permissions listed.
    let p: PluginInfo = ok(call(
        &state,
        method::PLUGINS_INSTALL_LOCAL,
        json!({ "path": src.display().to_string() }),
    )
    .await);
    assert_eq!(p.id, ID);
    assert!(p.enabled);
    assert_eq!(p.source, "local");
    assert_eq!(p.permissions.ports, vec![port]);
    assert_eq!(p.permissions.setup_steps, 1);
    assert!(paths.plugins_dir().join(ID).join("plugin.toml").is_file());

    // Its service starts like a built-in one: template written, setup run.
    install_fake_version(&paths);
    let s: ServiceInfo = ok(call(
        &state,
        method::SERVICES_START,
        json!({"service": "fakesvc"}),
    )
    .await);
    assert_eq!(s.module, ID);
    wait_for_port(port).await;
    let svc_state = paths.data_dir().join("services").join("fakesvc");
    let conf = std::fs::read_to_string(svc_state.join("conf").join("app.conf")).expect("conf");
    assert!(conf.contains(&format!("port = {port}")), "{conf}");
    assert!(!conf.contains("{state}"), "{conf}");
    assert!(svc_state.join("data").join("made-by-init").is_file());

    // A new port: saved, the service restarts on it.
    let new_port = free_port();
    let st: ModuleSettings = ok(call(
        &state,
        method::MODULES_SET_SETTINGS,
        json!({ "module": ID, "values": { "port": new_port.to_string() } }),
    )
    .await);
    assert_eq!(st.restarted, vec!["fakesvc".to_owned()]);
    let port_setting = st.settings.iter().find(|s| s.key == "port").expect("port");
    assert_eq!(port_setting.value, json!(new_port));
    // Only the changed value is saved; defaults stay defaults.
    let config = std::fs::read_to_string(paths.config_file()).expect("config");
    assert!(config.contains(&format!("port = {new_port}")), "{config}");
    assert!(!config.contains("greeting"), "{config}");
    wait_for_port(new_port).await;
    let conf = std::fs::read_to_string(svc_state.join("conf").join("app.conf")).expect("conf");
    assert!(conf.contains(&format!("port = {new_port}")), "{conf}");
    let r = call(
        &state,
        method::MODULES_SET_SETTINGS,
        json!({ "module": ID, "values": { "port": 80 } }),
    )
    .await;
    assert!(r.error.is_some(), "{r:?}");
    let r = call(
        &state,
        method::MODULES_SET_SETTINGS,
        json!({ "module": ID, "values": { "nope": 1 } }),
    )
    .await;
    assert!(r.error.is_some(), "{r:?}");

    // Update: the running service comes back with the new copy and keeps
    // the saved port.
    write_source(&src, &manifest("0.2.0", port));
    let p: PluginInfo = ok(call(
        &state,
        method::PLUGINS_INSTALL_LOCAL,
        json!({ "path": src.display().to_string() }),
    )
    .await);
    assert_eq!(p.version.as_deref(), Some("0.2.0"));
    assert_eq!(p.permissions.ports, vec![new_port]);
    wait_for_port(new_port).await;

    // A broken plugin folder is listed with its error, the good one still loads.
    let broken = paths.plugins_dir().join("dev.example.broken");
    std::fs::create_dir_all(&broken).expect("mkdir");
    std::fs::write(broken.join("plugin.toml"), "api = 1\nid = ").expect("write");
    let list: PluginsResult = ok(call(&state, method::PLUGINS_LIST, Value::Null).await);
    assert_eq!(list.plugins.len(), 2);
    assert!(list.plugins[0].error.is_some(), "{:?}", list.plugins[0]);
    assert!(list.plugins[1].error.is_none(), "{:?}", list.plugins[1]);
    std::fs::remove_dir_all(&broken).expect("rm");

    // Removing a built-in module as a plugin is refused before anything stops.
    let r = call(
        &state,
        method::PLUGINS_REMOVE,
        json!({ "id": "ge.javal.env.nginx" }),
    )
    .await;
    assert_eq!(
        r.error.as_ref().map(|e| e.code),
        Some(code::NOT_FOUND),
        "{r:?}"
    );

    // The installed copy stops loading (a newer plugin format) while its
    // service runs: remove with purge still stops it and deletes its data.
    let installed = paths.plugins_dir().join(ID).join("plugin.toml");
    let text = std::fs::read_to_string(&installed).expect("read");
    std::fs::write(&installed, text.replace("api = 1", "api = 2")).expect("break");
    let list: PluginsResult = ok(call(&state, method::PLUGINS_LIST, Value::Null).await);
    assert!(list.plugins[0].error.is_some(), "{:?}", list.plugins[0]);
    let p: PluginInfo = ok(call(
        &state,
        method::PLUGINS_REMOVE,
        json!({ "id": ID, "purge": true }),
    )
    .await);
    assert!(!p.enabled);
    assert!(
        std::net::TcpStream::connect(("127.0.0.1", new_port)).is_err(),
        "the service still runs"
    );
    assert!(!paths.plugins_dir().join(ID).exists());
    assert!(!svc_state.exists());
    let config = std::fs::read_to_string(paths.config_file()).expect("config");
    assert!(!config.contains(ID), "{config}");
    let list: PluginsResult = ok(call(&state, method::PLUGINS_LIST, Value::Null).await);
    assert!(list.plugins.is_empty());
    let r = call(
        &state,
        method::SERVICES_START,
        json!({"service": "fakesvc"}),
    )
    .await;
    assert!(r.error.is_some(), "{r:?}");
    state.supervisor().stop_all(false).await;
}

async fn unsafe_plugins_are_refused() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path().join("home"));
    let state = State::new("test".into(), paths.clone(), None);
    let src = tmp.path().join("src");
    let good = manifest("0.1.0", 20000);
    for bad in [
        good.replace("127.0.0.1:{settings.port}", "0.0.0.0:{settings.port}"),
        good.replace(ID, "ge.javal.env.fakesvc"),
        good.replace("binaries = [\"fakesvc\"]", "binaries = [\"php\"]"),
        good.replace("tool = \"fakesvc\"", "tool = \"nginx\""),
        good.replace("name = \"fakesvc\"", "name = \"mariadb\""),
        good.replace("{state}/conf/app.conf\"\n\n", "{state}/../../evil\"\n\n"),
    ] {
        write_source(&src, &bad);
        let r = call(
            &state,
            method::PLUGINS_INSTALL_LOCAL,
            json!({ "path": src.display().to_string() }),
        )
        .await;
        assert!(r.error.is_some(), "accepted:\n{bad}");
    }
    // A link inside the folder is refused.
    write_source(&src, &good);
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("/etc/passwd", src.join("templates").join("x")).expect("link");
        let r = call(
            &state,
            method::PLUGINS_INSTALL_LOCAL,
            json!({ "path": src.display().to_string() }),
        )
        .await;
        assert!(r.error.is_some(), "{r:?}");
    }
    // A relative path is refused.
    let r = call(
        &state,
        method::PLUGINS_INSTALL_LOCAL,
        json!({ "path": "src" }),
    )
    .await;
    assert!(r.error.is_some(), "{r:?}");
    assert!(!paths.plugins_dir().join(ID).exists());
}
