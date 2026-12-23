//! Installed plugins: listing, installing from a local folder, removing,
//! and module settings (`[module_settings."<id>"]` in `config.toml`).
//!
//! A plugin folder is copied file by file (only the files the package rules
//! allow) into a staging folder under `<data>/tmp`, then renamed into
//! `<data>/plugins/<id>`, so a half-copied plugin is never loaded. The
//! previous copy is moved aside first and deleted afterwards; leftovers are
//! swept at the next daemon start like interrupted version installs.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use javal_env_core::config::Config;
use javal_env_core::module::{Catalog, Manifest};
use javal_env_core::paths::Paths;
use javal_env_core::plugin::{
    self, InstallMeta, META_FILE, SettingDef, SettingKind, SettingValue, read_meta,
};
use javal_env_core::rpc::{
    ModuleSettings, PluginExpected, PluginInfo, PluginPermissions, SettingInfo,
};
use serde_json::Value;
use tracing::{info, warn};

use crate::installer::InstallError;

type Result<T> = std::result::Result<T, InstallError>;

type Meta = InstallMeta;

fn load_config(paths: &Paths) -> Result<Config> {
    Config::load(&paths.config_file()).map_err(|e| InstallError::Invalid(e.to_string()))
}

pub use plugin::permissions;

fn info_of(m: &Manifest, meta: &Meta, enabled: bool) -> PluginInfo {
    PluginInfo {
        id: m.id.clone(),
        name: m.name.clone(),
        version: m.version.clone(),
        author: m.author.clone(),
        license: m.license.clone(),
        description: m.describe("en").to_owned(),
        homepage: m.homepage.clone(),
        source: meta.source.clone(),
        enabled,
        error: None,
        permissions: permissions(m),
        warnings: Vec::new(),
    }
}

