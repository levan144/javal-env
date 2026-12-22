//! `jve plugin new --code` makes a plugin whose code builds and does what the
//! template says, in the sandbox the daemon uses.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use javal_env_core::plugin::{SettingValue, lint};
use javal_env_wasm::{Access, Budget, CodeError, PluginCode, TIME_LIMIT};

fn jve(args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_jve"))
        .args(args)
        .output()
        .expect("run jve");
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).expect("text")
}

/// Build the code as its README says.
fn build(code: &Path) -> Vec<u8> {
    // The dependencies our own test plugin is locked to.
    let locked = Path::new(env!("CARGO_MANIFEST_DIR")).join("../wasm/tests/guest/Cargo.lock");
    let lock = fs::read_to_string(locked).expect("lock file");
    let lock = lock.replace(
        "name = \"test-plugin\"\nversion = \"0.0.0\"",
        "name = \"plugin-code\"\nversion = \"0.1.0\"",
    );
    fs::write(code.join("Cargo.lock"), lock).expect("write");
    let out = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .current_dir(code)
        .args(["build", "--release", "--target", "wasm32-wasip2"])
        // Kept between runs.
        .arg("--target-dir")
        .arg(Path::new(env!("CARGO_TARGET_TMPDIR")).join("new-plugin"))
        .env("RUSTFLAGS", "-D warnings")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .output()
        .expect("run cargo");
    assert!(
        out.status.success(),
        "building the new plugin failed; it needs `rustup target add wasm32-wasip2`:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let built = "new-plugin/wasm32-wasip2/release/plugin_code.wasm";
    fs::read(Path::new(env!("CARGO_TARGET_TMPDIR")).join(built)).expect("read plugin_code.wasm")
}

#[test]
fn a_new_plugin_with_code_builds_and_works() {
    let tmp = tempfile::tempdir().expect("tmp");
    let dir = tmp.path().join("box");
    let dir_text = dir.display().to_string();
    let said = jve(&[
        "plugin",
        "new",
        "com.acme.mail-box",
        "--code",
        "--dir",
        &dir_text,
    ]);
    assert!(said.contains("README.md"), "{said}");

    let plugin = dir.join("plugin");
    fs::write(plugin.join("plugin.wasm"), build(&dir.join("code"))).expect("write");
    jve(&["plugin", "lint", &plugin.display().to_string()]);
    let m = lint(&plugin, false).expect("lint");
    let code = PluginCode::load(
        &fs::read(plugin.join("plugin.wasm")).expect("read"),
        &tmp.path().join("cache"),
    )
    .expect("load");
    for h in &m.code.as_ref().expect("code").hooks {
        code.check_hook(*h).expect("hook");
    }

    let user = |name: &str| {
        BTreeMap::from([
            ("name".to_owned(), SettingValue::Str(name.to_owned())),
            ("password".to_owned(), SettingValue::Str("pw".to_owned())),
        ])
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("address").port();
    let settings = |names: &[&str]| {
        [
            ("port".to_owned(), SettingValue::Int(port.into())),
            (
                "users".to_owned(),
                SettingValue::List(names.iter().map(|n| user(n)).collect()),
            ),
        ]
    };
    let budget = || Budget::new(TIME_LIMIT);
    let good = settings(&["ann", "bob"]);
    assert_eq!(code.validate_settings(&good, budget()).result, Ok(()));
    assert_eq!(
        code.validate_settings(&settings(&["ann", "ann"]), budget())
            .result,
        Err(CodeError::Refused("user `ann` is listed twice".to_owned()))
    );
    let files = code.render_files("mail-box", &good, budget()).result;
    let files = files.expect("render");
    assert_eq!(files[0].path, "{state}/conf/users.conf");
    assert_eq!(files[0].content, "ann:pw\nbob:pw\n");

    let state = tmp.path().join("state");
    fs::create_dir(&state).expect("mkdir");
    let access = Access {
        state: Some(state.clone()),
        plugin: Some(plugin),
        ports: vec![port],
        ..Access::default()
    };
    let info = || {
        code.run_action("info", None, &[], &good, &access, budget())
            .result
            .expect("no crash")
    };
    assert_eq!(info(), Ok("There is no data yet.".to_owned()));
    // Twice: the second start finds the data of the first.
    for _ in 0..2 {
        let call = code.before_start("mail-box", &good, &access, budget());
        assert_eq!(call.result, Ok(()));
    }
    assert_eq!(info(), Ok("The data has format 1.".to_owned()));
    // Data it cannot read is left alone.
    let format = state.join("data/format");
    fs::write(&format, [0xff]).expect("write");
    let call = code.before_start("mail-box", &good, &access, budget());
    assert!(matches!(call.result, Err(CodeError::Refused(_))));
    assert_eq!(fs::read(&format).expect("read"), [0xff]);
    let health = || {
        code.check_health("mail-box", &good, &access, budget())
            .result
    };
    assert_eq!(health(), Ok(()));
    drop(listener);
    assert!(matches!(health(), Err(CodeError::Refused(_))));
    fs::create_dir(state.join("cache")).expect("mkdir");
    for _ in 0..2 {
        let call = code.after_stop("mail-box", &good, &access, budget());
        assert_eq!(call.result, Ok(()));
    }
    assert!(!state.join("cache").exists());
}
