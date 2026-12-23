//! The MCP server end to end: an MCP client talks to it over an in-memory
//! pipe, and it talks to a real daemon over the real IPC transport.

use std::path::Path;

use javal_env_core::ipc::{Endpoint, Listener};
use javal_env_core::paths::Paths;
use javal_env_daemon::{State, serve};
use javal_env_mcp::{JavalEnvMcp, Level, Options};
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Value, json};

const ROOT_PASSWORD: &str = "q8XkT2mVb7Lp4RwN9sHc3JdF";

fn test_endpoint(dir: &Path) -> Endpoint {
    #[cfg(unix)]
    {
        Endpoint::new(
            dir.join("run")
                .join("d.sock")
                .to_string_lossy()
                .into_owned(),
        )
    }
    #[cfg(windows)]
    {
        // Tests run in parallel and the clock can read the same for two of
        // them, so a counter keeps every pipe name in this process unique.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let _ = dir;
        Endpoint::new(format!(
            r"\\.\pipe\javal-env-mcp-test-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ))
    }
}

struct Setup {
    dir: tempfile::TempDir,
    endpoint: Endpoint,
}

/// A daemon with a MariaDB superuser password and a log that mentions it.
async fn daemon() -> Setup {
    daemon_with(ROOT_PASSWORD).await
}

async fn daemon_with(root_password: &str) -> Setup {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = Paths::under(dir.path());
    let state_dir = paths.data_dir().join("services").join("mariadb");
    std::fs::create_dir_all(state_dir.join("data")).expect("mariadb data");
    std::fs::write(state_dir.join("password"), root_password).expect("password");
    std::fs::create_dir_all(paths.logs_dir()).expect("logs");
    std::fs::write(
        paths.logs_dir().join("mariadb.log"),
        format!("ready\nconnect mysql://root:{root_password}@127.0.0.1:3307/\nlogin with {root_password}\n"),
    )
    .expect("log");

    let endpoint = test_endpoint(dir.path());
    let listener = Listener::bind(&endpoint).await.expect("bind");
    let state = State::new(endpoint.to_string(), paths, None);
    tokio::spawn(serve(listener, state));
    Setup { dir, endpoint }
}

fn audit_path(s: &Setup) -> std::path::PathBuf {
    s.dir.path().join("data").join("logs").join("mcp-audit.log")
}

async fn client(s: &Setup, level: Level) -> RunningService<RoleClient, ()> {
    let server = JavalEnvMcp::new(Options {
        endpoint: s.endpoint.clone(),
        daemon: None,
        level,
        audit: audit_path(s),
    });
    let (a, b) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let running = server.serve(a).await.expect("server handshake");
        let _ = running.waiting().await;
    });
    ().serve(b).await.expect("client handshake")
}

async fn call(c: &RunningService<RoleClient, ()>, tool: &str, args: Value) -> CallToolResult {
    let mut p = CallToolRequestParams::new(tool.to_string());
    if let Value::Object(o) = args {
        p = p.with_arguments(o);
    }
    c.call_tool(p).await.expect("tool call")
}

fn text(r: &CallToolResult) -> String {
    r.content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect::<Vec<_>>()
        .join("\n")
}

fn audit_lines(s: &Setup) -> Vec<Value> {
    std::fs::read_to_string(audit_path(s))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).expect("audit line is JSON"))
        .collect()
}

#[tokio::test]
async fn levels_decide_which_tools_exist() {
    let s = daemon().await;
    let names = |tools: Vec<rmcp::model::Tool>| -> Vec<String> {
        tools.into_iter().map(|t| t.name.to_string()).collect()
    };

    let read = names(
        client(&s, Level::Read)
            .await
            .list_all_tools()
            .await
            .expect("list"),
    );
    assert!(read.contains(&"status".to_string()));
    assert!(read.contains(&"service_logs".to_string()));
    assert!(!read.contains(&"start_service".to_string()), "{read:?}");

    let change = names(
        client(&s, Level::Change)
            .await
            .list_all_tools()
            .await
            .expect("list"),
    );
    assert!(change.contains(&"start_service".to_string()));
    assert!(change.contains(&"create_database".to_string()));
    assert!(
        !change.contains(&"set_database_password".to_string()),
        "{change:?}"
    );

    let full = names(
        client(&s, Level::Full)
            .await
            .list_all_tools()
            .await
            .expect("list"),
    );
    assert!(full.contains(&"set_database_password".to_string()));
    assert!(full.contains(&"uninstall_hosts_helper".to_string()));
    assert!(full.contains(&"install_plugin".to_string()));
    assert!(full.contains(&"run_module_action".to_string()));
    assert_eq!(full.len(), 53, "{full:?}");

    // A hidden tool cannot be called by name either.
    let c = client(&s, Level::Read).await;
    let mut p = CallToolRequestParams::new("start_service");
    p = p.with_arguments(
        json!({"service": "nginx"})
            .as_object()
            .cloned()
            .expect("obj"),
    );
    assert!(c.call_tool(p).await.is_err(), "unknown at read level");
}

