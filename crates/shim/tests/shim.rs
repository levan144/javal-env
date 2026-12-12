//! Runs the built shim under other names against a fake install, the way
//! the daemon lays out the shims folder.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const EXE: &str = std::env::consts::EXE_SUFFIX;

/// A real program to stand in for an installed binary.
fn fake_binary(dest: &Path) {
    fs::create_dir_all(dest.parent().expect("parent")).expect("mkdir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::write(
            dest,
            "#!/bin/sh\necho \"ran $(basename \"$0\") $*\"\nexit 3\n",
        )
        .expect("write");
        fs::set_permissions(dest, fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    #[cfg(windows)]
    {
        let root = std::env::var("SystemRoot").expect("SystemRoot");
        fs::copy(Path::new(&root).join("System32").join("hostname.exe"), dest).expect("copy");
    }
}

fn shim_as(home: &Path, name: &str) -> PathBuf {
    let dir = home.join("data").join("shims");
    fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join(format!("{name}{EXE}"));
    fs::copy(env!("CARGO_BIN_EXE_javal-env-shim"), &path).expect("copy shim");
    path
}

fn run(home: &Path, shim: &Path) -> std::process::Output {
    Command::new(shim)
        .arg("--version")
        .current_dir(home)
        .env("JAVAL_ENV_HOME", home)
        .output()
        .expect("run shim")
}

#[test]
fn module_binary_runs_from_its_tool_without_a_map() {
    let tmp = tempfile::tempdir().expect("tmp");
    let home = tmp.path();
    let versions = home.join("data").join("versions");
    fake_binary(
        &versions
            .join("mysql/8.4.3/bin")
            .join(format!("mysqld{EXE}")),
    );

    // No shims.json: the built-in modules say mysqld belongs to mysql.
    let out = run(home, &shim_as(home, "mysqld"));
    #[cfg(unix)]
    {
        assert_eq!(out.status.code(), Some(3), "{out:?}");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("ran mysqld --version"), "{text}");
    }
    #[cfg(windows)]
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn shim_map_names_the_tool() {
    let tmp = tempfile::tempdir().expect("tmp");
    let home = tmp.path();
    let versions = home.join("data").join("versions");
    fake_binary(
        &versions
            .join("mytool/2.0.0")
            .join(format!("mytool-cli{EXE}")),
    );
    let shim = shim_as(home, "mytool-cli");
    fs::write(
        home.join("data/shims/shims.json"),
        r#"{"mytool-cli":"mytool"}"#,
    )
    .expect("map");
    let out = run(home, &shim);
    #[cfg(unix)]
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    #[cfg(windows)]
    assert!(out.status.success(), "{out:?}");

    // Nothing installed for an unknown name: clear error, exit 127.
    let missing = shim_as(home, "nothing-here");
    let out = run(home, &missing);
    assert_eq!(out.status.code(), Some(127), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("nothing-here"));
}
