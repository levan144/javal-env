//! The sandbox with real plugin code, compiled from `tests/guest`.

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use javal_env_core::module::CodeHook;
use javal_env_core::plugin::SettingValue;
use javal_env_wasm::{Call, CodeError, GeneratedFile, Level, MAX_LOG_LINES, PluginCode, deadline};

fn guest() -> &'static [u8] {
    static WASM: OnceLock<Vec<u8>> = OnceLock::new();
    WASM.get_or_init(|| common::build_guest(env!("CARGO_TARGET_TMPDIR"), ""))
}

fn cache() -> &'static Path {
    static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
    DIR.get_or_init(|| tempfile::tempdir().expect("tempdir"))
        .path()
}

fn code() -> PluginCode {
    PluginCode::load(guest(), cache()).expect("load the test plugin")
}

fn text(key: &str, value: &str) -> (String, SettingValue) {
    (key.to_owned(), SettingValue::Str(value.to_owned()))
}

fn render(mode: &str) -> Call<Vec<GeneratedFile>> {
    code().render_files("web", &[text("mode", mode)], deadline())
}

fn failure(mode: &str) -> String {
    match render(mode).result {
        Err(CodeError::Failed(m)) => m,
        other => panic!("{mode}: expected a failure, got {other:?}"),
    }
}

#[test]
fn settings_go_in_and_files_come_out() {
    let user = BTreeMap::from([
        ("name".to_owned(), SettingValue::Str("ana".to_owned())),
        ("quota".to_owned(), SettingValue::Int(-5)),
        ("write".to_owned(), SettingValue::Bool(true)),
    ]);
    let settings = [
        text("mode", ""),
        ("port".to_owned(), SettingValue::Int(2121)),
        ("tls".to_owned(), SettingValue::Bool(false)),
        ("users".to_owned(), SettingValue::List(vec![user])),
    ];
    let call = code().render_files("web", &settings, deadline());
    let files = call.result.expect("render");
    assert_eq!(files[0].path, "{state}/conf/main.conf");
    assert_eq!(files[0].content, "root {state}/www\nfor web\n");
    assert_eq!(
        files[1].content,
        "port=2121\ntls=false\nname=ana quota=-5 write=true \n"
    );
    assert_eq!(call.log.len(), 1);
    assert_eq!(call.log[0].level, Level::Info);
    assert_eq!(call.log[0].text, "rendering for web");
}

#[test]
fn settings_are_accepted_or_refused() {
    let code = code();
    assert_eq!(
        code.validate_settings(&[text("mode", "")], deadline())
            .result,
        Ok(())
    );
    assert_eq!(
        code.validate_settings(&[text("mode", "invalid")], deadline())
            .result,
        Err(CodeError::Refused("mode cannot be `invalid`".to_owned()))
    );
    assert_eq!(
        render("refuse").result,
        Err(CodeError::Refused("no users yet: add one".to_owned()))
    );
}

#[test]
fn nothing_of_this_computer_is_in_reach() {
    let files = render("probe").result.expect("probe");
    assert_eq!(files[0].content.lines().count(), 9);
    for line in files[0].content.lines() {
        assert!(line.ends_with(": no"), "reached: {line}");
    }
}

#[test]
fn endless_work_and_endless_waits_are_stopped() {
    // Compiled first: only running counts.
    let code = code();
    for mode in ["loop", "sleep"] {
        let started = Instant::now();
        let call = code.render_files("web", &[text("mode", mode)], deadline());
        assert_eq!(
            call.result,
            Err(CodeError::Failed(
                "it took longer than 5 seconds".to_owned()
            )),
            "{mode}"
        );
        let took = started.elapsed();
        assert!(took < Duration::from_secs(15), "{mode} took {took:?}");
    }
}

#[test]
fn calls_can_share_a_deadline() {
    let code = code();
    let started = Instant::now();
    let soon = started + Duration::from_millis(500);
    for _ in 0..4 {
        let call = code.render_files("web", &[text("mode", "loop")], soon);
        assert!(call.result.is_err());
    }
    let took = started.elapsed();
    assert!(took < Duration::from_secs(4), "took {took:?}");
}

#[test]
fn crashes_say_why() {
    assert!(failure("memory").contains("more than 64 MiB of memory"));
    let m = failure("panic");
    assert!(m.contains("the users file is broken"), "{m}");
    assert!(!m.contains('\n'));
}

#[test]
fn output_and_log_are_capped() {
    assert!(failure("many").contains("201 files"));
    assert!(failure("large").contains("more than 4 MiB"));
    let call = render("chatty");
    call.result.expect("a chatty plugin still works");
    assert_eq!(call.log.len(), MAX_LOG_LINES + 1);
    assert_eq!(
        call.log.last().expect("line").text,
        format!("{} more log lines were dropped", 1001 - MAX_LOG_LINES)
    );
}

#[test]
fn hooks_must_be_exported() {
    let wasm = common::build_guest(env!("CARGO_TARGET_TMPDIR"), "render-only");
    let code = PluginCode::load(&wasm, cache()).expect("load");
    code.check_hook(CodeHook::RenderFiles).expect("has render");
    let e = code
        .check_hook(CodeHook::ValidateSettings)
        .expect_err("no validate");
    assert!(e.to_string().contains("`validate-settings`"), "{e}");
}

#[test]
fn other_wasm_is_refused() {
    let dir = cache();
    let load = |wasm: &[u8]| {
        PluginCode::load(wasm, dir)
            .expect_err("refused")
            .to_string()
    };
    assert!(load(b"not wasm").starts_with("plugin.wasm: not a WebAssembly component"));
    // A core module, not a component.
    assert!(load(b"\0asm\x01\0\0\0").starts_with("plugin.wasm: not a WebAssembly component"));
    let wants_more = br#"(component (import "acme:host/shell" (instance (export "run" (func)))))"#;
    let wants_more = wat_component(wants_more);
    let e = load(&wants_more);
    assert!(e.contains("asks for something plugins do not get"), "{e}");
    assert!(e.contains("acme:host/shell"), "{e}");
}

fn wat_component(text: &[u8]) -> Vec<u8> {
    wat::parse_bytes(text).expect("wat").into_owned()
}

#[test]
fn compiled_code_is_cached() {
    let dir = tempfile::tempdir().expect("tempdir");
    let files = |d: &Path| -> usize {
        fn count(d: &Path) -> usize {
            std::fs::read_dir(d)
                .expect("read")
                .map(|e| e.expect("entry").path())
                .map(|p| if p.is_dir() { count(&p) } else { 1 })
                .sum()
        }
        count(d)
    };
    PluginCode::load(guest(), dir.path()).expect("first load");
    assert!(files(dir.path()) > 0, "nothing was cached");
    let started = Instant::now();
    PluginCode::load(guest(), dir.path()).expect("second load");
    eprintln!("cached load took {:?}", started.elapsed());
}