#[tokio::test]
async fn status_reads_the_daemon_and_is_audited() {
    let s = daemon().await;
    let c = client(&s, Level::Read).await;
    let r = call(&c, "status", json!({})).await;
    assert_ne!(r.is_error, Some(true), "{}", text(&r));
    let v: Value = serde_json::from_str(&text(&r)).expect("json reply");
    assert_eq!(v["daemon"]["version"], javal_env_core::VERSION);
    assert!(v["services"].is_array());

    let audit = audit_lines(&s);
    let last = audit.last().expect("one record");
    assert_eq!(last["tool"], "status");
    assert_eq!(last["level"], "read");
    assert_eq!(last["status"], "ok");
    assert_eq!(audit.len(), 1, "a read is one line");
}

#[tokio::test]
async fn daemon_errors_reach_the_agent_and_the_audit() {
    let s = daemon().await;
    let c = client(&s, Level::Change).await;
    let r = call(&c, "start_service", json!({"service": "no-such"})).await;
    assert_eq!(r.is_error, Some(true));
    assert!(text(&r).contains("no-such"), "{}", text(&r));

    let audit = audit_lines(&s);
    let statuses: Vec<&str> = audit.iter().filter_map(|r| r["status"].as_str()).collect();
    assert_eq!(
        statuses,
        ["started", "failed"],
        "a change is logged before it runs"
    );
    let last = audit.last().expect("record");
    assert_eq!(last["tool"], "start_service");
    assert_eq!(last["arguments"], json!({"service": "no-such"}));
    assert!(last["millis"].is_number());
    assert!(audit[0].get("millis").is_none());
}

#[tokio::test]
async fn secrets_are_masked_below_full() {
    let s = daemon().await;
    let c = client(&s, Level::Change).await;

    let logs = text(
        &call(
            &c,
            "service_logs",
            json!({"service": "mariadb", "lines": 10}),
        )
        .await,
    );
    assert!(logs.contains("ready"), "{logs}");
    assert!(!logs.contains(ROOT_PASSWORD), "{logs}");
    assert!(logs.contains("[redacted]"), "{logs}");

    // A search finds what the agent may see, and never tells whether a
    // guessed password is in the log.
    for (search, found) in [("LOGIN", true), (&ROOT_PASSWORD[..4], false)] {
        let args = json!({"service": "mariadb", "search": search});
        let logs = text(&call(&c, "service_logs", args).await);
        assert_eq!(logs.contains("login with"), found, "{logs}");
        assert!(!logs.contains("ready"), "{logs}");
    }

    let info = text(&call(&c, "database_info", json!({"service": "mariadb"})).await);
    assert!(!info.contains(ROOT_PASSWORD), "{info}");
    let v: Value = serde_json::from_str(&info).expect("json");
    assert_eq!(v["user"], "root");
    assert_eq!(v["password"], "[redacted]");

    // Arguments in the audit log are masked too.
    let _ = call(
        &c,
        "add_site",
        json!({"name": "x", "root": format!("/tmp/{ROOT_PASSWORD}")}),
    )
    .await;
    let audit = std::fs::read_to_string(audit_path(&s)).expect("audit");
    assert!(!audit.contains(ROOT_PASSWORD), "{audit}");
}

#[tokio::test]
async fn a_common_word_password_does_not_hide_names() {
    // A dev setup with the password `mariadb`.
    let s = daemon_with("mariadb").await;
    let c = client(&s, Level::Change).await;
    let st = text(&call(&c, "list_services", json!({})).await);
    assert!(st.contains("\"mariadb\""), "service name intact: {st}");
    let logs = text(&call(&c, "service_logs", json!({"service": "mariadb"})).await);
    assert!(logs.contains("login with [redacted]"), "{logs}");
    assert!(!logs.contains("root:mariadb@"), "{logs}");
}

#[tokio::test]
async fn full_level_shows_the_superuser_password() {
    let s = daemon().await;
    let c = client(&s, Level::Full).await;
    let info = text(&call(&c, "database_info", json!({"service": "mariadb"})).await);
    let v: Value = serde_json::from_str(&info).expect("json");
    assert_eq!(v["password"], ROOT_PASSWORD);
    assert!(v["url"].as_str().expect("url").contains(ROOT_PASSWORD));

    // Logs stay masked even at full: only the asked-for value is shown.
    let logs = text(&call(&c, "service_logs", json!({"service": "mariadb"})).await);
    assert!(!logs.contains(ROOT_PASSWORD), "{logs}");

    // Never in the audit log.
    let audit = std::fs::read_to_string(audit_path(&s)).expect("audit");
    assert!(!audit.contains(ROOT_PASSWORD), "{audit}");
}

