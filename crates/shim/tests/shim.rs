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
        // cmd.exe under another name still runs `/c exit 3`.
        fs::copy(Path::new(&root).join("System32").join("cmd.exe"), dest).expect("copy");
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
    // Both stand-ins exit with code 3, which proves the real binary ran and
    // its exit code came back through the shim.
    output(
        Command::new(shim)
            .args(["/c", "exit", "3"])
            .current_dir(home)
            .env("JAVAL_ENV_HOME", home),
    )
}

fn output(cmd: &mut Command) -> std::process::Output {
    // On Linux, a file just written by this process can be briefly held open
    // by a child forked from another test thread, so exec fails with "text
    // file busy". Retry a few times instead of failing the test.
    let mut tries = 0;
    loop {
        match cmd.output() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 20 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            other => return other.expect("run shim"),
        }
    }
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
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    #[cfg(unix)]
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("ran mysqld"),
        "{out:?}"
    );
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
        r#"{"mytool-cli":{"tool":"mytool"}}"#,
    )
    .expect("map");
    let out = run(home, &shim);
    assert_eq!(out.status.code(), Some(3), "{out:?}");

    // Nothing installed for an unknown name: clear error, exit 127.
    let missing = shim_as(home, "nothing-here");
    let out = run(home, &missing);
    assert_eq!(out.status.code(), Some(127), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("nothing-here"));
}

/// `npm` is a script: the shim starts `node` with it as the first argument.
#[test]
fn a_script_runs_through_its_program() {
    let tmp = tempfile::tempdir().expect("tmp");
    let home = tmp.path();
    let version = home.join("data/versions/node/24.0.0");
    fake_binary(&version.join(format!("node{EXE}")));
    let shim = shim_as(home, "npm");
    // cmd.exe stands in for node on Windows and reads `/c` anywhere.
    fs::write(version.join("npm-cli.js"), "").expect("script");
    fs::write(
        home.join("data/shims/shims.json"),
        r#"{"node":{"tool":"node"},"npm":{"tool":"node","script":{"run":"node","files":["npm-cli.js"]}}}"#,
    )
    .expect("map");
    let out = run(home, &shim);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    #[cfg(unix)]
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!(
            "ran node {} /c exit 3",
            version.join("npm-cli.js").display()
        )
    );
}

/// `php` on the command line gets the settings of its sites, unless the
/// user points PHP somewhere else.
#[cfg(unix)]
#[test]
fn php_gets_the_ini_of_its_version() {
    let tmp = tempfile::tempdir().expect("tmp");
    let home = tmp.path();
    let php = home.join("data/versions/php/8.4.2/php");
    fake_binary(&php);
    fs::write(
        &php,
        "#!/bin/sh\necho \"$PHPRC|$PHP_INI_SCAN_DIR|$JAVAL_ENV_PHP_DIR\"\n",
    )
    .expect("php");
    let shim = shim_as(home, "php");
    let said = |phprc: Option<&Path>| {
        let mut cmd = Command::new(&shim);
        cmd.current_dir(home)
            .env("JAVAL_ENV_HOME", home)
            .env_remove("PHPRC")
            .env_remove("PHP_INI_SCAN_DIR");
        if let Some(dir) = phprc {
            cmd.env("PHPRC", dir);
        }
        let out = output(&mut cmd);
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    assert_eq!(said(None), "||", "the daemon wrote no php.ini yet");

    let services = home.join("data/services");
    let dir = services.join("php-8.4");
    fs::create_dir_all(&dir).expect("mkdir");
    fs::write(dir.join("php.ini"), "").expect("ini");
    let ours = format!(
        "{0}|{0}/conf.d|{1}",
        dir.display(),
        php.parent().expect("folder").display()
    );
    assert_eq!(said(None), ours);
    assert_eq!(
        said(Some(&services.join("php-8.3"))),
        ours,
        "started by a script of another version"
    );
    assert_eq!(said(Some(Path::new("/etc/php"))), "/etc/php||");
}
