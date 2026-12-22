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
use std::io::Write;

use ed25519_dalek::SigningKey;
use javal_env_core::registry::{current_platform, sign};
use javal_env_core::rpc::{
    InstallResult, ModuleSettings, PluginInfo, PluginSourcesResult, PluginsAvailableResult,
    PluginsResult, Request, Response, ServiceInfo, code, method,
};
use javal_env_daemon::{State, dispatch};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[cfg(feature = "wasm")]
#[path = "../../wasm/tests/common/mod.rs"]
mod guest;

const ID: &str = "dev.example.fakesvc";

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--init") {
        let dir = args.get(i + 1).expect("folder after --init");
        std::fs::create_dir_all(dir).expect("create init folder");
        let mark = std::env::var("FAKESVC_MARK").unwrap_or_else(|_| "yes".into());
        std::fs::write(Path::new(dir).join("made-by-init"), mark).expect("write");
        std::process::exit(0);
    }
    if let Some(i) = args.iter().position(|a| a == "--echo") {
        let mark = std::env::var("FAKESVC_MARK").unwrap_or_default();
        println!("{} mark={mark}", args[i + 1..].join("|"));
        let cwd = std::env::current_dir().expect("cwd");
        println!("cwd={}", cwd.display());
        std::process::exit(0);
    }
    if args.iter().any(|a| a == "--fail") {
        eprintln!("something broke");
        std::process::exit(3);
    }
    if args.iter().any(|a| a == "--orphan") {
        // Leave a child behind that still holds our stdout and stderr.
        std::process::Command::new(std::env::current_exe().expect("own path"))
            .arg("--nap")
            .spawn()
            .expect("start child");
        println!("left");
        std::process::exit(0);
    }
    if args.iter().any(|a| a == "--nap") {
        std::thread::sleep(Duration::from_secs(8));
        std::process::exit(0);
    }
    if args.iter().any(|a| a == "--hang") {
        std::thread::sleep(Duration::from_secs(30));
        std::process::exit(0);
    }
    if let Some(i) = args.iter().position(|a| a == "--listen") {
        let addr = args.get(i + 1).expect("address after --listen");
        if let Ok(out) = std::env::var("FAKESVC_OUT") {
            let mark = std::env::var("FAKESVC_MARK").unwrap_or_default();
            std::fs::write(out, mark).expect("write env mark");
        }
        let listener = std::net::TcpListener::bind(addr).expect("bind fake service");
        for conn in listener.incoming() {
            drop(conn);
        }
        std::process::exit(0);
    }
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(plugin_lifecycle());
    rt.block_on(unsafe_plugins_are_refused());
    rt.block_on(registry_plugins());
    rt.block_on(script_launcher_env_and_ranges());
    rt.block_on(actions_run());
    #[cfg(feature = "wasm")]
    rt.block_on(plugin_code());
    #[cfg(feature = "wasm")]
    rt.block_on(plugin_code_hooks());
    #[cfg(feature = "wasm")]
    rt.block_on(clients_wait_while_data_is_prepared());
    println!("plugins: all tests passed");
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port()
}

/// The first of `n` consecutive free ports.
fn free_run(n: u16) -> u16 {
    for low in (30000..60000).step_by(37) {
        if (low..low + n).all(|p| std::net::TcpListener::bind(("127.0.0.1", p)).is_ok()) {
            return low;
        }
    }
    panic!("no {n} free ports in a row");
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

[settings.users]
type = "list"
default = []
unique = "name"

[settings.users.fields.name]
type = "string"
default = ""
required = true

[settings.users.fields.password]
type = "secret"
default = ""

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
        "port = {settings.port}\nstate = {state}\ngreeting = {settings.greeting}\n\
         {#each settings.users}\nuser {item.name}:{item.password}\n{/each}\n\
         users = {settings.users|json}\n",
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
    assert!(conf.contains("users = []"), "{conf}");

    // A list setting: saved in config.toml, rendered by the template loop.
    let users = json!([{ "name": "ann", "password": "pw&1" }, { "name": "ben" }]);
    let st: ModuleSettings = ok(call(
        &state,
        method::MODULES_SET_SETTINGS,
        json!({ "module": ID, "values": { "users": users } }),
    )
    .await);
    let listed = st
        .settings
        .iter()
        .find(|s| s.key == "users")
        .expect("users");
    assert_eq!(listed.kind, "list");
    assert_eq!(listed.fields.len(), 2);
    assert_eq!(listed.value[1]["password"], "");
    let conf = std::fs::read_to_string(svc_state.join("conf").join("app.conf")).expect("conf");
    assert!(conf.contains("user ann:pw&1\nuser ben:\n"), "{conf}");
    let st: ModuleSettings =
        ok(call(&state, method::MODULES_SETTINGS, json!({ "module": ID })).await);
    let listed = st
        .settings
        .iter()
        .find(|s| s.key == "users")
        .expect("users");
    assert_eq!(listed.value[0]["name"], "ann");
    for bad in [
        json!([{ "name": "ann" }, { "name": "ann" }]),
        json!([{ "name": "" }]),
        json!([{ "nick": "x" }]),
        json!("ann"),
    ] {
        let r = call(
            &state,
            method::MODULES_SET_SETTINGS,
            json!({ "module": ID, "values": { "users": bad } }),
        )
        .await;
        assert!(r.error.is_some(), "{bad}: {r:?}");
    }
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
    // A setting cannot put a listen-everywhere address into a template.
    let r = call(
        &state,
        method::MODULES_SET_SETTINGS,
        json!({ "module": ID, "values": { "greeting": "0.0.0.0" } }),
    )
    .await;
    assert!(
        r.error
            .as_ref()
            .is_some_and(|e| e.message.contains("every network interface")),
        "{r:?}"
    );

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
    // Reviewing a reinstall shows the saved port, and installing what was
    // reviewed works (`jve plugin install --dev` does exactly this).
    let seen: PluginInfo = ok(call(
        &state,
        method::PLUGINS_INSPECT_LOCAL,
        json!({ "path": src.display().to_string() }),
    )
    .await);
    assert_eq!(seen.permissions.ports, vec![new_port]);
    let _: PluginInfo = ok(call(
        &state,
        method::PLUGINS_INSTALL_LOCAL,
        json!({
            "path": src.display().to_string(),
            "expected": { "id": seen.id, "version": seen.version, "permissions": seen.permissions },
        }),
    )
    .await);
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
    // A folder that changed since it was reviewed is refused.
    let _ = std::fs::remove_file(src.join("templates").join("x"));
    let r = call(
        &state,
        method::PLUGINS_INSTALL_LOCAL,
        json!({
            "path": src.display().to_string(),
            "expected": {
                "id": ID,
                "version": "0.1.0",
                "permissions": { "ports": [20001], "binaries": ["fakesvc"], "services": ["fakesvc"],
                                 "keeps_running": false, "setup_steps": 1 }
            }
        }),
    )
    .await;
    assert!(
        r.error
            .as_ref()
            .is_some_and(|e| e.message.contains("changed since")),
        "{r:?}"
    );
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

fn file_url(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}/")
    } else {
        format!("file:///{s}/")
    }
}

