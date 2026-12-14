//! Find the executable that a tool name should run for a folder.
//!
//! Used by the shims (`php.exe` in the shims folder) and by
//! `javal-env which`. Order: the nearest project request, otherwise the
//! highest installed version.

use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::paths::Paths;
use crate::project::{ProjectError, resolve_tool};
use crate::version::{VersionRequest, best_match, installed_versions};

#[derive(Debug, Error)]
pub enum ResolveError {
    #[error(transparent)]
    Project(#[from] ProjectError),
    #[error("{tool} {request} is requested by {file} but is not installed")]
    NotInstalled {
        tool: String,
        request: String,
        file: String,
    },
    #[error("no version of {0} is installed")]
    NoneInstalled(String),
    #[error("invalid version `{request}` for {tool} in {file}")]
    BadRequest {
        tool: String,
        request: String,
        file: String,
    },
    #[error("{tool} {version} is installed but has no executable named {binary}")]
    MissingExecutable {
        tool: String,
        version: String,
        binary: String,
    },
    #[error("tool name `{0}` is not allowed")]
    BadToolName(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// The result of a lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub tool: String,
    pub version: String,
    pub executable: PathBuf,
    /// File that requested the version; `None` when the default was used.
    pub requested_by: Option<PathBuf>,
}

/// Resolve `tool` for commands run in `cwd`; the executable has the tool's name.
pub fn resolve_executable(paths: &Paths, cwd: &Path, tool: &str) -> Result<Resolved, ResolveError> {
    resolve_binary(paths, cwd, tool, tool)
}

/// Resolve `binary` (for example `mysqld`) from the version of `tool`
/// (`mysql`) that `cwd` asks for.
pub fn resolve_binary(
    paths: &Paths,
    cwd: &Path,
    tool: &str,
    binary: &str,
) -> Result<Resolved, ResolveError> {
    for name in [tool, binary] {
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(ResolveError::BadToolName(name.to_owned()));
        }
    }
    let versions_dir = paths.versions_dir();
    let installed = installed_versions(&versions_dir, tool)?;
    let requested = resolve_tool(cwd, tool)?;

    let (request, source) = match &requested {
        Some(r) => {
            let parsed =
                VersionRequest::parse(&r.version).ok_or_else(|| ResolveError::BadRequest {
                    tool: tool.to_owned(),
                    request: r.version.clone(),
                    file: r.source.display().to_string(),
                })?;
            (parsed, Some(r.source.clone()))
        }
        None => (VersionRequest::Latest, None),
    };

    let version =
        best_match(&request, installed.iter().map(String::as_str)).ok_or_else(
            || match &requested {
                Some(r) => ResolveError::NotInstalled {
                    tool: tool.to_owned(),
                    request: r.version.clone(),
                    file: r.source.display().to_string(),
                },
                None => ResolveError::NoneInstalled(tool.to_owned()),
            },
        )?;
    let version = version.to_string();
    let root = versions_dir.join(tool).join(&version);
    let executable = executable_candidates(&root, binary)
        .into_iter()
        .find(|p| p.is_file())
        .ok_or_else(|| ResolveError::MissingExecutable {
            tool: tool.to_owned(),
            version: version.clone(),
            binary: binary.to_owned(),
        })?;
    Ok(Resolved {
        tool: tool.to_owned(),
        version,
        executable,
        requested_by: source,
    })
}

/// The executable `name` inside a version folder (`<root>/<name>` or
/// `<root>/bin/<name>`, with `.exe` on Windows).
pub fn find_executable(root: &Path, name: &str) -> Option<PathBuf> {
    executable_candidates(root, name)
        .into_iter()
        .find(|p| p.is_file())
}

/// The program `name` inside a version folder, found the way `launcher`
/// says: scripts are `<name>.cmd`/`<name>.bat` on Windows and `<name>.sh`
/// or `<name>` elsewhere, in the folder or its `bin`.
pub fn find_program(root: &Path, name: &str, launcher: crate::module::Launcher) -> Option<PathBuf> {
    if launcher == crate::module::Launcher::Exe {
        return find_executable(root, name);
    }
    let files: Vec<String> = if cfg!(windows) {
        vec![format!("{name}.cmd"), format!("{name}.bat")]
    } else {
        vec![format!("{name}.sh"), name.to_owned()]
    };
    [root.to_path_buf(), root.join("bin")]
        .iter()
        .flat_map(|dir| files.iter().map(move |f| dir.join(f)))
        .find(|p| p.is_file())
}

fn executable_candidates(root: &Path, tool: &str) -> Vec<PathBuf> {
    let file = format!("{tool}{}", std::env::consts::EXE_SUFFIX);
    vec![root.join(&file), root.join("bin").join(&file)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn install(paths: &Paths, tool: &str, version: &str, in_bin: bool) -> PathBuf {
        let mut dir = paths.versions_dir().join(tool).join(version);
        if in_bin {
            dir = dir.join("bin");
        }
        fs::create_dir_all(&dir).expect("mkdir");
        let exe = dir.join(format!("{tool}{}", std::env::consts::EXE_SUFFIX));
        fs::write(&exe, b"").expect("write");
        exe
    }

    #[test]
    fn binary_comes_from_the_tools_version() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(tmp.path().join("home"));
        let bin = paths.versions_dir().join("mysql").join("8.4.3").join("bin");
        fs::create_dir_all(&bin).expect("mkdir");
        let exe = bin.join(format!("mysqld{}", std::env::consts::EXE_SUFFIX));
        fs::write(&exe, b"").expect("write");
        let got = resolve_binary(&paths, tmp.path(), "mysql", "mysqld").expect("resolve");
        assert_eq!(got.executable, exe);
        assert!(matches!(
            resolve_binary(&paths, tmp.path(), "mysql", "mysqldump"),
            Err(ResolveError::MissingExecutable { .. })
        ));
        assert!(matches!(
            resolve_binary(&paths, tmp.path(), "mysql", "../x"),
            Err(ResolveError::BadToolName(_))
        ));
    }

    #[test]
    fn uses_project_request_then_latest() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(tmp.path().join("home"));
        install(&paths, "php", "8.2.27", false);
        let want = install(&paths, "php", "8.3.14", false);
        install(&paths, "php", "8.4.1", false);
        let project = tmp.path().join("site");
        fs::create_dir_all(&project).expect("mkdir");
        fs::write(project.join("javal-env.toml"), "[tools]\nphp = \"8.3\"\n").expect("write");

        let got = resolve_executable(&paths, &project, "php").expect("resolve");
        assert_eq!(got.version, "8.3.14");
        assert_eq!(got.executable, want);
        assert!(got.requested_by.is_some());

        let elsewhere = tmp.path().join("other");
        fs::create_dir_all(&elsewhere).expect("mkdir");
        let got = resolve_executable(&paths, &elsewhere, "php").expect("resolve");
        assert_eq!(got.version, "8.4.1");
        assert!(got.requested_by.is_none());
    }