/// Every plugin folder, loaded or not, sorted by id.
pub fn list(paths: &Paths) -> Result<Vec<PluginInfo>> {
    let config = load_config(paths)?;
    let enabled = config.enabled_modules();
    let (catalog, problems) =
        plugin::catalog(paths, &config).map_err(|e| InstallError::Failed(e.to_string()))?;
    let mut out: Vec<PluginInfo> = catalog
        .all()
        .iter()
        .filter(|m| m.is_plugin())
        .map(|m| {
            let meta = read_meta(&plugin::plugin_dir(paths, &m.id));
            info_of(m, &meta, enabled.contains(&m.id))
        })
        .collect();
    for p in problems {
        let meta = read_meta(&plugin::plugin_dir(paths, &p.id));
        out.push(PluginInfo {
            id: p.id.clone(),
            name: p.id.clone(),
            version: None,
            author: None,
            license: None,
            description: String::new(),
            homepage: None,
            source: meta.source,
            enabled: enabled.contains(&p.id),
            error: Some(p.message),
            permissions: PluginPermissions::default(),
            warnings: Vec::new(),
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

/// Check the folder and that it fits next to what is installed, without
/// changing anything. Returns the manifest (with the settings saved for it)
/// and whether it replaces an installed copy.
pub fn check_local(paths: &Paths, src: &Path) -> Result<(Manifest, bool)> {
    if !src.is_absolute() {
        return Err(InstallError::Invalid(format!(
            "{} is not an absolute path",
            src.display()
        )));
    }
    check_dir(paths, src, &local_meta(src))
}

fn local_meta(src: &Path) -> Meta {
    Meta {
        source: plugin::SOURCE_LOCAL.to_owned(),
        path: Some(src.display().to_string()),
        installed_at: 0,
    }
}

/// Compile the code of a plugin that is about to be installed, so that the
/// checks made while nothing else can change find it in the cache.
pub fn compile_code(paths: &Paths, src: &Path, official: bool) -> Result<()> {
    crate::plugin_code::check(paths, src, &plugin::lint(src, official)?)
}

/// [`check_local`] for a folder that will be installed with `meta`.
pub fn check_dir(paths: &Paths, src: &Path, meta: &Meta) -> Result<(Manifest, bool)> {
    let official = meta.is_official();
    let m = plugin::lint(src, official)?;
    crate::plugin_code::check(paths, src, &m)?;
    // A plugin from a registry replaces only a copy from the same place:
    // switching sources would hand updates to someone else silently.
    let installed_dir = plugin::plugin_dir(paths, &m.id);
    if meta.source != plugin::SOURCE_LOCAL && installed_dir.exists() {
        let installed = read_meta(&installed_dir);
        if installed.source != meta.source && installed.source != plugin::SOURCE_LOCAL {
            return Err(InstallError::Invalid(format!(
                "{} is installed from {}; remove it first to install it from {}",
                m.id, installed.source, meta.source
            )));
        }
    }
    let config = load_config(paths)?;
    let (catalog, _) =
        plugin::catalog(paths, &config).map_err(|e| InstallError::Failed(e.to_string()))?;
    let replaces = catalog.get(&m.id).is_ok_and(Manifest::is_plugin)
        || plugin::plugin_dir(paths, &m.id).exists();
    // The new copy must fit with every other module, with the user's saved
    // settings for it (an update keeps them).
    let chosen = config
        .module_settings
        .get(&m.id)
        .cloned()
        .unwrap_or_default();
    let with_values = plugin::load_dir(src, &chosen, official).map_err(|e| {
        InstallError::Invalid(format!("{e} (with the settings saved for {})", m.id))
    })?;
    let mut others: Vec<Manifest> = catalog
        .all()
        .iter()
        .filter(|o| o.id != m.id)
        .cloned()
        .collect();
    if catalog.get(&m.id).is_ok_and(|o| !o.is_plugin()) {
        return Err(InstallError::Invalid(format!(
            "{} is a built-in module id",
            m.id
        )));
    }
    others.push(with_values.clone());
    Catalog::from_manifests(others).map_err(|e| InstallError::Invalid(e.to_string()))?;
    Ok((with_values, replaces))
}

/// Copy the plugin in `src` into place (the caller stopped the services of
/// an older copy). New plugins are switched on.
pub fn install_local(
    paths: &Paths,
    shim_exe: Option<&Path>,
    src: &Path,
    expected: Option<&PluginExpected>,
) -> Result<PluginInfo> {
    let (m, _) = check_local(paths, src)?;
    if let Some(e) = expected {
        check_expected(&m, e)?;
    }
    let mut meta = local_meta(src);
    meta.installed_at = now_secs();
    install_dir(paths, shim_exe, src, meta)
}

/// Refuse a plugin that differs from what was shown for review.
pub fn check_expected(m: &Manifest, e: &PluginExpected) -> Result<()> {
    if m.id != e.id || m.version != e.version || permissions(m) != e.permissions {
        return Err(InstallError::Invalid(format!(
            "{} changed since it was reviewed; check it again before installing",
            m.id
        )));
    }
    Ok(())
}

pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Copy the plugin in `src` into place, recording `meta`.
pub fn install_dir(
    paths: &Paths,
    shim_exe: Option<&Path>,
    src: &Path,
    meta: Meta,
) -> Result<PluginInfo> {
    let (m, replaces) = check_dir(paths, src, &meta)?;
    let files = plugin::package_files(src)?;
    let tmp_root = paths.data_dir().join("tmp");
    fs::create_dir_all(&tmp_root)
        .map_err(|e| InstallError::Failed(format!("creating {}: {e}", tmp_root.display())))?;
    let staging = tempfile::Builder::new()
        .prefix("install-plugin-")
        .tempdir_in(&tmp_root)
        .map_err(|e| InstallError::Failed(format!("creating a staging folder: {e}")))?;
    for rel in &files {
        let from = rel
            .split('/')
            .fold(src.to_path_buf(), |p, part| p.join(part));
        let to = rel
            .split('/')
            .fold(staging.path().to_path_buf(), |p, part| p.join(part));
        if let Some(dir) = to.parent() {
            fs::create_dir_all(dir)
                .map_err(|e| InstallError::Failed(format!("creating {}: {e}", dir.display())))?;
        }
        // Read then write: a link swapped in after the check is not followed
        // into the copy as a link, and sizes are checked again.
        let meta = fs::symlink_metadata(&from)
            .map_err(|e| InstallError::Failed(format!("reading {}: {e}", from.display())))?;
        if !meta.is_file() || meta.len() > plugin::max_bytes(rel) {
            return Err(InstallError::Invalid(format!(
                "{} changed while it was being copied",
                from.display()
            )));
        }
        let bytes = fs::read(&from)
            .map_err(|e| InstallError::Failed(format!("reading {}: {e}", from.display())))?;
        fs::write(&to, bytes)
            .map_err(|e| InstallError::Failed(format!("writing {}: {e}", to.display())))?;
    }
    let meta_bytes = serde_json::to_vec_pretty(&meta)
        .map_err(|e| InstallError::Failed(format!("encoding plugin metadata: {e}")))?;
    fs::write(staging.path().join(META_FILE), meta_bytes)
        .map_err(|e| InstallError::Failed(format!("writing plugin metadata: {e}")))?;
    // The staged copy must load exactly like the source did: a folder
    // changed while it was copied is refused.
    plugin::lint(staging.path(), meta.is_official())
        .map_err(|e| InstallError::Failed(format!("the copied plugin does not load: {e}")))?;
    // Compared with the user's saved settings applied, like `m`.
    let chosen = load_config(paths)?
        .module_settings
        .get(&m.id)
        .cloned()
        .unwrap_or_default();
    let staged = plugin::load_dir(staging.path(), &chosen, meta.is_official())
        .map_err(|e| InstallError::Failed(format!("the copied plugin does not load: {e}")))?;
    check_expected(
        &staged,
        &PluginExpected {
            id: m.id.clone(),
            version: m.version.clone(),
            permissions: permissions(&m),
        },
    )?;
    crate::plugin_code::check(paths, staging.path(), &staged)?;

    let target = plugin::plugin_dir(paths, &m.id);
    fs::create_dir_all(paths.plugins_dir()).map_err(|e| {
        InstallError::Failed(format!("creating {}: {e}", paths.plugins_dir().display()))
    })?;
    let old = if target.exists() {
        let trash = tmp_root.join(format!("remove-plugin-{}-{}", m.id, std::process::id()));
        let _ = fs::remove_dir_all(&trash);
        fs::rename(&target, &trash).map_err(|e| {
            InstallError::Failed(format!("moving the old {} aside: {e}", target.display()))
        })?;
        Some(trash)
    } else {
        None
    };
    let staged = staging.keep();
    if let Err(e) = fs::rename(&staged, &target) {
        // Put the old copy back so the plugin keeps working.
        if let Some(trash) = &old {
            let _ = fs::rename(trash, &target);
        }
        let _ = fs::remove_dir_all(&staged);
        return Err(InstallError::Failed(format!(
            "moving the plugin into {}: {e}",
            target.display()
        )));
    }
    if let Some(trash) = old
        && let Err(e) = fs::remove_dir_all(&trash)
    {
        warn!(path = %trash.display(), error = %e, "could not delete the old plugin copy yet");
    }
    info!(plugin = %m.id, version = ?m.version, replaces, "plugin installed");
    if !replaces {
        crate::modules::set_enabled(paths, shim_exe, &m.id, true)?;
    } else {
        crate::modules::sync_shims_or_warn(paths, shim_exe);
    }
    let enabled = load_config(paths)?.enabled_modules().contains(&m.id);
    Ok(info_of(&m, &meta, enabled))
}

/// What installing the folder would do, without installing it.
pub fn inspect_local(paths: &Paths, src: &Path) -> Result<PluginInfo> {
    let (m, _) = check_local(paths, src)?;
    let meta = local_meta(src);
    let enabled = load_config(paths)?.enabled_modules().contains(&m.id);
    Ok(info_of(&m, &meta, enabled))
}

/// Service names of an installed plugin, read from its manifest without the
/// full checks, so a plugin that no longer loads can still be stopped and
/// removed. Names that belong to another loaded module are left out.
/// `NotFound` when `id` is not an installed plugin.
pub fn service_names(paths: &Paths, id: &str) -> Result<Vec<String>> {
    let builtin = Catalog::builtin()
        .map_err(|e| InstallError::Failed(e.to_string()))?
        .get(id)
        .is_ok();
    if !javal_env_core::module::is_valid_id(id) || builtin {
        return Err(InstallError::NotFound(format!(
            "plugin {id} is not installed"
        )));
    }
    let dir = plugin::plugin_dir(paths, id);
    if !dir.is_dir() {
        return Err(InstallError::NotFound(format!(
            "plugin {id} is not installed"
        )));
    }
    let names: Vec<String> = fs::read_to_string(dir.join(plugin::PLUGIN_FILE))
        .ok()
        .and_then(|t| toml::from_str::<toml::Table>(&t).ok())
        .and_then(|t| t.get("services").and_then(|s| s.as_array()).cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|s| s.get("name").and_then(|n| n.as_str()).map(str::to_owned))
        .filter(|n| javal_env_core::registry::is_valid_name(n) && !n.contains('.'))
        .collect();
    let catalog = crate::modules::catalog(paths)?;
    Ok(names
        .into_iter()
        .filter(|n| catalog.service(n).is_none_or(|(m, _)| m.id == id))
        .collect())
}

/// Sources (other than official and local) of installed plugins that name
/// `tool`, read from the folders without the full checks, so a plugin that
/// does not load right now still keeps its tool away from the official
/// registry.
pub fn third_party_sources_of_tool(paths: &Paths, tool: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(paths.plugins_dir()) else {
        return Vec::new();
    };
    let mut sources: Vec<String> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|dir| {
            fs::read_to_string(dir.join(plugin::PLUGIN_FILE))
                .ok()
                .and_then(|t| toml::from_str::<toml::Table>(&t).ok())
                .is_some_and(|t| t.get("tool").and_then(|v| v.as_str()) == Some(tool))
        })
        .map(|dir| plugin::read_meta(&dir).source)
        .filter(|s| s != plugin::SOURCE_OFFICIAL && s != plugin::SOURCE_LOCAL)
        .collect();
    sources.sort();
    sources.dedup();
    sources
}

/// Delete a plugin (the caller stopped its services). With `purge` its
/// services' data folders and saved settings go too.
pub fn remove(
    paths: &Paths,
    shim_exe: Option<&Path>,
    id: &str,
    purge: bool,
    services: &[String],
) -> Result<PluginInfo> {
    if !javal_env_core::module::is_valid_id(id) {
        return Err(InstallError::Invalid(format!("invalid plugin id `{id}`")));
    }
    let dir = plugin::plugin_dir(paths, id);
    if !dir.is_dir() {
        return Err(InstallError::NotFound(format!(
            "plugin {id} is not installed"
        )));
    }
    let before = list(paths)?
        .into_iter()
        .find(|p| p.id == id)
        .ok_or_else(|| InstallError::NotFound(format!("plugin {id} is not installed")))?;
    // Switch it off while it is still in the catalog.
    let mut enabled = load_config(paths)?.enabled_modules();
    if enabled.contains(&id.to_owned()) {
        enabled.retain(|e| e != id);
        let array: toml_edit::Array = enabled.iter().map(String::as_str).collect();
        crate::settings::write_value(
            &paths.config_file(),
            "modules",
            "enabled",
            toml_edit::value(array),
        )?;
    }
    let tmp_root = paths.data_dir().join("tmp");
    fs::create_dir_all(&tmp_root)
        .map_err(|e| InstallError::Failed(format!("creating {}: {e}", tmp_root.display())))?;
    let trash = tmp_root.join(format!("remove-plugin-{id}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&trash);
    fs::rename(&dir, &trash)
        .map_err(|e| InstallError::Failed(format!("removing {}: {e}", dir.display())))?;
    if let Err(e) = fs::remove_dir_all(&trash) {
        warn!(path = %trash.display(), error = %e, "could not delete the removed plugin yet");
    }
    if purge {
        for s in services {
            let state = crate::services::state_dir(paths, s);
            if state.exists()
                && let Err(e) = fs::remove_dir_all(&state)
            {
                warn!(path = %state.display(), error = %e, "could not delete service data");
            }
            let _ = fs::remove_file(crate::services::generated_record_path(paths, s));
        }
        let own = crate::actions::module_dir(paths, id);
        if own.exists()
            && let Err(e) = fs::remove_dir_all(&own)
        {
            warn!(path = %own.display(), error = %e, "could not delete module data");
        }
        remove_settings(&paths.config_file(), id)?;
    }
    crate::modules::sync_shims_or_warn(paths, shim_exe);
    info!(plugin = %id, purge, "plugin removed");
    Ok(PluginInfo {
        enabled: false,
        ..before
    })
}

fn to_json(v: &SettingValue) -> Value {
    javal_env_core::template::to_json(v)
}

pub(crate) fn from_json(key: &str, v: &Value) -> Result<SettingValue> {
    match v {
        Value::Bool(b) => Ok(SettingValue::Bool(*b)),
        Value::Number(n) => n.as_i64().map(SettingValue::Int).ok_or_else(|| {
            InstallError::Invalid(format!("setting `{key}`: {n} is not a whole number"))
        }),
        Value::String(s) => Ok(SettingValue::Str(s.clone())),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Object(fields) => fields
                    .iter()
                    .map(|(k, v)| {
                        if matches!(v, Value::Array(_) | Value::Object(_)) {
                            return Err(InstallError::Invalid(format!(
                                "setting `{key}`: field `{k}` must be a number, flag or text"
                            )));
                        }
                        Ok((k.clone(), from_json(key, v)?))
                    })
                    .collect::<Result<BTreeMap<_, _>>>(),
                other => Err(InstallError::Invalid(format!(
                    "setting `{key}`: list items must be objects, not {other}"
                ))),
            })
            .collect::<Result<Vec<_>>>()
            .map(SettingValue::List),
        other => Err(InstallError::Invalid(format!(
            "setting `{key}`: {other} is not a number, flag, text or list"
        ))),
    }
}

fn kind_name(k: SettingKind) -> String {
    serde_json::to_value(k)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// What clients show for one setting definition.
pub fn setting_info(key: &str, def: &SettingDef, value: Option<&SettingValue>) -> SettingInfo {
    SettingInfo {
        key: key.to_owned(),
        kind: kind_name(def.kind),
        label: def
            .label
            .as_ref()
            .map_or_else(|| key.to_owned(), |l| l.get("en").to_owned()),
        description: def
            .description
            .as_ref()
            .map_or_else(String::new, |d| d.get("en").to_owned()),
        default: def
            .check(&def.default)
            .map_or_else(|_| to_json(&def.default), |v| to_json(&v)),
        value: value.map_or(Value::Null, to_json),
        min: def.min,
        max: def.max,
        choices: def.choices.clone(),
        required: def.required,
        fields: def
            .fields
            .iter()
            .map(|(k, f)| setting_info(k, f, None))
            .collect(),
        unique: def.unique.clone(),
        max_items: def
            .max_items
            .or((def.kind == SettingKind::List).then_some(plugin::MAX_LIST_ITEMS)),
    }
}

fn settings_of(m: &Manifest) -> ModuleSettings {
    let settings = m
        .settings
        .iter()
        .map(|(key, def)| setting_info(key, def, m.values.get(key)))
        .collect();
    ModuleSettings {
        module: m.id.clone(),
        settings,
        restarted: Vec::new(),
        problems: Vec::new(),
    }
}

/// A module's settings and the values in effect.
pub fn settings(paths: &Paths, module: &str) -> Result<ModuleSettings> {
    let catalog = crate::modules::catalog(paths)?;
    let m = catalog
        .get(module)
        .map_err(|e| InstallError::NotFound(e.to_string()))?;
    Ok(settings_of(m))
}

/// Check and save new values. Returns the settings and the module's
/// services (the caller restarts the running ones).
pub fn set_settings(
    paths: &Paths,
    module: &str,
    values: &BTreeMap<String, Value>,
) -> Result<(ModuleSettings, Vec<String>)> {
    let catalog = crate::modules::catalog(paths)?;
    let m = catalog
        .get(module)
        .map_err(|e| InstallError::NotFound(e.to_string()))?;
    if values.is_empty() {
        return Err(InstallError::Invalid("no settings to change".to_owned()));
    }
    // Only the user's own choices are saved, so a later version's new
    // defaults still apply to everything else.
    let mut chosen: BTreeMap<String, SettingValue> = load_config(paths)?
        .module_settings
        .get(&m.id)
        .cloned()
        .unwrap_or_default();
    for (key, raw) in values {
        let def = m.settings.get(key).ok_or_else(|| {
            InstallError::Invalid(format!(
                "{} has no setting `{key}`{}",
                m.name,
                if m.settings.is_empty() {
                    String::new()
                } else {
                    format!(
                        " (it has: {})",
                        m.settings.keys().cloned().collect::<Vec<_>>().join(", ")
                    )
                }
            ))
        })?;
        let value = def
            .check(&from_json(key, raw)?)
            .map_err(|e| InstallError::Invalid(format!("setting `{key}`: {e}")))?;
        chosen.insert(key.clone(), value);
    }
    // The manifest must still load, and fit with the other modules (a new
    // port can clash with nothing at load time, but templates may fail).
    let Some(dir) = plugin_dir_of(m) else {
        return Err(InstallError::Invalid(format!("{} has no settings", m.name)));
    };
    let official = matches!(
        m.origin,
        javal_env_core::module::Origin::Plugin { official: true, .. }
    );
    let updated = plugin::load_dir(&dir, &chosen, official)?;
    plugin::check_templates(&dir, &updated)?;
    crate::plugin_code::check_settings(paths, &dir, &updated)?;
    write_settings(&paths.config_file(), &m.id, &chosen)?;
    info!(module = %m.id, "settings changed");
    let services = m.services.iter().map(|s| s.name.clone()).collect();
    Ok((settings_of(&updated), services))
}

fn plugin_dir_of(m: &Manifest) -> Option<PathBuf> {
    match &m.origin {
        javal_env_core::module::Origin::Plugin { dir, .. } => Some(dir.clone()),
        javal_env_core::module::Origin::Builtin => None,
    }
}

pub(crate) fn read_doc(path: &Path) -> Result<toml_edit::DocumentMut> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(InstallError::Failed(format!(
                "reading {}: {e}",
                path.display()
            )));
        }
    };
    text.parse()
        .map_err(|e| InstallError::Invalid(format!("invalid {}: {e}", path.display())))
}

pub(crate) fn save_doc(path: &Path, doc: &toml_edit::DocumentMut) -> Result<()> {
    let out = doc.to_string();
    javal_env_core::format::from_toml::<Config>(&out)
        .map_err(|e| InstallError::Failed(format!("updated config would not load: {e}")))?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)
            .map_err(|e| InstallError::Failed(format!("creating {}: {e}", dir.display())))?;
    }
    crate::installer::write_atomic(path, out.as_bytes())
}