/// Zip `files` into `path`; returns the artifact JSON for an index.
fn zip_into(path: &Path, url: &str, files: &[(String, Vec<u8>)]) -> Value {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    let mut w = zip::ZipWriter::new(std::fs::File::create(path).expect("create zip"));
    for (name, data) in files {
        w.start_file(name.as_str(), zip::write::SimpleFileOptions::default())
            .expect("start");
        w.write_all(data).expect("write");
    }
    w.finish().expect("finish");
    let bytes = std::fs::read(path).expect("read zip");
    json!({ "url": url, "sha256": hex::encode(Sha256::digest(&bytes)), "size": bytes.len() })
}

/// Package the plugin folder `src` into `reg` and return its index entry.
fn package(reg: &Path, src: &Path, id: &str, version: &str) -> Value {
    let m = javal_env_core::plugin::lint(src, true).expect("lint package");
    let files: Vec<(String, Vec<u8>)> = javal_env_core::plugin::package_files(src)
        .expect("files")
        .into_iter()
        .map(|rel| {
            let data = std::fs::read(rel.split('/').fold(src.to_path_buf(), |p, x| p.join(x)))
                .expect("read");
            (rel, data)
        })
        .collect();
    let url = format!("plugins/{id}-{version}.zip");
    let artifact = zip_into(&reg.join(&url), &url, &files);
    json!({
        "version": version,
        "api": 1,
        "name": m.name,
        "description": { "en": "from a registry" },
        "category": "other",
        "permissions": javal_env_core::plugin::permissions(&m),
        "artifact": artifact,
    })
}

fn publish(dir: &Path, key: &SigningKey, serial: u64, tools: Value, plugins: Value) {
    let index = json!({
        "schema": 1, "serial": serial, "expires": 4_000_000_000u64,
        "tools": tools, "plugins": plugins,
    });
    let bytes = serde_json::to_vec_pretty(&index).expect("json");
    std::fs::write(dir.join("index.json"), &bytes).expect("index");
    let sig = serde_json::to_vec(&sign(&bytes, key, None)).expect("sig");
    std::fs::write(dir.join("index.json.sig"), sig).expect("sig file");
}