    #[test]
    fn finds_executables_in_bin() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(tmp.path());
        let want = install(&paths, "mysql", "8.4.3", true);
        let got = resolve_executable(&paths, tmp.path(), "mysql").expect("resolve");
        assert_eq!(got.executable, want);
    }

    #[test]
    fn reports_missing_request() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(tmp.path().join("home"));
        install(&paths, "php", "8.2.27", false);
        fs::write(
            tmp.path().join("javal-env.toml"),
            "[tools]\nphp = \"8.3\"\n",
        )
        .expect("write");
        let err = resolve_executable(&paths, tmp.path(), "php").expect_err("missing");
        assert!(matches!(err, ResolveError::NotInstalled { .. }), "{err}");
    }

    #[test]
    fn rejects_path_like_tool_names() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(tmp.path());
        for bad in ["", "../php", "php.exe", "a/b"] {
            assert!(matches!(
                resolve_executable(&paths, tmp.path(), bad),
                Err(ResolveError::BadToolName(_))
            ));
        }
    }

    #[test]
    fn find_program_order() {
        use crate::module::Launcher;
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path();
        fs::create_dir_all(root.join("bin")).expect("mkdir");
        assert_eq!(find_program(root, "es", Launcher::Script), None);
        let (first, second) = if cfg!(windows) {
            ("es.cmd", "es.bat")
        } else {
            ("es.sh", "es")
        };
        fs::write(root.join("bin").join(first), "").expect("write");
        assert_eq!(
            find_program(root, "es", Launcher::Script),
            Some(root.join("bin").join(first))
        );
        fs::write(root.join(second), "").expect("write");
        assert_eq!(
            find_program(root, "es", Launcher::Script),
            Some(root.join(second)),
            "the version folder comes before bin"
        );
        fs::write(root.join(first), "").expect("write");
        assert_eq!(
            find_program(root, "es", Launcher::Script),
            Some(root.join(first))
        );
        let exe = format!("tool{}", std::env::consts::EXE_SUFFIX);
        fs::write(root.join("bin").join(&exe), "").expect("write");
        assert_eq!(
            find_program(root, "tool", Launcher::Exe),
            find_executable(root, "tool")
        );
        assert!(find_program(root, "tool", Launcher::Exe).is_some());
    }
}
