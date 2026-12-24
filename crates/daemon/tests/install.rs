//! Installs from a local `file://` registry signed with a test key, driven
//! over the real IPC transport.

use std::io::Write;
use std::path::Path;

use ed25519_dalek::SigningKey;
use javal_env_core::ipc::{Endpoint, Listener, connect};
use javal_env_core::paths::Paths;
use javal_env_core::registry::{current_platform, sign};
use javal_env_core::rpc::{
    AvailableResult, InstallResult, InstalledResult, ModulesResult, NewestResult, code, method,
};
use javal_env_daemon::installer::{INSTALL_RECORD, sweep_tmp};
use javal_env_daemon::{State, serve, update};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn test_endpoint(dir: &Path) -> Endpoint {
    #[cfg(unix)]
    {
        Endpoint::new(dir.join("d.sock").to_string_lossy().into_owned())
    }
    #[cfg(windows)]
    {
        // Tests run in parallel and the clock can read the same for two of
        // them, so a counter keeps every pipe name in this process unique.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let _ = dir;
        Endpoint::new(format!(
            r"\\.\pipe\javal-env-install-test-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ))
    }
}

fn file_url(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}/")
    } else {
        format!("file:///{s}/")
    }
}

fn make_zip(path: &Path, files: &[(&str, &[u8])]) -> (String, u64) {
    let file = std::fs::File::create(path).expect("create zip");
    let mut w = zip::ZipWriter::new(file);
    for (name, data) in files {
        w.start_file(*name, zip::write::SimpleFileOptions::default())
            .expect("start");
        w.write_all(data).expect("write");
    }
    w.finish().expect("finish");
    let bytes = std::fs::read(path).expect("read zip");
    (hex::encode(Sha256::digest(&bytes)), bytes.len() as u64)
}

const SETUP: &[u8] = b"an installer";

/// Write `index.json` and its signature into `dir`.
fn publish(dir: &Path, key: &SigningKey, index: &Value) {
    let bytes = serde_json::to_vec_pretty(index).expect("json");
    std::fs::write(dir.join("index.json"), &bytes).expect("index");
    let sig = serde_json::to_vec(&sign(&bytes, key, None)).expect("sig");
    std::fs::write(dir.join("index.json.sig"), sig).expect("sig file");
}

fn index(serial: u64, entries: Value) -> Value {
    json!({
        "schema": 1, "serial": serial, "expires": 4_000_000_000u64, "tools": entries,
        "app": {
            "version": "999.0", "url": "https://env.javal.ge",
            "platforms": { &current_platform(): {
                "url": "setup.exe", "sha256": hex::encode(Sha256::digest(SETUP)),
                "size": SETUP.len(), "format": "file",
            } },
        },
    })
}

