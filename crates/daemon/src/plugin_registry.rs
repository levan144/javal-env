//! Plugins from signed registries: the official one (`registry_url`, keys
//! built in or in `[registry] trusted_keys`) and the sources the user added
//! (`[[plugin_sources]]`, each verified only with its own key).
//!
//! A package is a zip of the plugin folder. It is downloaded into a staging
//! folder, checked against the size and SHA-256 in the signed index, unpacked,
//! linted, and compared with the index entry (id, version and permissions
//! must match what the marketplace showed) before the normal install path
//! copies it into place.

use std::fs;
use std::path::{Path, PathBuf};

use javal_env_core::config::{Config, PluginSource};
use javal_env_core::paths::Paths;
use javal_env_core::plugin::{self, InstallMeta};
use javal_env_core::registry::{
    ArchiveFormat, Index, PluginVersion, current_platform, parse_public_key,
};
use javal_env_core::rpc::{
    AvailablePlugin, PluginSourceAddParams, PluginSourceInfo, PluginsAvailableResult,
};
use javal_env_core::version::{Version, VersionRequest};
use tracing::{info, warn};

use crate::installer::{self, InstallError};

type Result<T> = std::result::Result<T, InstallError>;

/// Ids under this prefix come only from the official registry.
const RESERVED_PREFIX: &str = "ge.javal.";

/// One registry to read.
#[derive(Debug, Clone)]
struct Source {
    name: String,
    base: String,
    keys: Vec<String>,
    official: bool,
}

impl Source {
    /// What an install from here records as its source.
    fn meta_source(&self) -> String {
        if self.official {
            plugin::SOURCE_OFFICIAL.to_owned()
        } else {
            self.base.clone()
        }
    }

    fn info(&self) -> PluginSourceInfo {
        PluginSourceInfo {
            name: self.name.clone(),
            url: self.base.clone(),
            key: if self.official {
                String::new()
            } else {
                self.keys.first().cloned().unwrap_or_default()
            },
            official: self.official,
        }
    }
}

fn load_config(paths: &Paths) -> Result<Config> {
    Config::load(&paths.config_file()).map_err(|e| InstallError::Invalid(e.to_string()))
}

fn user_source(s: &PluginSource) -> Source {
    let base = s.base();
    Source {
        name: s.name.clone().unwrap_or_else(|| default_name(&base)),
        base,
        keys: vec![s.key.trim().to_owned()],
        official: false,
    }
}

fn sources_of(config: &Config) -> Vec<Source> {
    let mut out = vec![Source {
        name: plugin::SOURCE_OFFICIAL.to_owned(),
        base: config.registry_url(),
        keys: config.trusted_keys(),
        official: true,
    }];
    out.extend(config.plugin_sources.iter().map(user_source));
    out
}

/// Name of a source added without one: the URL without scheme and the
/// final slash (`https://plugins.example.com/x/` -> `plugins.example.com/x`),
/// so two sources on one host differ.
fn default_name(base: &str) -> String {
    base.split_once("://")
        .map_or(base, |(_, r)| r)
        .trim_end_matches('/')
        .to_owned()
}

/// A base URL that can work: `https://<host>/...` or an absolute `file://`.
fn check_source_url(url: &str) -> Result<()> {
    let bad = |why: &str| Err(InstallError::Invalid(format!("`{url}`: {why}")));
    if url.contains(['?', '#', ' ', '"', '\\', '@']) || url.chars().any(char::is_control) {
        return bad("not a plain base URL");
    }
    if let Some(rest) = url.strip_prefix("https://") {
        let host = rest.split('/').next().unwrap_or_default();
        let ok = !host.is_empty()
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'));
        return if ok { Ok(()) } else { bad("no valid host") };
    }
    if url.starts_with("file://") {
        return match installer::file_url_path(url) {
            Some(Ok(p)) if p.is_absolute() => Ok(()),
            _ => bad("file:// URLs need an absolute path"),
        };
    }
    bad("plugin sources must use https://")
}

/// Plugins a source may offer: the official registry anything valid, other
/// sources nothing under the reserved prefix.
fn allowed(source: &Source, id: &str) -> bool {
    source.official || !id.starts_with(RESERVED_PREFIX)
}

/// Every registry the daemon reads, the official one first.
pub fn sources(paths: &Paths) -> Result<Vec<PluginSourceInfo>> {
    Ok(sources_of(&load_config(paths)?)
        .iter()
        .map(Source::info)
        .collect())
}

