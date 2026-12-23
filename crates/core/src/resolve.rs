//! Find the executable that a tool name should run for a folder.
//!
//! Used by the shims (`php.exe` in the shims folder) and by
//! `javal-env which`. Order: the nearest project request, otherwise the
//! highest installed version.

use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::module::{Catalog, ShimTarget, read_shim_map, shim_map_path};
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

/// What a command starts: a program of one tool, and the script it runs when
/// the command is one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    /// The version that holds the command; `executable` is the script when
    /// there is one.
    pub target: Resolved,
    /// The program that runs the script.
    pub runner: Option<Resolved>,
}

/// Resolve a command by the name of its shim, as the shims do.
pub fn resolve_command(paths: &Paths, cwd: &Path, name: &str) -> Result<Command, ResolveError> {
    // `mysqld` belongs to the `mysql` tool; the daemon writes this map when
    // it creates shims. Unlisted names are their own tool.
    let map = read_shim_map(&shim_map_path(paths));
    let target = |name: &str| match map.get(name) {
        Some(t) => t.clone(),
        // Map missing or damaged: fall back to the built-in modules.
        None => ShimTarget {
            tool: Catalog::builtin()
                .ok()
                .and_then(|c| c.tool_for_binary(name).map(str::to_owned))
                .unwrap_or_else(|| name.to_owned()),
            script: None,
        },
    };
    let ShimTarget { tool, script } = target(name);
    let Some(script) = script else {
        return Ok(Command {
            target: resolve_binary(paths, cwd, &tool, name)?,
            runner: None,
        });
    };
    let (root, target_version) = resolve_version(paths, cwd, &tool)?;
    let target = target_version.with(script.files.iter().map(|f| root.join(f)), name)?;
    let by = map.get(&script.run).map_or(&script.run, |t| &t.tool);
    let runner = if *by == tool {
        let files = executable_candidates(&root, &script.run);
        target.clone().with(files, &script.run)?
    } else {
        resolve_binary(paths, cwd, by, &script.run)?
    };
    Ok(Command {
        target,
        runner: Some(runner),
    })
}

fn check_name(name: &str) -> Result<(), ResolveError> {
    let ok = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    ok.then_some(())
        .ok_or_else(|| ResolveError::BadToolName(name.to_owned()))
}

/// Resolve `binary` (for example `mysqld`) from the version of `tool`
/// (`mysql`) that `cwd` asks for.
pub fn resolve_binary(
    paths: &Paths,
    cwd: &Path,
    tool: &str,
    binary: &str,
) -> Result<Resolved, ResolveError> {
    check_name(binary)?;
    let (root, version) = resolve_version(paths, cwd, tool)?;
    version.with(executable_candidates(&root, binary), binary)
}

impl Resolved {
    /// Take the first of `files` that exists as the executable.
    fn with(
        mut self,
        files: impl IntoIterator<Item = PathBuf>,
        binary: &str,
    ) -> Result<Self, ResolveError> {
        match files.into_iter().find(|p| p.is_file()) {
            Some(file) => {
                self.executable = file;
                Ok(self)
            }
            None => Err(ResolveError::MissingExecutable {
                tool: self.tool,
                version: self.version,
                binary: binary.to_owned(),
            }),
        }
    }
}

/// The version of `tool` that `cwd` asks for, still without an executable,
/// and its folder.
fn resolve_version(
    paths: &Paths,
    cwd: &Path,
    tool: &str,
) -> Result<(PathBuf, Resolved), ResolveError> {
    check_name(tool)?;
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
    let resolved = Resolved {
        tool: tool.to_owned(),
        version,
        executable: PathBuf::new(),
        requested_by: source,
    };
    Ok((root, resolved))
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
    fn scripts_run_with_their_own_or_the_folders_version() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let paths = Paths::under(tmp.path().join("home"));
        let node = install(&paths, "node", "22.1.0", false);
        install(&paths, "node", "24.0.0", false);
        let php = install(&paths, "php", "8.3.14", false);
        install(&paths, "php", "8.4.1", false);
        let file = |rel: &str| {
            let path = paths.versions_dir().join(rel);
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            fs::write(&path, b"").expect("write");
            path
        };
        let npm = file("node/22.1.0/lib/npm/cli.js");
        let phar = file("composer/2.8.0/composer.phar");
        fs::create_dir_all(paths.shims_dir()).expect("mkdir");
        let map = r#"{
            "node": {"tool": "node"},
            "npm": {"tool": "node", "script": {"run": "node", "files": ["npm/cli.js", "lib/npm/cli.js"]}},
            "composer": {"tool": "composer", "script": {"run": "php", "files": ["composer.phar"]}}
        }"#;
        fs::write(shim_map_path(&paths), map).expect("write");
        let project = tmp.path().join("site");
        fs::create_dir_all(&project).expect("mkdir");
        fs::write(
            project.join("javal-env.toml"),
            "[tools]\nphp = \"8.3\"\nnode = \"22\"\n",
        )
        .expect("write");

        let c = resolve_command(&paths, &project, "npm").expect("npm");
        assert_eq!(c.target.executable, npm);
        assert_eq!(c.runner.expect("node").executable, node);
        let c = resolve_command(&paths, &project, "composer").expect("composer");
        assert_eq!(c.target.executable, phar);
        assert_eq!(c.runner.expect("php").executable, php);
        let c = resolve_command(&paths, &project, "node").expect("node");
        assert_eq!((c.target.executable, c.runner), (node, None));
        // 24.0.0 came without npm here.
        let e = resolve_command(&paths, tmp.path(), "npm").expect_err("none");
        assert!(e.to_string().contains("no executable named npm"), "{e}");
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