#[tokio::test]
async fn install_list_remove_and_guards() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let reg = root.join("registry");
    std::fs::create_dir_all(reg.join("php")).expect("mkdir");
    let platform = current_platform();
    let key = SigningKey::from_bytes(&[7; 32]);

    let (sha_a, size_a) = make_zip(
        &reg.join("php/php-8.3.14.zip"),
        &[
            ("php-8.3.14/php.txt", b"php 8.3.14"),
            ("php-8.3.14/ext/x.dll", b"ext"),
        ],
    );
    let (sha_b, size_b) = make_zip(&reg.join("php/php-8.3.9.zip"), &[("php.txt", b"php 8.3.9")]);
    std::fs::write(reg.join("php/tool.phar"), b"<?php").expect("phar");
    let sha_file = hex::encode(Sha256::digest(b"<?php"));
    let (_, size_bad) = make_zip(&reg.join("bad.zip"), &[("x.txt", b"x")]);
    publish(
        &reg,
        &key,
        &index(
            5,
            json!({
                "php": { "versions": [
                    { "version": "8.3.14", "platforms": { &platform: { "url": "php/php-8.3.14.zip", "sha256": sha_a, "size": size_a } } },
                    { "version": "8.3.9", "platforms": { &platform: { "url": "php/php-8.3.9.zip", "sha256": sha_b, "size": size_b } } },
                    { "version": "8.2.0", "platforms": { &platform: { "url": "bad.zip", "sha256": "0".repeat(64), "size": size_bad } } },
                    { "version": "8.1.0", "platforms": { "any": { "url": "gone/tool.phar", "mirrors": ["bad.zip", "php/tool.phar"], "sha256": sha_file, "size": 5, "format": "file" } } },
                    { "version": "8.0.0", "platforms": { "any": { "url": "x.tar.xz", "sha256": sha_file, "size": 5, "format": "tar.xz" } } }
                ]},
                "mysql": { "versions": [
                    { "version": "8.4.3", "platforms": { &platform: { "url": "php/php-8.3.9.zip", "sha256": sha_b, "size": size_b } } }
                ]}
            }),
        ),
    );

    let paths = Paths::under(root.join("home"));
    std::fs::create_dir_all(paths.config_dir()).expect("config dir");
    std::fs::write(
        paths.config_file(),
        format!(
            "[registry]\nurl = \"{}\"\ntrusted_keys = [\"{}\"]\n",
            file_url(&reg),
            hex::encode(key.verifying_key().as_bytes())
        ),
    )
    .expect("config");

    let endpoint = test_endpoint(root);
    let listener = Listener::bind(&endpoint).await.expect("bind");
    let state = State::new(endpoint.to_string(), paths.clone(), None);
    let server = tokio::spawn(serve(listener, state));
    let mut c = connect(&endpoint).await.expect("connect");

    // Available versions come from the verified index, highest first.
    let avail: AvailableResult = c
        .call_as(method::VERSIONS_AVAILABLE, json!({ "tool": "php" }))
        .await
        .expect("available");
    assert_eq!(avail.serial, 5);
    assert_eq!(avail.tools.len(), 1);
    assert_eq!(
        avail.tools[0].versions,
        vec!["8.3.14", "8.3.9", "8.2.0", "8.1.0", "8.0.0"]
    );

    // The list names the newest Javal Env. A list that cannot be read now
    // only matters to someone who asks for a fresh answer.
    let sig = reg.join("index.json.sig");
    let kept = std::fs::read(&sig).expect("signature");
    for _ in 0..2 {
        let r: NewestResult = c
            .call_as(method::APP_NEWEST, Value::Null)
            .await
            .expect("newest");
        assert!(r.newer);
        assert_eq!(r.release.expect("release").version, "999.0");
        std::fs::write(&sig, "gone").expect("signature");
    }
    c.call(method::APP_NEWEST, json!({ "refresh": true }))
        .await
        .expect_err("the signature is gone");
    std::fs::write(&sig, kept).expect("signature");

    // Its installer is used only with the bytes the list names, and not at
    // all by a copy that no installer put there.
    std::fs::write(reg.join("setup.exe"), b"bad installer").expect("setup");
    update::fetch(&paths).expect_err("other bytes");
    std::fs::write(reg.join("setup.exe"), SETUP).expect("setup");
    let (release, setup) = update::fetch(&paths).expect("installer");
    assert_eq!(release.version, "999.0");
    assert_eq!(std::fs::read(&setup).expect("setup"), SETUP);
    let err = c
        .call(method::APP_UPDATE, Value::Null)
        .await
        .expect_err("a development build stays as it is");
    assert!(err.to_string().contains("https://env.javal.ge"), "{err}");
    sweep_tmp(&paths);
    assert!(!setup.exists());

    // A prefix installs the highest match; the root folder is stripped.
    let r: InstallResult = c
        .call_as(
            method::VERSIONS_INSTALL,
            json!({ "tool": "php", "version": "8.3" }),
        )
        .await
        .expect("install");
    assert!(r.downloaded);
    assert_eq!(r.installed.version, "8.3.14");
    let dir = paths.versions_dir().join("php").join("8.3.14");
    assert_eq!(
        std::fs::read(dir.join("php.txt")).expect("php.txt"),
        b"php 8.3.14"
    );
    assert!(dir.join("ext").join("x.dll").is_file());
    assert!(dir.join(INSTALL_RECORD).is_file());

    // Installing again is a no-op.
    let again: InstallResult = c
        .call_as(
            method::VERSIONS_INSTALL,
            json!({ "tool": "php", "version": "8.3.14" }),
        )
        .await
        .expect("install again");
    assert!(!again.downloaded);

    c.call_as::<InstallResult>(
        method::VERSIONS_INSTALL,
        json!({ "tool": "php", "version": "8.3.9" }),
    )
    .await
    .expect("install 8.3.9");
    let list: InstalledResult = c
        .call_as(method::VERSIONS_INSTALLED, Value::Null)
        .await
        .expect("installed");
    let names: Vec<_> = list.versions.iter().map(|v| v.version.as_str()).collect();
    assert_eq!(names, vec!["8.3.14", "8.3.9"]);

    // A single file is kept as it is, under its own name.
    c.call_as::<InstallResult>(
        method::VERSIONS_INSTALL,
        json!({ "tool": "php", "version": "8.1" }),
    )
    .await
    .expect("install a file");
    let file = paths.versions_dir().join("php/8.1.0/tool.phar");
    assert_eq!(std::fs::read(file).expect("phar"), b"<?php");
    c.call(
        method::VERSIONS_REMOVE,
        json!({ "tool": "php", "version": "8.1.0" }),
    )
    .await
    .expect("remove the file");

    // A format of the future spoils only its own entry.
    let err = c
        .call(
            method::VERSIONS_INSTALL,
            json!({ "tool": "php", "version": "8.0" }),
        )
        .await
        .expect_err("unknown format");
    assert!(err.to_string().contains("update Javal Env"), "{err}");

    // A hash mismatch fails and leaves nothing behind.
    let err = c
        .call(
            method::VERSIONS_INSTALL,
            json!({ "tool": "php", "version": "8.2" }),
        )
        .await
        .expect_err("hash mismatch");
    assert!(err.to_string().contains("SHA-256 mismatch"), "{err}");
    assert!(!paths.versions_dir().join("php").join("8.2.0").exists());
    let leftovers = std::fs::read_dir(paths.data_dir().join("tmp"))
        .expect("tmp dir")
        .count();
    assert_eq!(leftovers, 0, "staging folders must be cleaned up");

    // Installing a tool turns its module on. A failed install does not.
    c.call(
        method::VERSIONS_INSTALL,
        json!({ "tool": "mysql", "version": "1" }),
    )
    .await
    .expect_err("no such version");
    let mods: ModulesResult = c
        .call_as(method::MODULES_LIST, Value::Null)
        .await
        .expect("list");
    let mysql = mods.modules.iter().find(|m| m.tool == "mysql");
    assert!(!mysql.expect("mysql").enabled);
    for (downloaded, turned_on) in [(true, true), (false, false)] {
        let r: InstallResult = c
            .call_as(method::VERSIONS_INSTALL, json!({ "tool": "mysql" }))
            .await
            .expect("install mysql");
        assert_eq!((r.downloaded, r.turned_on), (downloaded, turned_on));
    }
    let mods: ModulesResult = c
        .call_as(method::MODULES_LIST, Value::Null)
        .await
        .expect("list");
    let mysql = mods.modules.iter().find(|m| m.tool == "mysql");
    let mysql = mysql.expect("mysql");
    assert!(mysql.enabled);
    assert_eq!(mysql.installed, vec!["8.4.3"]);
    let map = javal_env_core::module::read_shim_map(&javal_env_core::module::shim_map_path(&paths));
    assert_eq!(map.get("mysqld").map(|t| t.tool.as_str()), Some("mysql"));
    assert_eq!(map.get("php").map(|t| t.tool.as_str()), Some("php"));

    // Unknown version.
    let err = c
        .call(
            method::VERSIONS_INSTALL,
            json!({ "tool": "php", "version": "7" }),
        )
        .await
        .expect_err("not found");
    assert!(
        err.to_string().contains(&code::NOT_FOUND.to_string()),
        "{err}"
    );

    // Bad tool names never touch the file system.
    let err = c
        .call(
            method::VERSIONS_REMOVE,
            json!({ "tool": "..", "version": "1" }),
        )
        .await
        .expect_err("invalid");
    assert!(
        err.to_string().contains(&code::INVALID_PARAMS.to_string()),
        "{err}"
    );

    // Remove, then removing again reports not installed.
    c.call(
        method::VERSIONS_REMOVE,
        json!({ "tool": "php", "version": "8.3.9" }),
    )
    .await
    .expect("remove");
    assert!(!paths.versions_dir().join("php").join("8.3.9").exists());
    let err = c
        .call(
            method::VERSIONS_REMOVE,
            json!({ "tool": "php", "version": "8.3.9" }),
        )
        .await
        .expect_err("gone");
    assert!(
        err.to_string().contains(&code::NOT_FOUND.to_string()),
        "{err}"
    );

    // Rollback: an older index, even correctly signed, is refused.
    publish(&reg, &key, &index(4, json!({})));
    let err = c
        .call(method::VERSIONS_AVAILABLE, Value::Null)
        .await
        .expect_err("rollback");
    assert!(err.to_string().contains("older"), "{err}");

    // A key that is not trusted is refused.
    let other = SigningKey::from_bytes(&[9; 32]);
    publish(&reg, &other, &index(6, json!({})));
    let err = c
        .call(method::VERSIONS_AVAILABLE, Value::Null)
        .await
        .expect_err("untrusted");
    assert!(
        err.to_string().contains(&code::REGISTRY.to_string()),
        "{err}"
    );

    c.call(method::SHUTDOWN, Value::Null)
        .await
        .expect("shutdown");
    server.await.expect("join").expect("serve");
}
