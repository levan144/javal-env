//! The official plugins shipped in `plugins/` pass the publisher lint and
//! render the files they promise.

use std::path::PathBuf;

use javal_env_core::plugin::{SettingValue, lint, permissions};
use javal_env_core::template::render;

fn plugins_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins")
}

fn official() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(plugins_dir())
        .expect("plugins folder")
        .map(|e| e.expect("entry").path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs
}

#[test]
fn every_official_plugin_lints() {
    let dirs = official();
    assert!(dirs.len() >= 3, "{dirs:?}");
    for dir in dirs {
        let name = dir
            .file_name()
            .expect("name")
            .to_string_lossy()
            .into_owned();
        let m = lint(&dir, true).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(m.id, format!("ge.javal.env.{name}"), "{name}");
        assert!(m.version.is_some(), "{name} has no version");
        assert!(dir.join("README.md").is_file(), "{name} has no README.md");
        // Official ids are refused anywhere but the official source.
        assert!(lint(&dir, false).is_err(), "{name} lints as third-party");
        let adds = permissions(&m);
        assert!(
            !adds.ports.is_empty() || !adds.binaries.is_empty(),
            "{name}"
        );
    }
}

#[test]
fn mailpit_inbox_is_a_web_page() {
    let m = lint(&plugins_dir().join("mailpit"), true).expect("lint");
    assert_eq!(m.web.len(), 1);
    assert_eq!(m.web[0].domain_of(&m), "mailpit.test");
    assert_eq!(m.web[0].port, 8025);
    assert_eq!(permissions(&m).web, vec!["mailpit.test".to_owned()]);
}

#[test]
fn garnet_config_is_json_with_settings_filled() {
    let dir = plugins_dir().join("garnet");
    let m = lint(&dir, true).expect("lint");
    let text = std::fs::read_to_string(dir.join("templates/garnet.conf")).expect("template");
    let mut values = m.values.clone();
    values.insert("password".into(), SettingValue::Str("a\"b\\c".into()));
    let out = render(&text, &m.settings, &values).expect("render");
    // Garnet's format allows /* */ comments; drop them and parse the rest.
    let json = out
        .lines()
        .filter(|l| !l.trim_start().starts_with("/*"))
        .collect::<Vec<_>>()
        .join("\n");
    let v: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert_eq!(v["Port"], 6379);
    assert_eq!(v["Address"], "127.0.0.1");
    assert_eq!(v["LogMemorySize"], "512m");
    assert_eq!(v["EnableAOF"], true);
    assert_eq!(v["AuthenticationMode"], "NoAuth");
    assert_eq!(v["Password"], "a\"b\\c");
}