async fn registry_plugins() {
    let tmp = tempfile::tempdir().expect("tmp");
    let root = tmp.path();
    let official = root.join("official");
    let third = root.join("third");
    std::fs::create_dir_all(&official).expect("mkdir");
    std::fs::create_dir_all(&third).expect("mkdir");
    let official_key = SigningKey::from_bytes(&[3; 32]);
    let third_key = SigningKey::from_bytes(&[4; 32]);
    let paths = Paths::under(root.join("home"));
    std::fs::create_dir_all(paths.config_dir()).expect("config dir");
    std::fs::write(
        paths.config_file(),
        format!(
            "[registry]\nurl = \"{}\"\ntrusted_keys = [\"{}\"]\n",
            file_url(&official),
            hex::encode(official_key.verifying_key().as_bytes())
        ),
    )
    .expect("config");
    let state = State::new("test".into(), paths.clone(), None);
    let port = free_port();

    // Official registry: our plugin 0.1.0, plus an official-prefix plugin.
    let src = root.join("src");
    write_source(&src, &manifest("0.1.0", port));
    let v1 = package(&official, &src, ID, "0.1.0");
    let off_src = root.join("off-src");
    write_source(
        &off_src,
        &manifest("1.0.0", free_port())
            .replace(ID, "ge.javal.env.fakeoff")
            .replace("fakesvc", "fakeoff"),
    );
    let off = package(&official, &off_src, "ge.javal.env.fakeoff", "1.0.0");
    publish(
        &official,
        &official_key,
        1,
        json!({}),
        json!({ ID: { "versions": [v1.clone()] }, "ge.javal.env.fakeoff": { "versions": [off.clone()] } }),
    );

    // Third-party source: the same id, a reserved id it may not offer, and a
    // plugin whose program comes from this source's own tools block.
    let other_src = root.join("other-src");
    write_source(
        &other_src,
        &manifest("2.0.0", free_port())
            .replace(ID, "dev.example.other")
            .replace("fakesvc", "othertool"),
    );
    let other = package(&third, &other_src, "dev.example.other", "2.0.0");
    let evil = package(&third, &off_src, "ge.javal.env.fakeoff", "1.0.0");
    let third_v = package(&third, &src, ID, "0.1.0");
    let tool_zip = zip_into(
        &third.join("tools/othertool-1.0.0.zip"),
        "tools/othertool-1.0.0.zip",
        &[("othertool.txt".to_owned(), b"tool".to_vec())],
    );
    publish(
        &third,
        &third_key,
        1,
        json!({ "othertool": { "versions": [
            { "version": "1.0.0", "platforms": { current_platform(): tool_zip } }
        ]}}),
        json!({
            ID: { "versions": [third_v] },
            "dev.example.other": { "versions": [other] },
            "ge.javal.env.fakeoff": { "versions": [evil] },
        }),
    );

    // Sources: bad ones refused, a good one added.
    let third_hex = hex::encode(third_key.verifying_key().as_bytes());
    for bad in [
        json!({ "url": "http://x.example/", "key": third_hex }),
        json!({ "url": file_url(&third), "key": "abcd" }),
        json!({ "url": file_url(&official), "key": third_hex }),
        json!({ "url": file_url(&third), "key": third_hex, "name": "official" }),
    ] {
        let r = call(&state, method::PLUGINS_SOURCES_ADD, bad.clone()).await;
        assert!(r.error.is_some(), "accepted {bad}");
    }
    let s: PluginSourcesResult = ok(call(
        &state,
        method::PLUGINS_SOURCES_ADD,
        json!({ "url": file_url(&third), "key": third_hex, "name": "third" }),
    )
    .await);
    assert_eq!(s.sources.len(), 2);
    assert!(s.sources[0].official);
    assert_eq!(s.sources[1].name, "third");

    // Listing: both sources; the reserved id from the third source is ignored.
    let a: PluginsAvailableResult = ok(call(&state, method::PLUGINS_AVAILABLE, Value::Null).await);
    let ids: Vec<(String, String)> = a
        .plugins
        .iter()
        .map(|p| (p.id.clone(), p.source.clone()))
        .collect();
    assert!(
        ids.contains(&(ID.to_owned(), "official".to_owned())),
        "{ids:?}"
    );
    assert!(
        ids.contains(&(ID.to_owned(), "third".to_owned())),
        "{ids:?}"
    );
    assert!(ids.contains(&("ge.javal.env.fakeoff".to_owned(), "official".to_owned())));
    assert!(!ids.contains(&("ge.javal.env.fakeoff".to_owned(), "third".to_owned())));
    assert!(
        a.problems
            .iter()
            .any(|p| p.contains("ge.javal.env.fakeoff")),
        "{:?}",
        a.problems
    );

    // Install: the official registry wins when both offer the id.
    let p: PluginInfo = ok(call(&state, method::PLUGINS_INSTALL, json!({ "id": ID })).await);
    assert_eq!(p.source, "official");
    assert_eq!(p.version.as_deref(), Some("0.1.0"));
    assert!(p.enabled);
    // Another source cannot take it over.
    let r = call(
        &state,
        method::PLUGINS_INSTALL,
        json!({ "id": ID, "source": "third" }),
    )
    .await;
    assert!(r.error.is_some(), "{r:?}");
    // Official plugins may use the reserved prefix.
    let p: PluginInfo = ok(call(
        &state,
        method::PLUGINS_INSTALL,
        json!({ "id": "ge.javal.env.fakeoff" }),
    )
    .await);
    assert_eq!(p.source, "official");
    let list: PluginsResult = ok(call(&state, method::PLUGINS_LIST, Value::Null).await);
    assert!(list.plugins.iter().all(|p| p.error.is_none()), "{list:?}");
    // ... and can be removed again.
    ok::<PluginInfo>(
        call(
            &state,
            method::PLUGINS_REMOVE,
            json!({ "id": "ge.javal.env.fakeoff" }),
        )
        .await,
    );

    // Update: nothing newer yet, then 0.2.0.
    let p: PluginInfo = ok(call(&state, method::PLUGINS_UPDATE, json!({ "id": ID })).await);
    assert!(p.warnings.iter().any(|w| w.contains("newest")), "{p:?}");
    write_source(&src, &manifest("0.2.0", port));
    let v2 = package(&official, &src, ID, "0.2.0");
    publish(
        &official,
        &official_key,
        2,
        json!({}),
        json!({ ID: { "versions": [v1.clone(), v2.clone()] } }),
    );
    let a: PluginsAvailableResult = ok(call(&state, method::PLUGINS_AVAILABLE, Value::Null).await);
    let entry = a
        .plugins
        .iter()
        .find(|p| p.id == ID && p.official)
        .expect("listed");
    assert!(entry.update);
    assert_eq!(entry.installed_version.as_deref(), Some("0.1.0"));
    let p: PluginInfo = ok(call(&state, method::PLUGINS_UPDATE, json!({ "id": ID })).await);
    assert_eq!(p.version.as_deref(), Some("0.2.0"));

    // A package that does more than its entry says, or does not match its
    // hash, is refused and the installed copy stays.
    write_source(
        &src,
        &manifest("0.3.0", port).replace(
            "ports = [\"{settings.port}\"]",
            "ports = [\"{settings.port}\", 4999]",
        ),
    );
    let mut v3 = package(&official, &src, ID, "0.3.0");
    v3["permissions"]["ports"] = json!([port]);
    publish(
        &official,
        &official_key,
        3,
        json!({}),
        json!({ ID: { "versions": [v2.clone(), v3] } }),
    );
    let r = call(&state, method::PLUGINS_UPDATE, json!({ "id": ID })).await;
    assert!(
        r.error
            .as_ref()
            .is_some_and(|e| e.message.contains("more than")),
        "{r:?}"
    );
    write_source(&src, &manifest("0.3.0", port));
    let mut v3 = package(&official, &src, ID, "0.3.0");
    v3["artifact"]["sha256"] = json!("0".repeat(64));
    publish(
        &official,
        &official_key,
        4,
        json!({}),
        json!({ ID: { "versions": [v2, v3] } }),
    );
    let r = call(&state, method::PLUGINS_UPDATE, json!({ "id": ID })).await;
    assert!(r.error.is_some(), "{r:?}");
    let list: PluginsResult = ok(call(&state, method::PLUGINS_LIST, Value::Null).await);
    let mine = list
        .plugins
        .iter()
        .find(|p| p.id == ID)
        .expect("still installed");
    assert_eq!(mine.version.as_deref(), Some("0.2.0"));

    // A third-party plugin gets its program from its own source.
    let p: PluginInfo = ok(call(
        &state,
        method::PLUGINS_INSTALL,
        json!({ "id": "dev.example.other" }),
    )
    .await);
    assert_eq!(p.source, file_url(&third));
    let r: InstallResult = ok(call(
        &state,
        method::VERSIONS_INSTALL,
        json!({ "tool": "othertool" }),
    )
    .await);
    assert!(r.downloaded);
    assert!(Path::new(&r.installed.path).join("othertool.txt").is_file());

    // Removing the source keeps its plugins; updates then fail clearly.
    let s: PluginSourcesResult = ok(call(
        &state,
        method::PLUGINS_SOURCES_REMOVE,
        json!({ "source": "third" }),
    )
    .await);
    assert_eq!(s.sources.len(), 1);
    let r = call(
        &state,
        method::PLUGINS_UPDATE,
        json!({ "id": "dev.example.other" }),
    )
    .await;
    assert!(
        r.error
            .as_ref()
            .is_some_and(|e| e.message.contains("no longer a plugin source")),
        "{r:?}"
    );
    // Its program is not fetched from the official registry instead.
    std::fs::remove_dir_all(paths.versions_dir().join("othertool")).expect("rm tool");
    let r = call(
        &state,
        method::VERSIONS_INSTALL,
        json!({ "tool": "othertool" }),
    )
    .await;
    assert!(
        r.error
            .as_ref()
            .is_some_and(|e| e.message.contains("no longer a plugin source")),
        "{r:?}"
    );

    // When the official registry cannot be read, an id another source also
    // offers is not installed from there unless that source is named.
    ok::<PluginSourcesResult>(
        call(
            &state,
            method::PLUGINS_SOURCES_ADD,
            json!({ "url": file_url(&third), "key": third_hex }),
        )
        .await,
    );
    ok::<PluginInfo>(call(&state, method::PLUGINS_REMOVE, json!({ "id": ID })).await);
    std::fs::remove_file(official.join("index.json.sig")).expect("break official");
    let r = call(&state, method::PLUGINS_INSTALL, json!({ "id": ID })).await;
    assert!(
        r.error
            .as_ref()
            .is_some_and(|e| e.message.contains("official registry could not be read")),
        "{r:?}"
    );
    let a: PluginsAvailableResult = ok(call(&state, method::PLUGINS_AVAILABLE, Value::Null).await);
    assert!(
        a.problems.iter().any(|p| p.starts_with("official")),
        "{:?}",
        a.problems
    );
    assert!(a.plugins.iter().any(|p| p.id == ID && !p.official));
    let p: PluginInfo = ok(call(
        &state,
        method::PLUGINS_INSTALL,
        json!({ "id": ID, "source": file_url(&third) }),
    )
    .await);
    assert_eq!(p.source, file_url(&third));
    state.supervisor().stop_all(false).await;
}