/// Plugins on offer from every source. A source that cannot be read is
/// reported in `problems`; the others are still listed.
pub fn available(paths: &Paths) -> Result<PluginsAvailableResult> {
    let config = load_config(paths)?;
    let platform = current_platform();
    let mut out = PluginsAvailableResult::default();
    for source in sources_of(&config) {
        let index = match installer::load_index_at(paths, &source.base, &source.keys) {
            Ok(i) => i,
            Err(e) => {
                out.problems.push(format!("{}: {e}", source.name));
                continue;
            }
        };
        for id in index.plugins.keys() {
            if !allowed(&source, id) {
                out.problems.push(format!(
                    "{}: ignored {id} (ids under `{RESERVED_PREFIX}` are official only)",
                    source.name
                ));
                continue;
            }
            let Some(v) = index.plugin_versions(id, &platform).into_iter().next() else {
                continue;
            };
            let installed_dir = plugin::plugin_dir(paths, id);
            let installed = installed_version(&installed_dir);
            let same_source = plugin::read_meta(&installed_dir).source == source.meta_source();
            let update = same_source
                && installed
                    .as_deref()
                    .and_then(Version::parse)
                    .zip(Version::parse(&v.version))
                    .is_some_and(|(have, offer)| offer > have);
            out.plugins.push(AvailablePlugin {
                id: id.clone(),
                name: v.name.clone(),
                version: v.version.clone(),
                description: v.description.get("en").to_owned(),
                author: v.author.clone(),
                license: v.license.clone(),
                homepage: v.homepage.clone(),
                category: v.category.clone(),
                source: source.name.clone(),
                source_url: source.base.clone(),
                official: source.official,
                permissions: v.permissions.clone(),
                installed_version: installed,
                update,
            });
        }
    }
    Ok(out)
}

/// Version of the plugin installed in `dir`, read without the full checks.
fn installed_version(dir: &Path) -> Option<String> {
    let text = fs::read_to_string(dir.join(plugin::PLUGIN_FILE)).ok()?;
    let table: toml::Table = toml::from_str(&text).ok()?;
    table
        .get("version")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
}

/// A downloaded and checked package, ready for the normal install path.
/// The staging folder is deleted when this is dropped.
#[derive(Debug)]
pub struct Package {
    _staging: tempfile::TempDir,
    pub dir: PathBuf,
    pub meta: InstallMeta,
    pub id: String,
    pub version: String,
}