/// Save `[module_settings."<id>"]`, keeping the rest of the file.
fn write_settings(path: &Path, id: &str, values: &BTreeMap<String, SettingValue>) -> Result<()> {
    let mut doc = read_doc(path)?;
    let root = doc
        .entry("module_settings")
        .or_insert_with(|| {
            let mut t = toml_edit::Table::new();
            t.set_implicit(true);
            toml_edit::Item::Table(t)
        })
        .as_table_mut()
        .ok_or_else(|| InstallError::Invalid("`module_settings` must be a table".to_owned()))?;
    let table = root
        .entry(id)
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_mut()
        .ok_or_else(|| InstallError::Invalid(format!("`module_settings.{id}` must be a table")))?;
    for (k, v) in values {
        table.insert(k, toml_edit::Item::Value(toml_value(v)));
    }
    save_doc(path, &doc)
}

fn toml_value(v: &SettingValue) -> toml_edit::Value {
    match v {
        SettingValue::Bool(b) => (*b).into(),
        SettingValue::Int(i) => (*i).into(),
        SettingValue::Str(s) => s.as_str().into(),
        SettingValue::List(items) => {
            let mut arr = toml_edit::Array::new();
            for item in items {
                let mut t = toml_edit::InlineTable::new();
                for (k, v) in item {
                    t.insert(k, toml_value(v));
                }
                arr.push(t);
            }
            arr.into()
        }
    }
}