/// A service started through a script (`.cmd` on Windows, `.sh`
/// elsewhere), with environment variables and a port range.
async fn script_launcher_env_and_ranges() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path().join("home"));
    let src = tmp.path().join("src");
    let port = free_port();
    let low = free_run(3);
    let text = format!(
        r#"api = 1
id = "dev.example.scriptsvc"
name = "Script service"
version = "0.1.0"
tool = "scriptsvc"
category = "other"
binaries = ["scriptsvc"]

[description]
en = "Started through a script."

[[services]]
name = "scriptsvc"
binary = "scriptsvc"
launcher = "script"
args = ["--listen", "127.0.0.1:{port}"]
ports = [{port}]
port_ranges = [[{low}, {high}]]

[services.env]
FAKESVC_MARK = "from-env"
FAKESVC_OUT = "{{state}}/env.txt"

[[services.init]]
binary = "scriptsvc"
launcher = "script"
args = ["--init", "{{state}}/data"]
creates = "{{state}}/data"
"#,
        high = low + 2
    );
    std::fs::create_dir_all(&src).expect("mkdir");
    std::fs::write(src.join("plugin.toml"), text).expect("manifest");
    let state = State::new("test".into(), paths.clone(), None);
    let p: PluginInfo = ok(call(
        &state,
        method::PLUGINS_INSTALL_LOCAL,
        json!({ "path": src.display().to_string() }),
    )
    .await);
    let mut want = vec![port, low, low + 1, low + 2];
    want.sort_unstable();
    assert_eq!(p.permissions.ports, want);

    // The version holds the real program and a script that runs it.
    let dir = paths.versions_dir().join("scriptsvc").join("1.0.0");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let exe = dir.join(format!("real{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(std::env::current_exe().expect("test exe"), &exe).expect("copy fake");
    #[cfg(windows)]
    std::fs::write(
        dir.join("scriptsvc.cmd"),
        "@echo off\r\n\"%~dp0real.exe\" %*\r\n",
    )
    .expect("script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("scriptsvc.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nexec \"$(dirname \"$0\")/real\" \"$@\"\n",
        )
        .expect("script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    let s: ServiceInfo = ok(call(
        &state,
        method::SERVICES_START,
        json!({"service": "scriptsvc"}),
    )
    .await);
    assert_eq!(s.module, "dev.example.scriptsvc");
    wait_for_port(port).await;
    let svc_state = paths.data_dir().join("services").join("scriptsvc");
    let init = std::fs::read_to_string(svc_state.join("data").join("made-by-init")).expect("init");
    assert_eq!(init, "from-env");
    let mut seen = String::new();
    for _ in 0..100 {
        seen = std::fs::read_to_string(svc_state.join("env.txt")).unwrap_or_default();
        if !seen.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(seen, "from-env");

    let r = call(
        &state,
        method::PLUGINS_REMOVE,
        json!({ "id": "dev.example.scriptsvc", "purge": true }),
    )
    .await;
    assert!(r.error.is_none(), "{r:?}");
}

/// Actions: listed with their inputs, run with inputs filled in and the
/// service's environment, confirmation enforced, failures and timeouts.
async fn actions_run() {
    use javal_env_core::rpc::{ActionResult, ModuleActions};
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path().join("home"));
    let src = tmp.path().join("src");
    let port = free_port();
    let text = format!(
        r#"api = 1
id = "dev.example.actsvc"
name = "Action service"
version = "0.1.0"
tool = "actsvc"
category = "other"
binaries = ["actsvc"]

[description]
en = "Has actions."

[settings.greeting]
type = "string"
default = "hi"

[[services]]
name = "actsvc"
binary = "actsvc"
args = ["--listen", "127.0.0.1:{port}"]
ports = [{port}]

[services.env]
FAKESVC_MARK = "svc-env"

[[actions]]
id = "echo"
label = {{ en = "Echo" }}
binary = "actsvc"
args = ["--echo", "{{input.word}}", "{{settings.greeting}}", "n={{input.count}}"]

[actions.inputs.word]
type = "string"
default = ""
required = true

[actions.inputs.count]
type = "int"
default = 1
min = 1
max = 5

[[actions]]
id = "wipe"
binary = "actsvc"
args = ["--echo", "wiped"]
confirm = {{ en = "Wipe everything?" }}

[[actions]]
id = "ping"
binary = "actsvc"
args = ["--echo", "pong"]
requires_running = true

[[actions]]
id = "broken"
binary = "actsvc"
args = ["--fail"]

[[actions]]
id = "slow"
binary = "actsvc"
args = ["--hang"]
timeout_secs = 1

[[actions]]
id = "orphan"
binary = "actsvc"
args = ["--orphan"]

[[actions]]
id = "offline"
binary = "actsvc"
args = ["--echo", "offline"]
requires_stopped = true
"#
    );
    std::fs::create_dir_all(&src).expect("mkdir");
    std::fs::write(src.join("plugin.toml"), text).expect("manifest");
    let state = State::new("test".into(), paths.clone(), None);
    let p: PluginInfo = ok(call(
        &state,
        method::PLUGINS_INSTALL_LOCAL,
        json!({ "path": src.display().to_string() }),
    )
    .await);
    assert_eq!(
        p.permissions.actions,
        [
            "echo", "wipe", "ping", "broken", "slow", "orphan", "offline"
        ]
    );
    let dir = paths.versions_dir().join("actsvc").join("1.0.0");
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::copy(
        std::env::current_exe().expect("test exe"),
        dir.join(format!("actsvc{}", std::env::consts::EXE_SUFFIX)),
    )
    .expect("copy fake");

    let list: ModuleActions = ok(call(
        &state,
        method::MODULES_ACTIONS,
        json!({ "module": "dev.example.actsvc" }),
    )
    .await);
    let echo = &list.actions[0];
    assert_eq!(echo.label, "Echo");
    assert_eq!(
        echo.inputs
            .iter()
            .map(|i| i.key.as_str())
            .collect::<Vec<_>>(),
        ["word", "count"]
    );
    assert_eq!(list.actions[1].confirm.as_deref(), Some("Wipe everything?"));
    assert_eq!(list.actions[0].service.as_deref(), Some("actsvc"));

    let run = |action: &str, inputs: Value, confirmed: bool| {
        call(
            &state,
            method::MODULES_RUN_ACTION,
            json!({ "module": "dev.example.actsvc", "action": action, "inputs": inputs, "confirmed": confirmed }),
        )
    };
    let r: ActionResult = ok(run("echo", json!({ "word": "a b;c", "count": "3" }), false).await);
    assert!(r.ok, "{r:?}");
    assert!(
        r.output.contains("a b;c|hi|n=3 mark=svc-env"),
        "{}",
        r.output
    );
    let svc_state = paths.data_dir().join("services").join("actsvc");
    let cwd = std::fs::canonicalize(&svc_state).expect("state");
    assert!(
        r.output.lines().any(|l| l
            .strip_prefix("cwd=")
            .is_some_and(|c| std::fs::canonicalize(c).ok() == Some(cwd.clone()))),
        "{}",
        r.output
    );
    for (inputs, why) in [
        (json!({}), "required"),
        (json!({ "word": "x", "count": 9 }), "outside"),
        (json!({ "word": "x", "nope": 1 }), "no input"),
    ] {
        let r = run("echo", inputs, false).await;
        let msg = r
            .error
            .as_ref()
            .map(|e| e.message.clone())
            .unwrap_or_default();
        assert!(msg.contains(why), "{why}: {r:?}");
    }
    // Confirmation is enforced by the daemon, whatever the client.
    let r = run("wipe", json!({}), false).await;
    assert!(r.error.is_some(), "{r:?}");
    let r: ActionResult = ok(run("wipe", json!({}), true).await);
    assert!(r.output.contains("wiped"), "{}", r.output);
    // Needs its service running.
    let r = run("ping", json!({}), false).await;
    assert!(
        r.error
            .as_ref()
            .is_some_and(|e| e.message.contains("running")),
        "{r:?}"
    );
    let r: ActionResult = ok(run("offline", json!({}), false).await);
    assert!(r.output.contains("offline"), "{}", r.output);
    ok::<ServiceInfo>(call(&state, method::SERVICES_START, json!({"service": "actsvc"})).await);
    wait_for_port(port).await;
    let r = run("offline", json!({}), false).await;
    assert!(
        r.error
            .as_ref()
            .is_some_and(|e| e.message.contains("stopped")),
        "{r:?}"
    );
    let r: ActionResult = ok(run("ping", json!({}), false).await);
    assert!(r.output.contains("pong"), "{}", r.output);
    // A failing command is a result, not an error.
    let r: ActionResult = ok(run("broken", json!({}), false).await);
    assert!(!r.ok);
    assert_eq!(r.exit_code, Some(3));
    assert!(r.output.contains("something broke"), "{}", r.output);
    let r = run("slow", json!({}), false).await;
    assert!(
        r.error
            .as_ref()
            .is_some_and(|e| e.message.contains("did not finish")),
        "{r:?}"
    );
    // A child left running with the pipes open does not hold the action up.
    let started = std::time::Instant::now();
    let r: ActionResult = ok(run("orphan", json!({}), false).await);
    assert!(r.ok, "{r:?}");
    assert!(r.output.contains("left"), "{}", r.output);
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "{:?}",
        started.elapsed()
    );
    let r = run("nope", json!({}), false).await;
    assert!(r.error.is_some());

    let r = call(
        &state,
        method::PLUGINS_REMOVE,
        json!({ "id": "dev.example.actsvc", "purge": true }),
    )
    .await;
    assert!(r.error.is_none(), "{r:?}");
}