/// Pick the source for `id`: the one named, else the official registry if it
/// lists the id, else the only source that does.
fn pick_source(
    paths: &Paths,
    config: &Config,
    id: &str,
    wanted: Option<&str>,
) -> Result<(Source, Index)> {
    let all = sources_of(config);
    let candidates: Vec<Source> = match wanted {
        Some(w) => {
            let w = w.trim();
            let found: Vec<Source> = all
                .into_iter()
                .filter(|s| {
                    s.name == w
                        || s.base == format!("{}/", w.trim_end_matches('/'))
                        || (s.official && w == plugin::SOURCE_OFFICIAL)
                })
                .collect();
            if found.is_empty() {
                return Err(InstallError::NotFound(format!(
                    "no plugin source `{w}`; see `jve plugin source list`"
                )));
            }
            found
        }
        None => all,
    };
    let mut hits = Vec::new();
    let mut errors = Vec::new();
    let mut official_failed = false;
    for source in candidates {
        if !allowed(&source, id) {
            continue;
        }
        match installer::load_index_at(paths, &source.base, &source.keys) {
            Ok(index) if index.plugins.contains_key(id) => {
                if source.official {
                    return Ok((source, index));
                }
                hits.push((source, index));
            }
            Ok(_) => {}
            Err(e) => {
                official_failed |= source.official;
                errors.push(format!("{}: {e}", source.name));
            }
        }
    }
    // Without the official index we cannot tell whether it offers the id,
    // so never fall back to another source silently.
    if official_failed && wanted.is_none() && !hits.is_empty() {
        return Err(InstallError::Registry(format!(
            "the official registry could not be read ({}); name a source to install {id} \
             from it anyway",
            errors.join("; ")
        )));
    }
    match hits.len() {
        1 => Ok(hits.remove(0)),
        0 => {
            let mut msg = format!("no plugin source offers {id}");
            if !errors.is_empty() {
                msg.push_str(&format!(" ({})", errors.join("; ")));
            }
            Err(InstallError::NotFound(msg))
        }
        _ => Err(InstallError::Invalid(format!(
            "{id} is offered by several sources ({}); choose one",
            hits.iter()
                .map(|(s, _)| s.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// Download and check `id` from a registry. `source` names the source (URL
/// or name) when several offer the id.
pub fn fetch(
    paths: &Paths,
    id: &str,
    request: Option<&str>,
    source: Option<&str>,
) -> Result<Package> {
    if !javal_env_core::module::is_valid_id(id) {
        return Err(InstallError::Invalid(format!("invalid plugin id `{id}`")));
    }
    let req_text = request.unwrap_or("latest");
    let req = VersionRequest::parse(req_text)
        .ok_or_else(|| InstallError::Invalid(format!("invalid version `{req_text}`")))?;
    let config = load_config(paths)?;
    let (source, index) = pick_source(paths, &config, id, source)?;
    let platform = current_platform();
    let entry = index.find_plugin(id, &req, &platform).ok_or_else(|| {
        InstallError::NotFound(format!(
            "{} offers no {id} {req_text} for {platform}",
            source.name
        ))
    })?;
    download(paths, &source, id, entry)
}

fn download(paths: &Paths, source: &Source, id: &str, entry: &PluginVersion) -> Result<Package> {
    let url = installer::artifact_url(&source.base, &entry.artifact);
    info!(plugin = %id, version = %entry.version, %url, "downloading plugin");
    let tmp_root = paths.data_dir().join("tmp");
    fs::create_dir_all(&tmp_root)
        .map_err(|e| InstallError::Failed(format!("creating {}: {e}", tmp_root.display())))?;
    let staging = tempfile::Builder::new()
        .prefix("install-plugin-dl-")
        .tempdir_in(&tmp_root)
        .map_err(|e| InstallError::Failed(format!("creating a staging folder: {e}")))?;
    let archive = staging.path().join("package");
    installer::download_verified(&url, &entry.artifact, &archive)?;
    let dir = staging.path().join("unpacked");
    match entry.artifact.format {
        ArchiveFormat::Zip => installer::extract_zip(
            &archive,
            &dir,
            entry.artifact.root.as_deref(),
            &[id, &entry.version],
        )?,
        ArchiveFormat::File | ArchiveFormat::Unknown => {
            return Err(InstallError::Failed(format!(
                "the package of {id} must be a zip"
            )));
        }
    }
    let meta = InstallMeta {
        source: source.meta_source(),
        path: None,
        installed_at: 0,
    };
    // The package must be what the index described.
    let m = plugin::lint(&dir, meta.is_official())
        .map_err(|e| InstallError::Invalid(format!("{id} {}: {e}", entry.version)))?;
    if m.id != id {
        return Err(InstallError::Invalid(format!(
            "the package for {id} contains plugin {}",
            m.id
        )));
    }
    if m.version.as_deref() != Some(entry.version.as_str()) {
        return Err(InstallError::Invalid(format!(
            "the package for {id} {} says version {}",
            entry.version,
            m.version.as_deref().unwrap_or("none")
        )));
    }
    let actual = crate::plugins::permissions(&m);
    if actual != entry.permissions {
        return Err(InstallError::Invalid(format!(
            "{id} {} does more than its registry entry says (entry: {:?}; package: {:?})",
            entry.version, entry.permissions, actual
        )));
    }
    Ok(Package {
        _staging: staging,
        dir,
        meta,
        id: id.to_owned(),
        version: entry.version.clone(),
    })
}

/// The newest version from the source `id` was installed from, or `None`
/// when the installed one is already the newest.
pub fn fetch_update(paths: &Paths, id: &str) -> Result<Option<Package>> {
    let dir = plugin::plugin_dir(paths, id);
    if !javal_env_core::module::is_valid_id(id) || !dir.is_dir() {
        return Err(InstallError::NotFound(format!(
            "plugin {id} is not installed"
        )));
    }
    let meta = plugin::read_meta(&dir);
    if meta.source == plugin::SOURCE_LOCAL {
        return Err(InstallError::Invalid(format!(
            "{id} was installed from a folder; install it again from there"
        )));
    }
    let config = load_config(paths)?;
    let Some(source) = sources_of(&config)
        .into_iter()
        .find(|s| s.meta_source() == meta.source)
    else {
        return Err(InstallError::NotFound(format!(
            "{id} came from {}, which is no longer a plugin source",
            meta.source
        )));
    };
    let index = installer::load_index_at(paths, &source.base, &source.keys)?;
    let Some(entry) = index
        .plugin_versions(id, &current_platform())
        .into_iter()
        .next()
    else {
        return Err(InstallError::NotFound(format!(
            "{} no longer offers {id}",
            source.name
        )));
    };
    let newer = installed_version(&dir)
        .as_deref()
        .and_then(Version::parse)
        .zip(Version::parse(&entry.version))
        .is_none_or(|(have, offer)| offer > have);
    if !newer {
        return Ok(None);
    }
    download(paths, &source, id, entry).map(Some)
}

/// Add a source. The URL must be `https://` (or `file://` for mirrors) and
/// the key a valid Ed25519 public key.
pub fn add_source(paths: &Paths, p: &PluginSourceAddParams) -> Result<Vec<PluginSourceInfo>> {
    let url = p.url.trim();
    check_source_url(url)?;
    let key = p.key.trim();
    parse_public_key(key).map_err(|e| InstallError::Invalid(format!("key: {e}")))?;
    let name = p.name.as_deref().map(str::trim).filter(|n| !n.is_empty());
    if let Some(n) = name
        && (n.len() > 40 || n.chars().any(char::is_control) || n == plugin::SOURCE_OFFICIAL)
    {
        return Err(InstallError::Invalid(format!(
            "`{n}` cannot be a source name"
        )));
    }
    let new = PluginSource {
        url: url.to_owned(),
        key: key.to_owned(),
        name: name.map(str::to_owned),
    };
    let config = load_config(paths)?;
    let existing = sources_of(&config);
    let added = user_source(&new);
    if existing.iter().any(|s| s.base == added.base) {
        return Err(InstallError::Invalid(format!(
            "{} is already a plugin source",
            added.base
        )));
    }
    if existing.iter().any(|s| s.name == added.name) {
        return Err(InstallError::Invalid(format!(
            "a source is already named {}; choose another name",
            added.name
        )));
    }
    edit_sources(paths, |sources| sources.push(new))?;
    info!(source = %added.base, "plugin source added");
    sources(paths)
}

/// Remove a user-added source by URL or name. Plugins installed from it
/// keep working but no longer get updates.
pub fn remove_source(paths: &Paths, which: &str) -> Result<Vec<PluginSourceInfo>> {
    let which = which.trim();
    let config = load_config(paths)?;
    let base = format!("{}/", which.trim_end_matches('/'));
    let Some(pos) = config.plugin_sources.iter().position(|s| {
        let src = user_source(s);
        src.base == base || src.name == which
    }) else {
        return Err(InstallError::NotFound(format!(
            "no user-added plugin source `{which}`"
        )));
    };
    edit_sources(paths, |sources| {
        sources.remove(pos);
    })?;
    warn!(source = %which, "plugin source removed");
    sources(paths)
}

/// Rewrite `[[plugin_sources]]` in `config.toml`, keeping everything else.
fn edit_sources(paths: &Paths, change: impl FnOnce(&mut Vec<PluginSource>)) -> Result<()> {
    let path = paths.config_file();
    let mut config = load_config(paths)?;
    change(&mut config.plugin_sources);
    let mut doc = crate::plugins::read_doc(&path)?;
    let mut tables = toml_edit::ArrayOfTables::new();
    for s in &config.plugin_sources {
        let mut t = toml_edit::Table::new();
        t["url"] = toml_edit::value(s.url.clone());
        t["key"] = toml_edit::value(s.key.clone());
        if let Some(n) = &s.name {
            t["name"] = toml_edit::value(n.clone());
        }
        tables.push(t);
    }
    if tables.is_empty() {
        doc.remove("plugin_sources");
    } else {
        doc["plugin_sources"] = toml_edit::Item::ArrayOfTables(tables);
    }
    crate::plugins::save_doc(&path, &doc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_and_reserved_ids() {
        assert_eq!(default_name("https://p.example.com/x/"), "p.example.com/x");
        assert_eq!(default_name("file:///srv/reg/"), "/srv/reg");
        assert!(check_source_url("https://p.example.com/x/").is_ok());
        for bad in [
            "https://",
            "https:///x",
            "https://u@h/",
            "http://h/",
            "file://relative",
            "ftp://h/",
            "https://h/?a",
        ] {
            assert!(check_source_url(bad).is_err(), "{bad}");
        }
        let user = Source {
            name: "x".into(),
            base: "https://x/".into(),
            keys: vec![],
            official: false,
        };
        assert!(allowed(&user, "dev.example.mailpit"));
        assert!(!allowed(&user, "ge.javal.env.mailpit"));
        assert!(!allowed(&user, "ge.javal.other"));
        let official = Source {
            official: true,
            ..user
        };
        assert!(allowed(&official, "ge.javal.env.mailpit"));
    }
}
