//! `hosts.*` and `helper.*` through the RPC dispatcher. Tests never reach
//! the machine's helper service (`disable_hosts_helper`), so a developer's
//! real hosts entries are safe; these check the "not running" path.

use javal_env_core::paths::Paths;
use javal_env_core::rpc::{HostsStatus, Request, Response, SiteInfo, method};
use javal_env_daemon::{State, dispatch};
use serde_json::{Value, json};

async fn call(state: &State, m: &str, params: Value) -> Response {
    dispatch(Request::new(1, m, params), state).await
}

#[tokio::test]
async fn status_and_site_warning_without_helper() {
    let tmp = tempfile::tempdir().expect("tmp");
    let state = State::new("test".into(), Paths::under(tmp.path()), None);
    state.disable_hosts_helper();

    let r = call(&state, method::HOSTS_STATUS, Value::Null).await;
    let st: HostsStatus = serde_json::from_value(r.result.expect("status")).expect("json");
    assert_eq!(st.supported, cfg!(windows));
    assert!(!st.helper);
    assert!(st.wanted.is_empty());
    assert_eq!(st.warnings.len(), 1);

    let root = tmp.path().display().to_string();
    let r = call(
        &state,
        method::SITES_ADD,
        json!({"name": "shop", "root": root}),
    )
    .await;
    let info: SiteInfo = serde_json::from_value(r.result.expect("added")).expect("info");
    assert!(
        info.warnings
            .iter()
            .any(|w| w.contains("shop.test will not resolve")),
        "{:?}",
        info.warnings
    );
    let r = call(
        &state,
        method::SITES_ADD,
        json!({"name": "api", "root": root, "domain": "api.localhost"}),
    )
    .await;
    let info: SiteInfo = serde_json::from_value(r.result.expect("added")).expect("info");
    assert!(
        !info.warnings.iter().any(|w| w.contains("resolve")),
        ".localhost resolves in browsers: {:?}",
        info.warnings
    );

    let r = call(&state, method::HOSTS_SYNC, Value::Null).await;
    let st: HostsStatus = serde_json::from_value(r.result.expect("sync")).expect("json");
    assert_eq!(st.wanted, vec!["api.localhost", "shop.test"]);
    assert!(st.mapped.is_empty());
}

// On Windows `helper.install` opens the admin prompt, so it only runs here
// where it fails fast.
#[cfg(not(windows))]
#[tokio::test]
async fn install_off_windows_explains() {
    let tmp = tempfile::tempdir().expect("tmp");
    let state = State::new("test".into(), Paths::under(tmp.path()), None);
    state.disable_hosts_helper();
    let r = call(&state, method::HELPER_INSTALL, Value::Null).await;
    assert!(r.error.expect("unsupported").message.contains("/etc/hosts"));
}