/// A plugin with its own code: checked at install, asked before settings are
/// saved, and writing the service's config files.
#[cfg(feature = "wasm")]
async fn plugin_code() {
    const ID: &str = "dev.example.codesvc";
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path().join("home"));
    let src = tmp.path().join("src");
    let port = free_port();
    let text = |hooks: &str| {
        format!(
            r#"api = 1
id = "{ID}"
name = "Code service"
version = "0.1.0"
tool = "fakesvc"
category = "other"

[code]
hooks = [{hooks}]

[settings.mode]
type = "string"
default = ""

[settings.users]
type = "list"
default = []

[settings.users.fields.name]
type = "string"
default = ""

[settings.users.fields.password]
type = "secret"
default = ""

[[services]]
name = "codesvc"
binary = "fakesvc"
args = ["--listen", "127.0.0.1:{port}"]
ports = [{port}]
"#
        )
    };
    let both = text(r#""render-files", "validate-settings""#);
    std::fs::create_dir_all(&src).expect("mkdir");
    std::fs::write(src.join("plugin.toml"), &both).expect("manifest");
    let state = State::new("test".into(), paths.clone(), None);
    let install = || {
        call(
            &state,
            method::PLUGINS_INSTALL_LOCAL,
            json!({ "path": src.display().to_string() }),
        )
    };
    let refused = |r: Response, why: &str| {
        let e = r.error.expect("an error");
        assert!(e.message.contains(why), "{}", e.message);
    };
    let wasm = src.join("plugin.wasm");
    refused(install().await, "there is no plugin.wasm");
    std::fs::write(&wasm, b"\0asm\x0d\0\x01\0 and then nonsense").expect("wasm");
    refused(install().await, "not a WebAssembly component");
    let tmp_dir = env!("CARGO_TARGET_TMPDIR");
    std::fs::write(&wasm, guest::build_guest(tmp_dir, "render-only")).expect("wasm");
    refused(install().await, "does not export the `validate-settings`");
    assert!(!paths.plugins_dir().join(ID).exists());

    std::fs::write(&wasm, guest::build_guest(tmp_dir, "")).expect("wasm");
    let p: PluginInfo = ok(install().await);
    assert_eq!(p.permissions.code, ["render-files", "validate-settings"]);

    install_fake_version(&paths);
    let start = || {
        call(
            &state,
            method::SERVICES_START,
            json!({"service": "codesvc"}),
        )
    };
    let _: ServiceInfo = ok(start().await);
    wait_for_port(port).await;
    let svc = paths.data_dir().join("services").join("codesvc");
    let read = |rel: &str| std::fs::read_to_string(svc.join("conf").join(rel)).expect("conf");
    let main = read("main.conf");
    assert!(main.contains("for codesvc"), "{main}");
    let root = svc.display().to_string().replace('\\', "/");
    assert!(main.contains(&format!("root {root}/www")), "{main}");
    let log = std::fs::read_to_string(paths.logs_dir().join("codesvc.log")).expect("log");
    assert!(
        log.contains("[plugin] info: rendering for codesvc"),
        "{log}"
    );

    let set = |values: Value| {
        call(
            &state,
            method::MODULES_SET_SETTINGS,
            json!({ "module": ID, "values": values }),
        )
    };
    let st: ModuleSettings =
        ok(set(json!({ "users": [{ "name": "ann", "password": "pw-1234" }] })).await);
    assert_eq!(st.restarted, ["codesvc"]);
    assert_eq!(read("users.conf"), "name=ann password=pw-1234 \n");

    // Refused settings are not saved, whichever hook says no.
    refused(
        set(json!({ "mode": "invalid" })).await,
        "Code service: mode cannot be `invalid`",
    );
    refused(
        set(json!({ "mode": "refuse" })).await,
        "no users yet: add one",
    );
    refused(
        set(json!({ "mode": "panic" })).await,
        "the users file is broken",
    );
    refused(set(json!({ "mode": "escape" })).await, "paths must be like");
    refused(
        set(json!({ "mode": "public" })).await,
        "every network interface",
    );
    // Secrets the code repeats do not come out.
    refused(
        set(json!({ "mode": "tell" })).await,
        "name=ann password=***",
    );
    refused(
        set(json!({ "mode": "secret-path" })).await,
        "`{state}/name=ann password=***",
    );
    refused(
        set(json!({ "mode": "clash" })).await,
        "cannot exist together",
    );
    let config = std::fs::read_to_string(paths.config_file()).expect("config");
    assert!(!config.contains("mode"), "{config}");

    // A file the code no longer makes goes away.
    let _: ModuleSettings = ok(set(json!({ "mode": "fewer" })).await);
    assert_eq!(read("main.conf"), "fewer\n");
    assert!(!svc.join("conf").join("users.conf").exists());

    let _: ModuleSettings = ok(set(json!({ "mode": "folder" })).await);
    wait_for_port(port).await;
    assert!(svc.join("conf").is_file());
    let st: ModuleSettings = ok(set(json!({ "mode": "" })).await);
    assert!(st.problems.is_empty(), "{:?}", st.problems);
    wait_for_port(port).await;
    assert!(read("main.conf").contains("for codesvc"));

    // Also when an update drops the hook.
    std::fs::write(src.join("plugin.toml"), text(r#""validate-settings""#)).expect("manifest");
    let _: PluginInfo = ok(install().await);
    wait_for_port(port).await;
    assert!(!svc.join("conf").join("main.conf").exists());
    let r = call(&state, method::SERVICES_STOP, json!({"service": "codesvc"})).await;
    assert!(r.error.is_none(), "{r:?}");
}

/// The hooks that do things: before a start, after a stop, readiness and
/// actions.
#[cfg(feature = "wasm")]
async fn plugin_code_hooks() {
    use javal_env_core::rpc::ActionResult;
    const ID: &str = "dev.example.hooksvc";
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path().join("home"));
    let src = tmp.path().join("src");
    let port = free_port();
    let text = format!(
        r#"api = 1
id = "{ID}"
name = "Hook service"
version = "0.1.0"
tool = "fakesvc"
category = "other"

[code]
hooks = ["before-start", "after-stop", "health", "run-action"]
programs = ["fakesvc", "missing"]
connect = true

[settings.mode]
type = "string"
default = ""

[[services]]
name = "hooksvc"
binary = "fakesvc"
args = ["--listen", "127.0.0.1:{port}"]
ports = [{port}]

[services.env]
FAKESVC_MARK = "svc-env"

[[actions]]
id = "do"
code = true
timeout_secs = 20

[actions.inputs.mode]
type = "string"
default = ""

[actions.inputs.own]
type = "int"
default = {port}

[[actions]]
id = "wipe"
code = true
confirm = "Really?"
"#
    );
    std::fs::create_dir_all(&src).expect("mkdir");
    std::fs::write(src.join("plugin.toml"), text).expect("manifest");
    let wasm = guest::build_guest(env!("CARGO_TARGET_TMPDIR"), "");
    std::fs::write(src.join("plugin.wasm"), wasm).expect("wasm");
    let state = State::new("test".into(), paths.clone(), None);
    let p: PluginInfo = ok(call(
        &state,
        method::PLUGINS_INSTALL_LOCAL,
        json!({ "path": src.display().to_string() }),
    )
    .await);
    assert_eq!(p.permissions.code_programs, ["fakesvc", "missing"]);
    assert!(p.permissions.code_connects);
    assert_eq!(p.permissions.actions, ["do", "wipe"]);

    let svc = paths.data_dir().join("services").join("hooksvc");
    let read = |rel: &str| std::fs::read_to_string(svc.join(rel)).unwrap_or_default();
    let set = |mode: &str| {
        call(
            &state,
            method::MODULES_SET_SETTINGS,
            json!({ "module": ID, "values": { "mode": mode } }),
        )
    };
    let start = || {
        call(
            &state,
            method::SERVICES_START,
            json!({ "service": "hooksvc" }),
        )
    };
    let stop = || {
        call(
            &state,
            method::SERVICES_STOP,
            json!({ "service": "hooksvc" }),
        )
    };
    let run = |action: &str, mode: &str| {
        call(
            &state,
            method::MODULES_RUN_ACTION,
            json!({ "module": ID, "action": action, "inputs": { "mode": mode } }),
        )
    };
    install_fake_version(&paths);

    // Not ready at first: the start waits until it is.
    let _: ModuleSettings = ok(set("warm-up").await);
    let info: ServiceInfo = ok(start().await);
    assert_eq!(info.message, None);
    assert_eq!((read("starts"), read("checks")), ("1".into(), "3".into()));

    // Actions: files, ports, programs with the service's rules.
    let r: ActionResult = ok(run("do", "").await);
    assert!(r.ok && r.exit_code.is_none(), "{r:?}");
    assert_eq!(r.output, "do for Some(\"hooksvc\") with 1 settings");
    let r: ActionResult = ok(run("do", "ports").await);
    assert_eq!(r.output, "own: YES\nother: no\nlisten: no\n");
    let r: ActionResult = ok(run("do", "program missing").await);
    assert!(!r.ok, "{r:?}");
    assert!(r.output.contains("has no program `missing`"), "{r:?}");
    let r: ActionResult = ok(run("do", "program cmd").await);
    assert!(r.output.contains("[code] lists"), "{r:?}");
    let r: ActionResult = ok(run("do", "refuse").await);
    assert_eq!((r.ok, r.output.as_str()), (false, "cannot do that"));
    let r: ActionResult = ok(run("do", "large").await);
    assert!(r.truncated && r.output.len() == 64 * 1024);
    let e = run("do", "panic").await.error.expect("a crash");
    assert!(e.message.contains("the action is broken"), "{}", e.message);
    let e = run("wipe", "").await.error.expect("asks first");
    assert!(e.message.contains("Really?"), "{}", e.message);

    // After the stop the hook has run before the answer comes.
    assert_eq!(read("stops"), "");
    assert!(stop().await.error.is_none());
    assert_eq!(read("stops"), "1");

    // Data is not touched for a start that cannot happen.
    let taken = std::net::TcpListener::bind(("127.0.0.1", port)).expect("take the port");
    assert!(start().await.error.is_some());
    assert_eq!(read("starts"), "1");
    drop(taken);

    // Cleaning up goes by the settings the service ran with.
    let _: ServiceInfo = ok(start().await);
    let _: ModuleSettings = ok(set("changed").await);
    let log = std::fs::read_to_string(paths.logs_dir().join("hooksvc.log")).expect("log");
    assert!(log.contains("stop hooksvc mode=warm-up"), "{log}");
    assert!(stop().await.error.is_none());
    let stops = read("stops");

    // A refused start runs nothing.
    let _: ModuleSettings = ok(set("no").await);
    let e = start().await.error.expect("refused");
    assert!(e.message.contains("start hooksvc: no"), "{}", e.message);
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err()
    );
    assert_eq!(read("stops"), stops);
    let log = std::fs::read_to_string(paths.logs_dir().join("hooksvc.log")).expect("log");
    for line in ["start hooksvc", "health hooksvc", "stop hooksvc"] {
        assert!(log.contains(&format!("[plugin] info: {line}")), "{log}");
    }
    // What the daemon notes down is out of the code's reach.
    assert!(!svc.join("run.json").exists());
}

