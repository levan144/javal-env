//! `tls.*` through the RPC dispatcher.

use javal_env_core::paths::Paths;
use javal_env_core::rpc::{Request, Response, TlsStatus, method};
use javal_env_daemon::{State, dispatch};
use serde_json::Value;

async fn call(state: &State, m: &str) -> Response {
    dispatch(Request::new(1, m, Value::Null), state).await
}

fn status_of(r: Response) -> TlsStatus {
    serde_json::from_value(r.result.expect("status")).expect("tls status")
}

#[tokio::test]
async fn status_creates_nothing_and_render_creates_the_ca() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = Paths::under(tmp.path());
    let state = State::new("test".into(), paths.clone(), None);

    let st = status_of(call(&state, method::TLS_STATUS).await);
    assert!(!st.exists);
    assert!(st.fingerprint.is_none());
    assert_eq!(st.permitted, vec![".test", ".localhost"]);
    assert!(
        !paths.data_dir().join("tls").exists(),
        "status is read-only"
    );

    // Rendering the web server config creates the CA.
    let nginx_state = tmp.path().join("nginx");
    javal_env_daemon::sites::render_sites(
        &paths,
        "nginx",
        &nginx_state,
        tmp.path(),
        javal_env_core::site::Layout::Direct,
        true,
    )
    .expect("render");
    let st = status_of(call(&state, method::TLS_STATUS).await);
    assert!(st.exists);
    assert_eq!(st.fingerprint.as_deref().map(str::len), Some(64));
    assert!(st.ca_cert.ends_with("ca.crt"));
}

#[tokio::test]
async fn untrust_without_a_ca_is_not_found() {
    let tmp = tempfile::tempdir().expect("tmp");
    let state = State::new("test".into(), Paths::under(tmp.path()), None);
    let r = call(&state, method::TLS_UNTRUST).await;
    assert_eq!(
        r.error.expect("no CA").code,
        javal_env_core::rpc::code::NOT_FOUND
    );
}

// On Windows `tls.trust` opens the system confirmation dialog, so it only
// runs where trust is manual.
#[cfg(not(windows))]
#[tokio::test]
async fn trust_off_windows_creates_the_ca_and_explains() {
    let tmp = tempfile::tempdir().expect("tmp");
    let state = State::new("test".into(), Paths::under(tmp.path()), None);
    let r = call(&state, method::TLS_TRUST).await;
    let e = r.error.expect("manual trust");
    assert!(e.message.contains("ca.crt"), "{}", e.message);
    let st = status_of(call(&state, method::TLS_STATUS).await);
    assert!(st.exists);
    assert_eq!(st.trusted, None);
}
