//! Per-project tool versions.
//!
//! A project pins versions in `javal-env.toml`:
//!
//! ```toml
//! [tools]
//! php = "8.3"
//! node = "22"
//! ```
//!
//! For compatibility, `.tool-versions`, `.php-version`, `.nvmrc` and
//! `.node-version` are read as well. The nearest folder that names the tool
//! wins; inside one folder `javal-env.toml` wins over the other files.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// File name of the project file.
pub const PROJECT_FILE: &str = "javal-env.toml";

#[derive(Debug, Error)]
pub enum ProjectError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("invalid {path}: {source}")]
    Parse {
        path: PathBuf,
        source: Box<toml::de::Error>,
    },
}

/// Contents of `javal-env.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectFile {
    /// Tool name to requested version, e.g. `php = "8.3"`.
    #[serde(default)]
    pub tools: BTreeMap<String, String>,
}

impl ProjectFile {
    pub fn load(path: &Path) -> Result<Self, ProjectError> {
        let text = fs::read_to_string(path).map_err(|source| ProjectError::Read {
            path: path.to_owned(),
            source,
        })?;
        crate::format::from_toml(&text).map_err(|source| ProjectError::Parse {
            path: path.to_owned(),
            source: Box::new(source),
        })
    }
}

/// A version request and the file it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRequest {
    pub version: String,
    pub source: PathBuf,
}

/// Find the version of `tool` requested for `start` or any parent folder.
pub fn resolve_tool(start: &Path, tool: &str) -> Result<Option<ToolRequest>, ProjectError> {
    for dir in start.ancestors() {
        if let Some(found) = lookup_in_dir(dir, tool)? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

fn lookup_in_dir(dir: &Path, tool: &str) -> Result<Option<ToolRequest>, ProjectError> {
    let project = dir.join(PROJECT_FILE);
    if project.is_file()
        && let Some(v) = ProjectFile::load(&project)?.tools.get(tool)
    {
        return Ok(Some(ToolRequest {
            version: v.clone(),
            source: project,
        }));
    }

    let tool_versions = dir.join(".tool-versions");
    if tool_versions.is_file() {
        let text = read(&tool_versions)?;
        let hit = text.lines().find_map(|line| {
            let line = line.split('#').next().unwrap_or_default();
            let mut words = line.split_whitespace();
            let name = words.next()?;
            // asdf and mise call it `nodejs`.
            let ours = name == tool || (tool == "node" && name == "nodejs");
            ours.then(|| words.next()).flatten()
        });
        if let Some(v) = hit {
            return Ok(Some(ToolRequest {
                version: v.to_owned(),
                source: tool_versions,
            }));
        }
    }

    let single_files: &[&str] = match tool {
        "php" => &[".php-version"],
        "node" => &[".nvmrc", ".node-version"],
        _ => &[],
    };
    for name in single_files {
        let path = dir.join(name);
        if path.is_file() {
            let text = read(&path)?;
            let first = text
                .lines()
                .map(|l| l.split('#').next().unwrap_or_default().trim())
                .find(|l| !l.is_empty());
            if let Some(v) = first {
                // nvm's names for "a recent one".
                let recent = tool == "node" && matches!(v, "lts/*" | "node" | "stable");
                return Ok(Some(ToolRequest {
                    version: if recent { "latest" } else { v }.to_owned(),
                    source: path,
                }));
            }
        }
    }
    Ok(None)
}

fn read(path: &Path) -> Result<String, ProjectError> {
    fs::read_to_string(path).map_err(|source| ProjectError::Read {
        path: path.to_owned(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, text).expect("write");
    }

    #[test]
    fn nearest_folder_wins() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        write(&root.join(PROJECT_FILE), "[tools]\nphp = \"8.2\"\n");
        write(&root.join("app/javal-env.toml"), "[tools]\nphp = \"8.3\"\n");
        let deep = root.join("app/src/Http");
        fs::create_dir_all(&deep).expect("mkdir");

        let got = resolve_tool(&deep, "php").expect("resolve").expect("found");
        assert_eq!(got.version, "8.3");
        assert_eq!(got.source, root.join("app/javal-env.toml"));
    }

    #[test]
    fn falls_back_to_parent_when_tool_missing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        write(&root.join(PROJECT_FILE), "[tools]\nnode = \"22\"\n");
        write(&root.join("api/javal-env.toml"), "[tools]\nphp = \"8.3\"\n");

        let got = resolve_tool(&root.join("api"), "node")
            .expect("resolve")
            .expect("found");
        assert_eq!(got.version, "22");
    }

    #[test]
    fn reads_compat_files() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        write(
            &root.join(".tool-versions"),
            "# pinned\nnodejs 20\nphp 8.1.2 # legacy\n",
        );
        write(&root.join("web/.nvmrc"), "v22.4.0\n");

        let php = resolve_tool(&root.join("web"), "php")
            .expect("resolve")
            .expect("found");
        assert_eq!(php.version, "8.1.2");
        let node = resolve_tool(&root.join("web"), "node")
            .expect("resolve")
            .expect("found");
        assert_eq!(node.version, "v22.4.0");

        let node_in = |dir: &str| {
            resolve_tool(&root.join(dir), "node")
                .expect("resolve")
                .expect("found")
                .version
        };
        assert_eq!(node_in("."), "20", "asdf's name for it");
        write(&root.join("a/.nvmrc"), "lts/*\n");
        assert_eq!(node_in("a"), "latest", "not the parent's version");
        write(&root.join("b/.nvmrc"), "# as in CI\n18 # old\n");
        assert_eq!(node_in("b"), "18");
    }

    #[test]
    fn project_file_wins_inside_one_folder() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        write(&root.join(".php-version"), "7.4\n");
        write(&root.join(PROJECT_FILE), "[tools]\nphp = \"8.3\"\n");
        let got = resolve_tool(root, "php").expect("resolve").expect("found");
        assert_eq!(got.version, "8.3");
    }

    #[test]
    fn rejects_unknown_keys() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join(PROJECT_FILE);
        write(&path, "[tool]\nphp = \"8.3\"\n");
        assert!(matches!(
            ProjectFile::load(&path),
            Err(ProjectError::Parse { .. })
        ));
    }

    #[test]
    fn none_when_nothing_found() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(resolve_tool(tmp.path(), "php").expect("resolve").is_none());
    }
}