fn remove_settings(path: &Path, id: &str) -> Result<()> {
    let mut doc = read_doc(path)?;
    let Some(root) = doc
        .get_mut("module_settings")
        .and_then(|i| i.as_table_mut())
    else {
        return Ok(());
    };
    if root.remove(id).is_none() {
        return Ok(());
    }
    save_doc(path, &doc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_sources_include_plugins_that_do_not_load() {
        let tmp = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(tmp.path());
        let add = |id: &str, text: &str, source: &str| {
            let dir = plugin::plugin_dir(&paths, id);
            fs::create_dir_all(&dir).expect("mkdir");
            fs::write(dir.join(plugin::PLUGIN_FILE), text).expect("manifest");
            fs::write(
                dir.join(plugin::META_FILE),
                format!(r#"{{"source":"{source}"}}"#),
            )
            .expect("meta");
        };
        // Broken on purpose: only `tool` can be read.
        add(
            "dev.acme.foo",
            "tool = \"foo\"\napi = 99\n",
            "https://acme.test/reg/",
        );
        add("dev.me.bar", "tool = \"bar\"\n", plugin::SOURCE_LOCAL);
        assert_eq!(
            third_party_sources_of_tool(&paths, "foo"),
            ["https://acme.test/reg/"]
        );
        assert!(third_party_sources_of_tool(&paths, "bar").is_empty());
        assert!(third_party_sources_of_tool(&paths, "php").is_empty());
    }

    #[test]
    fn settings_are_saved_under_the_module_id() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("config.toml");
        fs::write(&path, "# mine\n[modules]\nenabled = [\"x.y.z\"]\n").expect("write");
        let values = BTreeMap::from([
            ("port".to_owned(), SettingValue::Int(2525)),
            ("mode".to_owned(), SettingValue::Str("fast".into())),
        ]);
        write_settings(&path, "dev.example.mailpit", &values).expect("save");
        let text = fs::read_to_string(&path).expect("read");
        assert!(text.contains("# mine"), "{text}");
        let config: Config = toml::from_str(&text).expect("load");
        assert_eq!(
            config.module_settings["dev.example.mailpit"]["port"],
            SettingValue::Int(2525)
        );
        remove_settings(&path, "dev.example.mailpit").expect("remove");
        let config: Config =
            toml::from_str(&fs::read_to_string(&path).expect("read")).expect("load");
        assert!(config.module_settings.is_empty());
    }
}