#[tokio::test]
async fn metrics_samples_on_demand() {
    let s = daemon().await;
    let c = client(&s, Level::Read).await;
    let started = std::time::Instant::now();
    let r = call(&c, "metrics", json!({})).await;
    assert_ne!(r.is_error, Some(true), "{}", text(&r));
    let v: Value = serde_json::from_str(&text(&r)).expect("json");
    assert!(v.is_object(), "{v}");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
}

#[test]
fn levels_parse() {
    assert_eq!("read".parse::<Level>().expect("read"), Level::Read);
    assert_eq!("full".parse::<Level>().expect("full"), Level::Full);
    assert!("admin".parse::<Level>().is_err());
    assert!(Level::Read < Level::Change && Level::Change < Level::Full);
    assert_eq!(Level::default(), Level::Change);
    assert_eq!(javal_env_mcp::needs("status"), Level::Read);
    assert_eq!(javal_env_mcp::needs("remove_version"), Level::Full);
}

/// A tool call that must fail; its message.
async fn failure(c: &RunningService<RoleClient, ()>, tool: &str, args: Value) -> String {
    let mut p = CallToolRequestParams::new(tool.to_string());
    if let Value::Object(o) = args {
        p = p.with_arguments(o);
    }
    match c.call_tool(p).await {
        Ok(r) if r.is_error == Some(true) => text(&r),
        Ok(r) => panic!("{tool} succeeded: {}", text(&r)),
        Err(e) => e.to_string(),
    }
}

#[tokio::test]
async fn actions_respect_levels_and_hide_secret_inputs() {
    const TOKEN: &str = "Zr7wQe2Lm9Xk4Tb8Vn3Hs6Jd";
    let s = daemon().await;
    let src = s.dir.path().join("plugin-src");
    std::fs::create_dir_all(&src).expect("plugin folder");
    std::fs::write(
        src.join("plugin.toml"),
        r#"api = 1
id = "dev.example.acts"
name = "Acts"
version = "0.1.0"
tool = "acts"
category = "other"
binaries = ["acts"]

[description]
en = "Has actions."

[settings.key]
type = "secret"
default = ""

[[services]]
name = "acts"
binary = "acts"
args = ["--key={settings.key}"]

[[actions]]
id = "wipe"
binary = "acts"
args = ["--wipe"]
confirm = { en = "Wipe everything?" }

[[actions]]
id = "login"
binary = "acts"
args = ["--token", "{input.token}"]

[actions.inputs.token]
type = "secret"
default = ""
required = true
"#,
    )
    .expect("manifest");

    let full = client(&s, Level::Full).await;
    let installed = call(
        &full,
        "install_plugin_folder",
        json!({"path": src.to_string_lossy()}),
    )
    .await;
    assert_ne!(installed.is_error, Some(true), "{}", text(&installed));

    // Below full, an action that asks for confirmation is refused.
    let change = client(&s, Level::Change).await;
    let msg = failure(
        &change,
        "run_module_action",
        json!({"module": "dev.example.acts", "action": "wipe"}),
    )
    .await;
    assert!(msg.contains("full access"), "{msg}");

    // At full the confirmation is given; it then fails for another reason
    // (nothing installed to run).
    let msg = failure(
        &full,
        "run_module_action",
        json!({"module": "dev.example.acts", "action": "wipe"}),
    )
    .await;
    assert!(!msg.contains("confirmation"), "{msg}");
    assert!(!msg.contains("full access"), "{msg}");

    // A secret input never reaches the audit log or the answer.
    let msg = failure(
        &change,
        "run_module_action",
        json!({"module": "dev.example.acts", "action": "login", "inputs": {"token": TOKEN}}),
    )
    .await;
    assert!(!msg.contains(TOKEN), "{msg}");
    let audit = std::fs::read_to_string(audit_path(&s)).expect("audit");
    assert!(audit.contains("run_module_action"), "{audit}");
    assert!(!audit.contains(TOKEN), "{audit}");

    // A secret setting a service prints in its log is masked below full.
    const KEY: &str = "Pq4Wn8Ys2Ku6Ze1Rf5Hv9Lc3";
    let set = call(
        &full,
        "set_module_settings",
        json!({"module": "dev.example.acts", "values": {"key": KEY}}),
    )
    .await;
    assert_ne!(set.is_error, Some(true), "{}", text(&set));
    std::fs::write(
        s.dir.path().join("data").join("logs").join("acts.log"),
        format!("starting acts --key={KEY}\n"),
    )
    .expect("log");
    let logs = text(&call(&change, "service_logs", json!({"service": "acts"})).await);
    assert!(logs.contains("starting acts"), "{logs}");
    assert!(!logs.contains(KEY), "{logs}");
}
