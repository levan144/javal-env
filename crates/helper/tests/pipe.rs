//! The helper's pipe protocol across two processes' worth of plumbing: a
//! pipe secured like the service's, a client that asks only for the rights
//! that pipe grants users, and the caller's SID taken from the pipe.

#![cfg(windows)]

use javal_env_core::ipc::{self, Endpoint, IpcError, Listener, read_message, write_message};
use javal_env_core::rpc::{HostNames, Request, method};
use tokio::io::BufReader;

#[tokio::test]
async fn restricted_client_talks_to_a_user_level_pipe() {
    let me = ipc::current_user_sid().expect("current user");
    let dir = tempfile::tempdir().expect("tmp");
    let hosts = dir.path().join("hosts");
    std::fs::write(&hosts, "127.0.0.1 localhost\r\n").expect("hosts");

    // The service's rules without its SYSTEM owner (only SYSTEM may set
    // that), plus this user so the test also passes outside a desktop session.
    let name = format!(r"\\.\pipe\javal-env-helper-test-{}", std::process::id());
    let endpoint = Endpoint::new(name.clone());
    let sddl = format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x12018b;;;IU)(A;;0x12018b;;;{me})");
    let mut listener = Listener::bind_with_sddl(&endpoint, &sddl)
        .await
        .expect("bind");

    let server_hosts = hosts.clone();
    let server = tokio::spawn(async move {
        let pipe = listener.accept().await.expect("accept");
        let owner = ipc::client_sid(&pipe).expect("client sid");
        let (read, mut write) = tokio::io::split(pipe);
        let mut reader = BufReader::new(read);
        while let Ok(Some(req)) = read_message::<_, Request>(&mut reader).await {
            let resp = javal_env_helper::handle(req, &owner, &server_hosts);
            write_message(&mut write, &resp).await.expect("reply");
        }
        owner
    });

    let (mut client, pipe_owner) = ipc::connect_restricted(&endpoint)
        .await
        .expect("connect with read + write-data only");
    // Created by this process: owned by us, or by Administrators when elevated.
    assert!(
        pipe_owner == me || pipe_owner == "S-1-5-32-544",
        "unexpected owner {pipe_owner}"
    );
    assert_ne!(pipe_owner, ipc::LOCAL_SYSTEM_SID);

    let set: HostNames = client
        .call_as(
            method::HELPER_SET_HOSTS,
            serde_json::json!({ "names": ["app.test"] }),
        )
        .await
        .expect("set");
    assert_eq!(set.names, vec!["app.test"]);
    let refused = client
        .call_as::<HostNames>(
            method::HELPER_SET_HOSTS,
            serde_json::json!({ "names": ["evil.com"] }),
        )
        .await;
    assert!(matches!(refused, Err(IpcError::Rpc(_))), "{refused:?}");
    drop(client);

    assert_eq!(server.await.expect("server"), me, "SID comes from the pipe");
    let text = std::fs::read_to_string(&hosts).expect("read hosts");
    assert!(text.contains(&format!("# BEGIN javal-env {me}")), "{text}");
    assert!(text.contains("127.0.0.1 app.test"), "{text}");
    assert!(!text.contains("evil.com"));
}
