//! New sites from a template, over the real IPC transport.

use std::path::Path;

use javal_env_core::ipc::{Endpoint, Listener, connect};
use javal_env_core::paths::Paths;
use javal_env_core::rpc::{SiteInfo, SiteTemplatesResult, SitesResult, method};
use javal_env_daemon::{State, serve};
use serde_json::{Value, json};

fn test_endpoint(dir: &Path) -> Endpoint {
    #[cfg(unix)]
    return Endpoint::new(dir.join("d.sock").to_string_lossy().into_owned());
    #[cfg(windows)]
    {
        let _ = dir;
        Endpoint::new(format!(
            r"\\.\pipe\javal-env-templates-test-{}",
            std::process::id()
        ))
    }
}

#[tokio::test]
async fn a_new_project_becomes_a_site() {
    let tmp = tempfile::tempdir().expect("tmp");
    let root = tmp.path();
    let paths = Paths::under(root.join("home"));
    let php = paths.versions_dir().join("php").join("8.4.1");
    std::fs::create_dir_all(&php).expect("php");
    std::fs::create_dir_all(paths.config_dir()).expect("config");
    // Without the proxy nothing of this test listens on ports 80 and 443.
    std::fs::write(paths.config_file(), "[services]\nfront_proxy = false\n").expect("config");

    let endpoint = test_endpoint(root);
    let listener = Listener::bind(&endpoint).await.expect("bind");
    let state = State::new(endpoint.to_string(), paths, None);
    let server = tokio::spawn(serve(listener, state));
    let mut c = connect(&endpoint).await.expect("connect");

    let r: SiteTemplatesResult = c
        .call_as(method::SITES_TEMPLATES, Value::Null)
        .await
        .expect("templates");
    let missing = |id: &str| {
        let t = r.templates.iter().find(|t| t.id == id).expect("template");
        t.missing.clone()
    };
    assert!(missing("php").is_empty());
    assert_eq!(missing("laravel"), ["composer"]);
    assert_eq!(missing("wordpress"), ["mariadb"]);

    let folder = root.join("www").join("shop");
    let new = |name: &str, template: &str| json!({ "name": name, "template": template, "folder": folder.display().to_string() });
    for (params, why) in [
        (new("shop", "laravel"), "needs composer"),
        (new("shop", "nope"), "no template"),
        (new("../shop", "php"), "invalid site name"),
        (
            json!({ "name": "shop", "template": "php", "folder": "shop" }),
            "not a full path",
        ),
        (
            json!({ "name": "shop", "template": "php", "folder": folder.display().to_string(), "php": "7.4" }),
            "not installed",
        ),
    ] {
        let e = c.call(method::SITES_CREATE, params).await.expect_err(why);
        assert!(e.to_string().contains(why), "{e}");
        assert!(!folder.exists(), "{why}: left a folder behind");
    }

    let s: SiteInfo = c
        .call_as(method::SITES_CREATE, new("shop", "php"))
        .await
        .expect("created");
    assert_eq!(s.php.as_deref(), Some("8.4"));
    assert_eq!(Path::new(&s.root), folder.join("public"));
    assert!(folder.join("public").join("index.php").is_file());

    // Neither a folder with files nor a site is ever replaced.
    let e = c
        .call(method::SITES_CREATE, new("other", "php"))
        .await
        .expect_err("folder in use");
    assert!(e.to_string().contains("not empty"), "{e}");
    let free = root.join("www").join("free").display().to_string();
    let e = c
        .call(
            method::SITES_CREATE,
            json!({ "name": "shop", "template": "php", "folder": free }),
        )
        .await
        .expect_err("name in use");
    assert!(e.to_string().contains("already a site"), "{e}");
    assert!(folder.join("public").join("index.php").is_file());
    let list: SitesResult = c
        .call_as(method::SITES_LIST, Value::Null)
        .await
        .expect("list");
    assert_eq!(list.sites.len(), 1);

    c.call(method::SHUTDOWN, Value::Null)
        .await
        .expect("shutdown");
    server.await.expect("join").expect("serve");
}
