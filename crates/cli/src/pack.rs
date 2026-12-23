//! `jve plugin pack`: zip a plugin folder for a registry and build its
//! index entry (sha256, size and the permissions the daemon will check).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use javal_env_core::plugin;
use javal_env_core::registry::{
    ArchiveFormat, Artifact, MAX_PLUGIN_BYTES, PluginVersion, is_valid_name,
};
use sha2::{Digest, Sha256};

/// Write the zip and return the entry to paste under
/// `plugins."<id>".versions` in `index.json`.
pub fn pack(dir: &Path, out: Option<&Path>, url: Option<&str>) -> anyhow::Result<PluginVersion> {
    let dir = std::path::absolute(dir)?;
    let m = plugin::lint(&dir, true).map_err(|e| anyhow::anyhow!(e))?;
    let version = m.version.clone().unwrap_or_default();
    let files = plugin::package_files(&dir).map_err(|e| anyhow::anyhow!(e))?;
    let file_name = format!("{}-{version}.zip", m.id);
    let out: PathBuf = match out {
        Some(p) => p.to_path_buf(),
        None => dir.parent().unwrap_or(&dir).join(&file_name),
    };
    if std::path::absolute(&out)?.starts_with(&dir) {
        bail!(
            "write the zip outside the plugin folder ({})",
            out.display()
        );
    }
    let bytes = zip_files(&dir, &files)?;
    if bytes.len() as u64 > MAX_PLUGIN_BYTES {
        bail!("the package is larger than 8 MiB");
    }
    fs::write(&out, &bytes).with_context(|| format!("writing {}", out.display()))?;
    let url = match url {
        Some(u) => u.to_owned(),
        None => format!("plugins/{}/{file_name}", m.id),
    };
    if !url.contains("://") && !url.split('/').all(is_valid_name) {
        bail!("`{url}` is not a plain relative URL");
    }
    Ok(PluginVersion {
        version,
        api: plugin::API_VERSION,
        name: m.name.clone(),
        description: m.description.clone(),
        author: m.author.clone(),
        license: m.license.clone(),
        homepage: m.homepage.clone(),
        category: serde_json::to_value(m.category)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned)),
        platforms: m.platforms.clone(),
        permissions: plugin::permissions(&m),
        artifact: Artifact {
            url,
            mirrors: Vec::new(),
            sha256: hex::encode(Sha256::digest(&bytes)),
            size: bytes.len() as u64,
            format: ArchiveFormat::Zip,
            root: None,
        },
    })
}

/// Files at the zip root, in a fixed order with fixed times, so packing the
/// same folder twice gives the same bytes.
fn zip_files(dir: &Path, files: &[String]) -> anyhow::Result<Vec<u8>> {
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .last_modified_time(zip::DateTime::default())
        .unix_permissions(0o644);
    let mut sorted = files.to_vec();
    sorted.sort();
    for rel in &sorted {
        let path = rel
            .split('/')
            .fold(dir.to_path_buf(), |p, part| p.join(part));
        let data = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        w.start_file(rel.as_str(), opts)?;
        w.write_all(&data)?;
    }
    Ok(w.finish()?.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_a_plugin_folder_reproducibly() {
        let tmp = tempfile::tempdir().expect("tmp");
        let dir = tmp.path().join("p");
        fs::create_dir_all(dir.join("templates")).expect("mkdir");
        fs::write(
            dir.join("plugin.toml"),
            r#"api = 1
id = "dev.example.echo"
name = "Echo"
version = "0.3.0"
tool = "echo"
category = "other"
binaries = ["echo"]

[[services]]
name = "echo"
binary = "echo"
args = ["--listen", "127.0.0.1:4100"]
ports = [4100]
"#,
        )
        .expect("write");
        fs::write(dir.join("templates/a.conf"), "x").expect("write");
        fs::write(dir.join(".hidden"), "x").expect("write");
        let a = pack(&dir, None, None).expect("pack");
        let zip_path = tmp.path().join("dev.example.echo-0.3.0.zip");
        let first = fs::read(&zip_path).expect("zip");
        let b = pack(&dir, None, None).expect("pack again");
        assert_eq!(first, fs::read(&zip_path).expect("zip"));
        assert_eq!(a, b);
        assert_eq!(
            a.artifact.url,
            "plugins/dev.example.echo/dev.example.echo-0.3.0.zip"
        );
        assert_eq!(a.permissions.ports, vec![4100]);
        assert_eq!(a.category.as_deref(), Some("other"));
        let names: Vec<String> = zip::ZipArchive::new(std::io::Cursor::new(first))
            .expect("read zip")
            .file_names()
            .map(|n| n.expect("name").into_owned())
            .collect();
        assert!(names.contains(&"plugin.toml".to_owned()));
        assert!(!names.iter().any(|n| n.contains("hidden")));
        assert!(pack(&dir, Some(&dir.join("x.zip")), None).is_err());
        assert!(pack(&dir, None, Some("../x.zip")).is_err());
    }
}