/// While the `before-start` hook of a sleeping service works, more clients
/// can connect and wait; they are not refused.
#[cfg(feature = "wasm")]
async fn clients_wait_while_data_is_prepared() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path().join("home"));
    let src = tmp.path().join("src");
    let port = free_port();
    let ranged = free_run(1);
    let text = format!(
        r#"api = 1
id = "dev.example.napsvc"
name = "Nap service"
version = "0.1.0"
tool = "fakesvc"
category = "other"

[code]
hooks = ["before-start"]

[settings.mode]
type = "string"
default = "nap"

[[services]]
name = "napsvc"
binary = "fakesvc"
args = ["--listen", "127.0.0.1:{port}"]
ports = [{port}]
port_ranges = [[{ranged}, {ranged}]]
"#
    );
    std::fs::create_dir_all(&src).expect("mkdir");
    std::fs::write(src.join("plugin.toml"), text).expect("manifest");
    let wasm = guest::build_guest(env!("CARGO_TARGET_TMPDIR"), "");
    std::fs::write(src.join("plugin.wasm"), wasm).expect("wasm");
    let state = State::new("test".into(), paths.clone(), None);
    let _: PluginInfo = ok(call(
        &state,
        method::PLUGINS_INSTALL_LOCAL,
        json!({ "path": src.display().to_string() }),
    )
    .await);
    install_fake_version(&paths);
    let info: ServiceInfo = ok(call(
        &state,
        method::SERVICES_SET_ON_DEMAND,
        json!({"service": "napsvc", "enabled": true, "idle_minutes": 5}),
    )
    .await);
    assert_eq!(info.status, "sleeping", "{info:?}");

    // Held ports are not checked, others are: no data is prepared for this.
    let starts = paths.data_dir().join("services/napsvc/starts");
    let taken = std::net::TcpListener::bind(("127.0.0.1", ranged)).expect("take a port");
    let start = json!({"service": "napsvc"});
    let r = call(&state, method::SERVICES_START, start).await;
    assert_eq!(r.error.expect("port taken").code, code::PORT_IN_USE);
    assert!(!starts.exists());
    drop(taken);

    let connect = || tokio::net::TcpStream::connect(("127.0.0.1", port));
    let mut clients = vec![connect().await.expect("wakes it")];
    for _ in 0..200 {
        if starts.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(starts.exists(), "the hook runs");
    for _ in 0..3 {
        clients.push(connect().await.expect("waits, not refused"));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(state.supervisor().active_spec("napsvc").await.is_none());
    // The service closes each connection it gets; one that never reached it
    // would stay open.
    for mut c in clients {
        let mut buf = [0u8; 1];
        let n = tokio::time::timeout(
            Duration::from_secs(20),
            tokio::io::AsyncReadExt::read(&mut c, &mut buf),
        )
        .await
        .expect("answered");
        assert!(matches!(n, Ok(0) | Err(_)), "{n:?}");
    }
    assert!(state.supervisor().active_spec("napsvc").await.is_some());
    state.supervisor().stop_all(false).await;
}
