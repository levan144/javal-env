//! Plugins: modules that are not compiled in.
//!
//! A plugin is a folder (later a signed zip) with a `plugin.toml` manifest in
//! the module format plus a few plugin fields, and config templates:
//!
//! ```text
//! plugin.toml          manifest (required)
//! templates/...        config files rendered by `[[services.files]]`
//! README.md, LICENSE   optional, shown in the marketplace
//! icon.svg             optional
//! plugin.wasm          the plugin's own code, only with a `[code]` block
//! ```
//!
//! ```toml
//! api = 1
//! id = "dev.example.mailpit"
//! name = "Mailpit"
//! version = "0.1.0"
//! tool = "mailpit"
//! category = "mail"
//! binaries = ["mailpit"]
//!
//! [settings.smtp_port]
//! type = "port"
//! default = 1025
//! label = { en = "SMTP port" }
//!
//! [[services]]
//! name = "mailpit"
//! binary = "mailpit"
//! args = ["--smtp", "127.0.0.1:{settings.smtp_port}"]  # text everywhere
//! ports = ["{settings.smtp_port}"]   # a number here; required for a port used above
//! ```
//!
//! A `list` setting holds records (FTP users, say) that only templates use,
//! through `{#each settings.<key>}` (see [`crate::template`]).
//!
//! The daemon reads the manifest, renders the templates and runs the program
//! from the plugin's tool, like it does for built-in modules. What templates
//! cannot express, a plugin does in `plugin.wasm`, which the daemon runs in a
//! sandbox for the hooks `[code]` lists ([`crate::module::CodeHook`]).
//! Installed plugins live in
//! `<data>/plugins/<id>/`; the user's setting values in `config.toml` under
//! `[module_settings."<id>"]`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::module::{
    BUILTIN_PREFIX, Catalog, CodeDef, CodeHook, LocalText, Manifest, ModuleError, Origin,
    ServiceTemplate, binds_everywhere,
};
use crate::paths::Paths;
use crate::registry::current_platform;
use crate::version::Version;

/// Why a plugin folder was refused; the message names the file or value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PluginError(pub String);

impl From<String> for PluginError {
    fn from(message: String) -> Self {
        Self(message)
    }
}

/// Manifest file name inside a plugin folder.
pub const PLUGIN_FILE: &str = "plugin.toml";
/// The plugin's own code, a WebAssembly component.
pub const CODE_FILE: &str = "plugin.wasm";
/// The plugin format this build reads.
pub const API_VERSION: u32 = 1;
/// Lowest port a plugin may listen on.
pub const MIN_PLUGIN_PORT: u16 = 1024;

/// Files a package may hold, and their limits.
pub const MAX_FILES: usize = 200;
pub const MAX_FILE_BYTES: u64 = 1024 * 1024;
pub const MAX_TOTAL_BYTES: u64 = 4 * 1024 * 1024;
/// Largest `plugin.wasm`, on top of [`MAX_TOTAL_BYTES`].
pub const MAX_CODE_BYTES: u64 = 8 * 1024 * 1024;
const TOP_LEVEL_FILES: &[&str] = &[PLUGIN_FILE, "README.md", "LICENSE", "icon.svg", CODE_FILE];
const TEMPLATES_DIR: &str = "templates";
const MAX_DEPTH: usize = 4;

/// What kind of value a setting holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SettingKind {
    /// A TCP port on 127.0.0.1 (1024-65535). A service that names it must
    /// also list it in `ports`.
    Port,
    Int,
    Bool,
    /// Short text: no braces or control characters, 256 bytes at most.
    String,
    /// One of `choices`.
    Choice,
    /// Text like `string`, shown as a password field and hidden from AI
    /// clients below full access.
    Secret,
    /// A list of records, each with the `fields` the manifest defines
    /// (such as FTP users). Only templates (through
    /// `{#each settings.<key>}` or `{settings.<key>|json}`) and the plugin's
    /// own code can use it.
    List,
}

/// Most items a list setting may hold.
pub const MAX_LIST_ITEMS: usize = 100;
/// Most fields one list item may have.
pub const MAX_LIST_FIELDS: usize = 16;

/// A setting value as stored in `config.toml` and sent over RPC.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SettingValue {
    Bool(bool),
    Int(i64),
    Str(String),
    List(Vec<BTreeMap<String, SettingValue>>),
}

impl std::fmt::Display for SettingValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bool(b) => write!(f, "{b}"),
            Self::Int(i) => write!(f, "{i}"),
            Self::Str(s) => f.write_str(s),
            Self::List(_) => f.write_str(&crate::template::to_json(self).to_string()),
        }
    }
}

/// One `[settings.<key>]` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingDef {
    #[serde(rename = "type")]
    pub kind: SettingKind,
    pub default: SettingValue,
    #[serde(default)]
    pub label: Option<LocalText>,
    #[serde(default)]
    pub description: Option<LocalText>,
    #[serde(default)]
    pub min: Option<i64>,
    #[serde(default)]
    pub max: Option<i64>,
    #[serde(default)]
    pub choices: Vec<String>,
    /// For a list: the fields of each item (`int`, `bool`, `string`,
    /// `secret` or `choice`).
    /// In the order the manifest lists them (the app shows them so).
    #[serde(default)]
    pub fields: indexmap::IndexMap<String, SettingDef>,
    /// For a list field: text may not be empty.
    #[serde(default)]
    pub required: bool,
    /// For a list: no two items may have the same value in this field.
    #[serde(default)]
    pub unique: Option<String>,
    /// For a list: most items (at most [`MAX_LIST_ITEMS`], the default).
    #[serde(default)]
    pub max_items: Option<usize>,
}

impl SettingDef {
    /// Check `value` against this definition, converting where it is safe
    /// (`"8080"` for a port, as typed on a command line).
    pub fn check(&self, value: &SettingValue) -> Result<SettingValue, String> {
        let int = |v: &SettingValue| match v {
            SettingValue::Int(i) => Some(*i),
            SettingValue::Str(s) => s.trim().parse().ok(),
            SettingValue::Bool(_) | SettingValue::List(_) => None,
        };
        match self.kind {
            SettingKind::Port => match int(value) {
                Some(p) if (i64::from(MIN_PLUGIN_PORT)..=65535).contains(&p) => {
                    Ok(SettingValue::Int(p))
                }
                _ => Err(format!(
                    "`{value}` is not a port between {MIN_PLUGIN_PORT} and 65535"
                )),
            },
            SettingKind::Int => {
                let i = int(value).ok_or_else(|| format!("`{value}` is not a whole number"))?;
                if self.min.is_some_and(|m| i < m) || self.max.is_some_and(|m| i > m) {
                    return Err(format!(
                        "{i} is outside {}..{}",
                        self.min.map_or(String::new(), |m| m.to_string()),
                        self.max.map_or(String::new(), |m| m.to_string())
                    ));
                }
                Ok(SettingValue::Int(i))
            }
            SettingKind::Bool => match value {
                SettingValue::Bool(b) => Ok(SettingValue::Bool(*b)),
                SettingValue::Str(s) if matches!(s.as_str(), "true" | "on" | "yes") => {
                    Ok(SettingValue::Bool(true))
                }
                SettingValue::Str(s) if matches!(s.as_str(), "false" | "off" | "no") => {
                    Ok(SettingValue::Bool(false))
                }
                _ => Err(format!("`{value}` is not true or false")),
            },
            SettingKind::String | SettingKind::Secret => {
                let s = match value {
                    SettingValue::List(_) => return Err("a list is not text".to_owned()),
                    v => v.to_string(),
                };
                if s.len() > 256 || s.chars().any(|c| c.is_control() || c == '{' || c == '}') {
                    return Err(
                        "text must be at most 256 bytes, without braces or control characters"
                            .to_owned(),
                    );
                }
                if self.required && s.trim().is_empty() {
                    return Err("this field is required".to_owned());
                }
                Ok(SettingValue::Str(s))
            }
            SettingKind::List => self.check_list(value),
            SettingKind::Choice => {
                if matches!(value, SettingValue::List(_)) {
                    return Err("a list is not one of the choices".to_owned());
                }
                let s = value.to_string();
                if self.choices.contains(&s) {
                    Ok(SettingValue::Str(s))
                } else {
                    Err(format!("`{s}` is not one of: {}", self.choices.join(", ")))
                }
            }
        }
    }
}

impl SettingDef {
    fn check_list(&self, value: &SettingValue) -> Result<SettingValue, String> {
        let SettingValue::List(items) = value else {
            return Err("expected a list of items".to_owned());
        };
        let max = self.max_items.unwrap_or(MAX_LIST_ITEMS);
        if items.len() > max {
            return Err(format!("at most {max} items"));
        }
        let mut out = Vec::with_capacity(items.len());
        for (n, item) in items.iter().enumerate() {
            let at = n + 1;
            if let Some(k) = item.keys().find(|k| !self.fields.contains_key(*k)) {
                return Err(format!("item {at}: no field `{k}`"));
            }
            let mut checked = BTreeMap::new();
            for (k, field) in &self.fields {
                let v = item.get(k).unwrap_or(&field.default);
                let v = field
                    .check(v)
                    .map_err(|e| format!("item {at}, field `{k}`: {e}"))?;
                checked.insert(k.clone(), v);
            }
            out.push(checked);
        }
        if let Some(u) = &self.unique {
            let mut seen = std::collections::BTreeSet::new();
            for item in &out {
                if let Some(v) = item.get(u)
                    && !seen.insert(v.to_string())
                {
                    return Err(format!("`{v}` is used twice in field `{u}`"));
                }
            }
        }
        Ok(SettingValue::List(out))
    }

    /// Rules on the definition itself (not on a value).
    fn check_def(&self, key: &str) -> Result<(), String> {
        if self.kind == SettingKind::Choice && self.choices.is_empty() {
            return Err(format!("setting `{key}` is a choice without choices"));
        }
        if self.min.zip(self.max).is_some_and(|(a, b)| a > b) {
            return Err(format!("setting `{key}` has min above max"));
        }
        let list_only =
            !self.fields.is_empty() || self.unique.is_some() || self.max_items.is_some();
        if self.kind != SettingKind::List && list_only {
            return Err(format!(
                "setting `{key}`: `fields`, `unique` and `max_items` are for lists"
            ));
        }
        if self.required && !matches!(self.kind, SettingKind::String | SettingKind::Secret) {
            return Err(format!("setting `{key}`: only text can be required"));
        }
        if self.kind != SettingKind::List {
            return Ok(());
        }
        if self.fields.is_empty() || self.fields.len() > MAX_LIST_FIELDS {
            return Err(format!(
                "list setting `{key}` needs 1 to {MAX_LIST_FIELDS} fields"
            ));
        }
        if self.max_items.is_some_and(|m| m == 0 || m > MAX_LIST_ITEMS) {
            return Err(format!(
                "list setting `{key}`: max_items must be 1 to {MAX_LIST_ITEMS}"
            ));
        }
        if let Some(u) = &self.unique
            && !self.fields.contains_key(u)
        {
            return Err(format!("list setting `{key}`: unique names no field `{u}`"));
        }
        for (f, def) in &self.fields {
            if !is_valid_setting_key(f) {
                return Err(format!("list setting `{key}`: invalid field name `{f}`"));
            }
            if matches!(def.kind, SettingKind::List | SettingKind::Port) {
                return Err(format!(
                    "list setting `{key}`: field `{f}` cannot be a {}",
                    if def.kind == SettingKind::List {
                        "list"
                    } else {
                        "port"
                    }
                ));
            }
            def.check_def(&format!("{key}.{f}"))?;
            // A required field's default only has to be the right type.
            let loose = SettingDef {
                required: false,
                ..def.clone()
            };
            loose
                .check(&def.default)
                .map_err(|e| format!("list setting `{key}`, field `{f}` default: {e}"))?;
        }
        Ok(())
    }
}

/// Check input definitions (an action's): the same rules as settings, but
/// a `required` text input may default to empty (the user must fill it).
pub fn check_input_defs<'a>(
    defs: impl IntoIterator<Item = (&'a String, &'a SettingDef)>,
) -> Result<(), String> {
    for (key, def) in defs {
        if !is_valid_setting_key(key) {
            return Err(format!("invalid input name `{key}`"));
        }
        if def.kind == SettingKind::List {
            return Err(format!("input `{key}` cannot be a list"));
        }
        def.check_def(key)
            .map_err(|e| e.replace("setting", "input"))?;
        let loose = SettingDef {
            required: false,
            ..def.clone()
        };
        loose
            .check(&def.default)
            .map_err(|e| format!("input `{key}` default: {e}"))?;
    }
    Ok(())
}

/// Setting keys: lowercase letters, digits and `_`, starting with a letter.
pub fn is_valid_setting_key(k: &str) -> bool {
    k.len() <= 32
        && k.starts_with(|c: char| c.is_ascii_lowercase())
        && k.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Values in effect: each definition's default, replaced by the user's
/// choice when there is one. Keys the manifest no longer defines are
/// ignored, so an update that drops a setting still loads.
pub fn resolve_settings(
    defs: &BTreeMap<String, SettingDef>,
    chosen: &BTreeMap<String, SettingValue>,
) -> Result<BTreeMap<String, SettingValue>, String> {
    let mut out = BTreeMap::new();
    for (key, def) in defs {
        if !is_valid_setting_key(key) {
            return Err(format!("invalid setting name `{key}`"));
        }
        def.check_def(key)?;
        let default = def
            .check(&def.default)
            .map_err(|e| format!("setting `{key}` default: {e}"))?;
        let value = match chosen.get(key) {
            Some(v) => def
                .check(&drop_unknown_fields(def, v))
                .map_err(|e| format!("setting `{key}` in config.toml: {e}"))?,
            None => default,
        };
        out.insert(key.clone(), value);
    }
    Ok(out)
}

/// A stored list without the fields its definition no longer has, so an
/// update that drops or renames a field still loads (like dropped settings).
fn drop_unknown_fields(def: &SettingDef, v: &SettingValue) -> SettingValue {
    match v {
        SettingValue::List(items) if def.kind == SettingKind::List => SettingValue::List(
            items
                .iter()
                .map(|i| {
                    i.iter()
                        .filter(|(k, _)| def.fields.contains_key(*k))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect()
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Replace `{settings.<key>}` in every string under `value`. Inside a
/// `ports` list a string that is only a placeholder becomes the number, so
/// `ports = ["{settings.port}"]` reads as a port; everywhere else the value
/// is put in as text. Text is replaced as values, never re-parsed as TOML.
pub fn fill_settings(
    value: &mut toml::Value,
    values: &BTreeMap<String, SettingValue>,
) -> Result<(), String> {
    fill(value, values, false)
}

/// Fill `{settings.<key>}` in `[[web]]` tables, where `port` takes a port
/// setting as a number.
pub fn fill_web_settings(
    value: &mut toml::Value,
    values: &BTreeMap<String, SettingValue>,
) -> Result<(), String> {
    match value {
        toml::Value::Array(items) => items.iter_mut().try_for_each(|item| match item {
            toml::Value::Table(t) => t
                .iter_mut()
                .try_for_each(|(k, v)| fill(v, values, k == "port")),
            other => fill(other, values, false),
        }),
        other => fill(other, values, false),
    }
}

fn fill(
    value: &mut toml::Value,
    values: &BTreeMap<String, SettingValue>,
    in_ports: bool,
) -> Result<(), String> {
    match value {
        toml::Value::String(s) => {
            if !s.contains("{settings.") {
                return Ok(());
            }
            if in_ports
                && let Some(key) = s
                    .strip_prefix("{settings.")
                    .and_then(|r| r.strip_suffix('}'))
                && let Some(SettingValue::Int(i)) = values.get(key)
            {
                *value = toml::Value::Integer(*i);
                return Ok(());
            }
            let mut out = s.clone();
            for (k, v) in values {
                let tag = format!("{{settings.{k}}}");
                if matches!(v, SettingValue::List(_)) && out.contains(&tag) {
                    return Err(format!(
                        "`{tag}` is a list; only templates can use it (`{{#each settings.{k}}}`)"
                    ));
                }
                out = out.replace(&tag, &v.to_string());
            }
            if let Some(start) = out.find("{settings.") {
                let name: String = out[start..].chars().take_while(|c| *c != '}').collect();
                return Err(format!("`{name}}}` names no setting"));
            }
            *s = out;
            Ok(())
        }
        toml::Value::Array(items) => items.iter_mut().try_for_each(|v| fill(v, values, in_ports)),
        toml::Value::Table(t) => t
            .iter_mut()
            .try_for_each(|(k, v)| fill(v, values, k == "ports" || k == "port_ranges")),
        _ => Ok(()),
    }
}

/// Port settings named anywhere in each service, by service index, so a
/// port used in arguments must also be listed in `ports` (checked for being
/// free and shown before install).
pub fn port_settings_used(
    services: &toml::Value,
    defs: &BTreeMap<String, SettingDef>,
) -> Vec<Vec<String>> {
    let Some(list) = services.as_array() else {
        return Vec::new();
    };
    list.iter()
        .map(|s| {
            let text = s.to_string();
            defs.iter()
                .filter(|(k, d)| {
                    d.kind == SettingKind::Port && text.contains(&format!("{{settings.{k}}}"))
                })
                .map(|(k, _)| k.clone())
                .collect()
        })
        .collect()
}

/// The first address in a config text (template output or environment
/// value) that would listen on every network interface: a wildcard address
/// anywhere (`0.0.0.0`, `::`, `[::]`, `::0`, `*:80`), a bare `*` after a
/// `bind`/`listen` directive, or a `listen` with only a port (nginx).
pub fn template_binds_everywhere(text: &str) -> Option<String> {
    let split =
        |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | '=' | '(' | ')');
    for line in text.lines() {
        let words: Vec<&str> = line.split(split).filter(|w| !w.is_empty()).collect();
        let directive = words
            .first()
            .map(|w| w.to_ascii_lowercase())
            .unwrap_or_default();
        let listens = directive.contains("bind") || directive.contains("listen");
        for (i, w) in words.iter().enumerate() {
            if crate::module::binds_everywhere(w) && (*w != "*" || listens) {
                return Some((*w).to_owned());
            }
            if i == 1 && directive == "listen" && w.bytes().all(|b| b.is_ascii_digit()) {
                return Some(format!("listen {w}"));
            }
        }
    }
    None
}

/// A path inside a package: relative, `/`-separated, plain names only.
pub fn is_valid_package_path(p: &str) -> bool {
    p.len() <= 128
        && p.split('/').count() <= MAX_DEPTH + 1
        && p.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        })
}

/// Rules only plugins follow (built-in modules are reviewed with the code).
pub fn check_plugin_rules(m: &Manifest) -> Result<(), String> {
    if m.api != Some(API_VERSION) {
        return Err(format!(
            "plugins must say `api = {API_VERSION}` (this build reads plugin format {API_VERSION})"
        ));
    }
    match &m.version {
        Some(v) if Version::parse(v).is_some() => {}
        Some(v) => return Err(format!("version `{v}` is not like 1.2.3")),
        None => return Err("plugins must have a `version`".to_owned()),
    }
    let official = matches!(m.origin, Origin::Plugin { official: true, .. });
    if m.id.starts_with(BUILTIN_PREFIX) && !official {
        return Err(format!(
            "ids starting with `{BUILTIN_PREFIX}` are reserved for official modules"
        ));
    }
    for p in &m.platforms {
        let ok = p.split('-').count() <= 2
            && !p.is_empty()
            && p.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'));
        if !ok {
            return Err(format!(
                "invalid platform `{p}` (use names like windows-x86_64)"
            ));
        }
    }
    for s in &m.services {
        if s.config.is_some() {
            return Err(format!(
                "service `{}`: built-in configs are not available to plugins; use [[services.files]]",
                s.name
            ));
        }
        if let Some(p) = s.ports.iter().find(|p| **p < MIN_PLUGIN_PORT) {
            return Err(format!(
                "service `{}`: port {p} is below {MIN_PLUGIN_PORT}",
                s.name
            ));
        }
        let args = s
            .args
            .iter()
            .chain(s.stop_args.iter().flatten())
            .chain(s.reload_args.iter().flatten())
            .chain(s.check_args.iter().flatten())
            .chain(s.init.iter().flat_map(|i| &i.args));
        for (k, v) in &s.env {
            if let Some(found) = template_binds_everywhere(v) {
                return Err(format!(
                    "service `{}`: environment variable {k} holds `{found}`, which would \
                     listen on every network interface; services must use 127.0.0.1",
                    s.name
                ));
            }
        }
        for a in args {
            if binds_everywhere(a) {
                return Err(format!(
                    "service `{}`: `{a}` would listen on every network interface; services \
                     must use 127.0.0.1",
                    s.name
                ));
            }
        }
    }
    for a in &m.actions {
        // Input values reach the arguments, so their defaults and choices count too
        // (the daemon checks the filled arguments again before running).
        let offered = a
            .inputs
            .values()
            .flat_map(|d| std::iter::once(d.default.to_string()).chain(d.choices.iter().cloned()));
        if let Some(arg) = a
            .args
            .iter()
            .cloned()
            .chain(offered)
            .find(|x| binds_everywhere(x))
        {
            return Err(format!(
                "action `{}`: `{arg}` would listen on every network interface; services must \
                 use 127.0.0.1",
                a.id
            ));
        }
    }
    check_code(m)
}

/// Rules for a `[code]` block: hooks named once, each with something to do.
fn check_code(m: &Manifest) -> Result<(), String> {
    let runs_actions = |c: &CodeDef| c.hooks.contains(&CodeHook::RunAction);
    if let Some(a) = m.actions.iter().find(|a| a.code)
        && !m.code.as_ref().is_some_and(runs_actions)
    {
        return Err(format!(
            "action `{}` has `code = true`, but [code] does not list the hook `run-action`",
            a.id
        ));
    }
    let Some(code) = &m.code else {
        return Ok(());
    };
    if code.hooks.is_empty() {
        return Err("[code] lists no `hooks`, so the code would never run".to_owned());
    }
    for (i, h) in code.hooks.iter().enumerate() {
        if code.hooks[..i].contains(h) {
            return Err(format!("[code] lists the hook `{}` twice", h.name()));
        }
        let code_actions = m.actions.iter().any(|a| a.code);
        let (something, missing) = match h {
            CodeHook::ValidateSettings => (!m.settings.is_empty(), "settings"),
            CodeHook::RunAction => (code_actions, "actions with `code = true`"),
            _ => (!m.services.is_empty(), "services"),
        };
        if something {
            continue;
        }
        return Err(format!(
            "[code] lists the hook `{}`, but the plugin has no {missing}",
            h.name()
        ));
    }
    if let Some(p) = code
        .programs
        .iter()
        .find(|p| !crate::registry::is_valid_name(p) || p.contains('.'))
    {
        return Err(format!("[code] program `{p}` must be a plain program name"));
    }
    let uses_access = code.hooks.iter().any(|h| h.has_access());
    if (code.connect || !code.programs.is_empty()) && !uses_access {
        return Err(
            "[code] has `programs` or `connect`, but render-files and validate-settings cannot \
             use them"
                .to_owned(),
        );
    }
    Ok(())
}

/// A plugin's secret setting values, to keep them out of text its code says.
#[derive(Clone, Default)]
pub struct Secrets(Vec<String>);

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Secrets({})", self.0.len())
    }
}

impl Secrets {
    /// The values in effect in `m`, also those inside lists.
    pub fn of(m: &Manifest) -> Self {
        let mut out = Vec::new();
        for (key, def) in &m.settings {
            match (def.kind, m.values.get(key)) {
                (SettingKind::Secret, Some(SettingValue::Str(s))) => out.push(s.clone()),
                (SettingKind::List, Some(SettingValue::List(items))) => {
                    for (field, d) in &def.fields {
                        if d.kind == SettingKind::Secret {
                            let values = items.iter().filter_map(|i| i.get(field));
                            out.extend(values.map(ToString::to_string));
                        }
                    }
                }
                _ => {}
            }
        }
        Self::new(out)
    }

    pub fn new(mut values: Vec<String>) -> Self {
        values.retain(|s| !s.is_empty());
        // Longest first: one secret may begin with another.
        values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        values.dedup();
        Self(values)
    }

    /// Text from a plugin made safe to show: secrets as `***`, one line, at
    /// most `max` characters. Secrets are found before anything is cut, so no
    /// half of one is left at the end.
    pub fn one_line(&self, text: &str, max: usize) -> String {
        let mut rest = text.trim();
        let mut out = String::new();
        let mut len = 0;
        while let Some(c) = rest.chars().next() {
            if len >= max {
                out.push('…');
                break;
            }
            if let Some(s) = self.0.iter().find(|s| rest.starts_with(s.as_str())) {
                out.push_str("***");
                len += 3;
                rest = &rest[s.len()..];
            } else {
                out.push(if c.is_control() { ' ' } else { c });
                len += 1;
                rest = &rest[c.len_utf8()..];
            }
        }
        out
    }
}

/// Whether two `{state}/...` files cannot both exist: the same path, or one
/// is a folder on the way to the other. Case is ignored, as on Windows.
pub fn paths_clash(a: &str, b: &str) -> bool {
    let (a, b) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
    let inside = |x: &str, y: &str| x.strip_prefix(y).is_some_and(|r| r.starts_with('/'));
    a == b || inside(&a, &b) || inside(&b, &a)
}

/// Folders in every service's state folder that the daemon makes.
pub const STATE_FOLDERS: &[&str] = &["{state}/logs", "{state}/temp"];

/// Check a config file the plugin's code made for service `s` before it is
/// written, like a rendered template: a plain path inside the state folder
/// that nothing else uses, and no address that listens on every interface.
/// The message may quote secrets: pass it through [`Secrets::one_line`].
pub fn check_generated(s: &ServiceTemplate, path: &str, content: &str) -> Result<(), PluginError> {
    let ok = path
        .strip_prefix("{state}/")
        .is_some_and(is_valid_package_path);
    if !ok {
        return Err(PluginError(format!(
            "the plugin's code wants to write `{path}`; paths must be like {{state}}/conf/a.conf, \
             with letters, digits, `.`, `_` and `-`"
        )));
    }
    let clash = if s.files.iter().any(|f| paths_clash(&f.dest, path)) {
        Some("a template already writes")
    } else if s.init.iter().any(|i| paths_clash(&i.creates, path)) {
        // Its existence would make the first start skip that step.
        Some("a setup step creates")
    } else if STATE_FOLDERS.iter().any(|f| f.eq_ignore_ascii_case(path)) {
        Some("is a folder of the service")
    } else {
        None
    };
    if let Some(why) = clash {
        return Err(PluginError(format!(
            "the plugin's code wants to write `{path}`, which {why}"
        )));
    }
    if let Some(found) = template_binds_everywhere(content) {
        return Err(PluginError(format!(
            "`{path}` from the plugin's code contains `{found}`, which would listen on every \
             network interface; services must use 127.0.0.1"
        )));
    }
    Ok(())
}

/// Whether a manifest's `platforms` include the one this build runs on.
pub fn runs_here(m: &Manifest) -> bool {
    let here = current_platform();
    let os = std::env::consts::OS;
    m.platforms.is_empty() || m.platforms.iter().any(|p| *p == here || p == os)
}

/// Files a plugin package holds (`plugin.toml`, README, licence, icon and
/// `templates/`), sorted; anything else is refused.
pub fn package_files(dir: &Path) -> Result<Vec<String>, PluginError> {
    Ok(package_files_inner(dir)?)
}

/// The files of a plugin folder that belong in its package, relative and
/// `/`-separated, checked against the package rules. Hidden top-level
/// entries (`.git`) are skipped; anything else unexpected is an error.
fn package_files_inner(dir: &Path) -> Result<Vec<String>, String> {
    let mut files = Vec::new();
    let mut total = 0u64;
    let entries = fs::read_dir(dir).map_err(|e| format!("reading {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("reading {}: {e}", dir.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let meta = fs::symlink_metadata(entry.path())
            .map_err(|e| format!("reading {}: {e}", entry.path().display()))?;
        if name == TEMPLATES_DIR && meta.is_dir() {
            walk(&entry.path(), TEMPLATES_DIR, 1, &mut files, &mut total)?;
        } else if TOP_LEVEL_FILES.contains(&name.as_str()) && meta.is_file() {
            add_file(&entry.path(), name, &meta, &mut files, &mut total)?;
        } else {
            return Err(format!(
                "`{name}` does not belong in a plugin (allowed: {}, templates/)",
                TOP_LEVEL_FILES.join(", ")
            ));
        }
    }
    if !files.iter().any(|f| f == PLUGIN_FILE) {
        return Err(format!("{} has no {PLUGIN_FILE}", dir.display()));
    }
    files.sort();
    Ok(files)
}

fn walk(
    dir: &Path,
    rel: &str,
    depth: usize,
    files: &mut Vec<String>,
    total: &mut u64,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err(format!("{rel} is nested too deep"));
    }
    let entries = fs::read_dir(dir).map_err(|e| format!("reading {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("reading {}: {e}", dir.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = format!("{rel}/{name}");
        if !is_valid_package_path(&path) {
            return Err(format!(
                "`{path}`: names may use letters, digits, `.`, `_` and `-` only"
            ));
        }
        let meta = fs::symlink_metadata(entry.path())
            .map_err(|e| format!("reading {}: {e}", entry.path().display()))?;
        if meta.is_dir() {
            walk(&entry.path(), &path, depth + 1, files, total)?;
        } else if meta.is_file() {
            add_file(&entry.path(), path, &meta, files, total)?;
        } else {
            return Err(format!(
                "`{path}` is a link; plugins may only hold plain files"
            ));
        }
    }
    Ok(())
}

/// Largest a package file may be, by its path in the package.
pub fn max_bytes(rel: &str) -> u64 {
    if rel == CODE_FILE {
        MAX_CODE_BYTES
    } else {
        MAX_FILE_BYTES
    }
}

fn add_file(
    path: &Path,
    rel: String,
    meta: &fs::Metadata,
    files: &mut Vec<String>,
    total: &mut u64,
) -> Result<(), String> {
    let limit = max_bytes(&rel);
    if meta.len() > limit {
        return Err(format!(
            "{} is larger than {} MiB",
            path.display(),
            limit / (1024 * 1024)
        ));
    }
    if rel != CODE_FILE {
        *total += meta.len();
    }
    if *total > MAX_TOTAL_BYTES {
        return Err("the plugin is larger than 4 MiB".to_owned());
    }
    files.push(rel);
    if files.len() > MAX_FILES {
        return Err(format!("a plugin may hold at most {MAX_FILES} files"));
    }
    Ok(())
}

/// Written next to an installed plugin: where it came from.
pub const META_FILE: &str = ".javal-env-plugin.json";
/// [`InstallMeta::source`] of plugins from the official registry.
pub const SOURCE_OFFICIAL: &str = "official";
/// [`InstallMeta::source`] of plugins installed from a local folder.
pub const SOURCE_LOCAL: &str = "local";

/// Where an installed plugin came from.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InstallMeta {
    /// `official`, `local`, or the base URL of a user-added source.
    pub source: String,
    /// The folder it was copied from (local installs).
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub installed_at: u64,
}

impl InstallMeta {
    pub fn is_official(&self) -> bool {
        self.source == SOURCE_OFFICIAL
    }
}

/// The install record in `dir`; a missing or unreadable one means a local
/// install (never official).
pub fn read_meta(dir: &Path) -> InstallMeta {
    fs::read(dir.join(META_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| InstallMeta {
            source: SOURCE_LOCAL.to_owned(),
            ..InstallMeta::default()
        })
}

/// Read and check the plugin in `dir` with the given setting values.
/// `official` allows the reserved id prefix.
pub fn load_dir(
    dir: &Path,
    chosen: &BTreeMap<String, SettingValue>,
    official: bool,
) -> Result<Manifest, PluginError> {
    Ok(load_dir_inner(dir, chosen, official)?)
}

fn load_dir_inner(
    dir: &Path,
    chosen: &BTreeMap<String, SettingValue>,
    official: bool,
) -> Result<Manifest, String> {
    let m = parse_dir(dir, chosen, official)?;
    if !runs_here(&m) {
        return Err(format!(
            "{} does not support {} (it lists {})",
            m.name,
            current_platform(),
            m.platforms.join(", ")
        ));
    }
    Ok(m)
}

/// [`load_dir`] without the platform check, for publishers: a Windows-only
/// plugin can be linted and packed anywhere.
fn parse_dir(
    dir: &Path,
    chosen: &BTreeMap<String, SettingValue>,
    official: bool,
) -> Result<Manifest, String> {
    let file = dir.join(PLUGIN_FILE);
    let text = fs::read_to_string(&file).map_err(|e| format!("reading {}: {e}", file.display()))?;
    Manifest::parse_as(
        &file.display().to_string(),
        &text,
        Origin::Plugin {
            dir: dir.to_path_buf(),
            official,
        },
        chosen,
    )
    .map_err(|e| e.to_string())
}

/// Full check of a plugin folder before it is installed or published:
/// package rules, manifest, and every template it names.
pub fn lint(dir: &Path, official: bool) -> Result<Manifest, PluginError> {
    Ok(lint_inner(dir, official)?)
}

/// Full check of a plugin folder before it is installed or published:
/// package rules, manifest, and every template it names.
fn lint_inner(dir: &Path, official: bool) -> Result<Manifest, String> {
    let files = package_files_inner(dir)?;
    let m = parse_dir(dir, &BTreeMap::new(), official)?;
    for s in &m.services {
        for f in &s.files {
            if !files.contains(&f.template) {
                return Err(format!(
                    "service `{}` names template `{}`, which is not in the plugin",
                    s.name, f.template
                ));
            }
            let text = fs::read(dir.join(&f.template))
                .map_err(|e| format!("reading {}: {e}", f.template))?;
            let Ok(text) = String::from_utf8(text) else {
                return Err(format!("template `{}` is not UTF-8 text", f.template));
            };
            check_rendered_inner(&f.template, &text, &m)?;
        }
    }
    let has_code = files.iter().any(|f| f == CODE_FILE);
    match (&m.code, has_code) {
        (Some(_), false) => {
            return Err(format!(
                "plugin.toml has a [code] block, but there is no {CODE_FILE}"
            ));
        }
        (None, true) => {
            return Err(format!(
                "{CODE_FILE} would never run: plugin.toml has no [code] block with its hooks"
            ));
        }
        (Some(_), true) => check_code_file(&dir.join(CODE_FILE))?,
        (None, false) => {}
    }
    Ok(m)
}

/// Whether the file starts like a WebAssembly component. The daemon checks
/// the rest when it compiles it.
fn check_code_file(path: &Path) -> Result<(), String> {
    use std::io::Read;
    let mut head = [0u8; 8];
    fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut head))
        .map_err(|e| format!("reading {}: {e}", path.display()))?;
    match &head {
        b"\0asm\x0d\0\x01\0" => Ok(()),
        b"\0asm\x01\0\0\0" => Err(format!(
            "{CODE_FILE} is a plain WebAssembly module, not a component; build it for \
             wasm32-wasip2"
        )),
        _ => Err(format!("{CODE_FILE} is not a WebAssembly component")),
    }
}

/// Render a template with the manifest's current settings and refuse output
/// that would listen on every interface. Run at lint, when settings change
/// and before each start, since a setting can put any value into a template.
pub fn check_rendered(name: &str, text: &str, m: &Manifest) -> Result<String, PluginError> {
    Ok(check_rendered_inner(name, text, m)?)
}

/// Render a template with the manifest's current settings and refuse output
/// that would listen on every interface. Run at lint, when settings change
/// and before each start, since a setting can put any value into a template.
fn check_rendered_inner(name: &str, text: &str, m: &Manifest) -> Result<String, String> {
    let out = crate::template::render(text, &m.settings, &m.values)
        .map_err(|e| format!("template `{name}`: {e}"))?;
    if let Some(found) = template_binds_everywhere(&out) {
        return Err(format!(
            "template `{name}` contains `{found}`, which would listen on every network \
             interface; services must use 127.0.0.1"
        ));
    }
    Ok(out)
}

/// [`check_rendered`] for every template of a plugin folder.
pub fn check_templates(dir: &Path, m: &Manifest) -> Result<(), PluginError> {
    Ok(check_templates_inner(dir, m)?)
}

/// [`check_rendered`] for every template of a plugin folder.
fn check_templates_inner(dir: &Path, m: &Manifest) -> Result<(), String> {
    for f in m.services.iter().flat_map(|s| &s.files) {
        let text = fs::read_to_string(dir.join(&f.template))
            .map_err(|e| format!("reading {}: {e}", f.template))?;
        check_rendered_inner(&f.template, &text, m)?;
    }
    Ok(())
}

/// What a module will do, for the review before install.
pub fn permissions(m: &Manifest) -> crate::rpc::PluginPermissions {
    let mut ports: Vec<u16> = m.services.iter().flat_map(|s| s.ports.clone()).collect();
    ports.sort_unstable();
    ports.dedup();
    crate::rpc::PluginPermissions {
        ports,
        binaries: m.binaries.clone(),
        services: m.services.iter().map(|s| s.name.clone()).collect(),
        keeps_running: m.services.iter().any(|s| s.outlive),
        setup_steps: m.services.iter().map(|s| s.init.len()).sum(),
        actions: m.actions.iter().map(|a| a.id.clone()).collect(),
        web: m.web.iter().map(|w| w.domain_of(m)).collect(),
        code: m
            .code
            .iter()
            .flat_map(|c| &c.hooks)
            .map(|h| h.name().to_owned())
            .collect(),
        code_programs: m.code.iter().flat_map(|c| c.programs.clone()).collect(),
        code_connects: m.code.as_ref().is_some_and(|c| c.connect),
    }
}

/// Folder of an installed plugin.
pub fn plugin_dir(paths: &Paths, id: &str) -> PathBuf {
    paths.plugins_dir().join(id)
}

/// A plugin folder that could not be loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// The folder name (normally the plugin id).
    pub id: String,
    pub message: String,
}

/// Every module: built-in ones plus the installed plugins that load and do
/// not clash with what is already there. Plugins that fail are reported,
/// not fatal, so one broken plugin cannot take the others down.
pub fn catalog(paths: &Paths, config: &Config) -> Result<(Catalog, Vec<Problem>), ModuleError> {
    let mut modules = Catalog::builtin()?.all().to_vec();
    let mut problems = Vec::new();
    let mut dirs: Vec<(String, PathBuf)> = match fs::read_dir(paths.plugins_dir()) {
        Ok(rd) => rd
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
            .filter(|(name, _)| !name.starts_with('.'))
            .collect(),
        Err(_) => Vec::new(),
    };
    dirs.sort();
    let none = BTreeMap::new();
    for (name, dir) in dirs {
        let chosen = config.module_settings.get(&name).unwrap_or(&none);
        let official = read_meta(&dir).is_official();
        let loaded = load_dir_inner(&dir, chosen, official).and_then(|m| {
            if m.id != name {
                return Err(format!("its id is `{}`, not the folder name", m.id));
            }
            let mut with = modules.clone();
            with.push(m.clone());
            Catalog::from_manifests(with).map_err(|e| e.to_string())?;
            Ok(m)
        });
        match loaded {
            Ok(m) => modules.push(m),
            Err(message) => problems.push(Problem { id: name, message }),
        }
    }
    Ok((Catalog::from_manifests(modules)?, problems))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAILPIT: &str = r#"api = 1
id = "dev.example.mailpit"
name = "Mailpit"
version = "0.1.0"
tool = "mailpit"
category = "mail"
binaries = ["mailpit"]

[description]
en = "Catches mail."
ka = "ფოსტა"

[settings.smtp_port]
type = "port"
default = 1025

[settings.verbose]
type = "bool"
default = false

[settings.mode]
type = "choice"
default = "fast"
choices = ["fast", "safe"]

[[services]]
name = "mailpit"
binary = "mailpit"
args = ["--smtp", "127.0.0.1:{settings.smtp_port}", "--mode={settings.mode}", "--db", "{state}/m.db"]
ports = ["{settings.smtp_port}", 8025]

[[services.files]]
template = "templates/extra.conf"
dest = "{state}/conf/extra.conf"

[[services.init]]
binary = "mailpit"
args = ["--init", "{state}/data"]
creates = "{state}/data"
"#;

    fn plugin(text: &str) -> Result<Manifest, ModuleError> {
        Manifest::parse_as(
            "plugin.toml",
            text,
            Origin::Plugin {
                dir: PathBuf::from("/p"),
                official: false,
            },
            &BTreeMap::new(),
        )
    }

    #[test]
    fn reserved_prefix_is_for_official_plugins_only() {
        let text = MAILPIT.replace("dev.example.mailpit", "ge.javal.env.mailpit");
        assert!(plugin(&text).is_err());
        let official = Manifest::parse_as(
            "plugin.toml",
            &text,
            Origin::Plugin {
                dir: PathBuf::from("/p"),
                official: true,
            },
            &BTreeMap::new(),
        );
        assert!(official.is_ok(), "{official:?}");
    }

    #[test]
    fn install_meta_defaults_to_local() {
        let dir = tempfile::tempdir().expect("tmp");
        assert_eq!(read_meta(dir.path()).source, SOURCE_LOCAL);
        std::fs::write(dir.path().join(META_FILE), r#"{"source":"official"}"#).expect("w");
        assert!(read_meta(dir.path()).is_official());
        std::fs::write(dir.path().join(META_FILE), "{").expect("w");
        assert!(!read_meta(dir.path()).is_official());
    }

    #[test]
    fn settings_fill_args_and_ports() {
        let m = plugin(MAILPIT).expect("valid");
        let s = &m.services[0];
        assert_eq!(s.ports, vec![1025, 8025]);
        assert_eq!(s.args[1], "127.0.0.1:1025");
        assert_eq!(s.args[2], "--mode=fast");
        assert_eq!(m.describe("ka"), "ფოსტა");
        assert_eq!(m.describe("de"), "Catches mail.");
        assert!(m.is_plugin());

        let mut chosen = BTreeMap::new();
        chosen.insert("smtp_port".to_owned(), SettingValue::Str("2525".into()));
        let m = Manifest::parse_as("p", MAILPIT, m.origin.clone(), &chosen).expect("chosen");
        assert_eq!(m.services[0].ports[0], 2525);
        assert_eq!(m.values["smtp_port"], SettingValue::Int(2525));

        for bad in [
            SettingValue::Int(80),
            SettingValue::Int(70000),
            SettingValue::Str("x".into()),
        ] {
            chosen.insert("smtp_port".to_owned(), bad);
            assert!(Manifest::parse_as("p", MAILPIT, m.origin.clone(), &chosen).is_err());
        }
    }

    #[test]
    fn port_settings_are_text_in_args_and_must_be_listed() {
        let bare = MAILPIT.replace(
            "\"--mode={settings.mode}\"",
            "\"--port\", \"{settings.smtp_port}\", \"--verbose\", \"{settings.verbose}\"",
        );
        let m = plugin(&bare).expect("bare placeholders load");
        assert!(m.services[0].args.contains(&"1025".to_owned()));
        assert!(m.services[0].args.contains(&"false".to_owned()));
        let unlisted =
            MAILPIT.replace("ports = [\"{settings.smtp_port}\", 8025]", "ports = [8025]");
        assert!(plugin(&unlisted).is_err());
    }

    #[test]
    fn wildcard_binds_are_found() {
        use crate::module::binds_everywhere;
        for bad in [
            "0.0.0.0:80",
            "[::]:80",
            "::",
            "*",
            ":8025",
            "*:8025",
            "0:8025",
            "--listen=:8025",
            "--host=*",
            "::0",
            "--bind=::0",
            "[::0]:80",
            "--bind=0.0.0.0",
        ] {
            assert!(binds_everywhere(bad), "{bad}");
        }
        for fine in [
            "127.0.0.1:8025",
            "0",
            ":memory:",
            "--threads=0",
            "localhost",
            "10:30",
        ] {
            assert!(!binds_everywhere(fine), "{fine}");
        }
        for (text, found) in [
            ("bind 0.0.0.0\n", "0.0.0.0"),
            ("bind * -::*\n", "*"),
            ("listen [::]:80;\n", "[::]:80"),
            ("listen 8080;\n", "listen 8080"),
            ("    listen 80 default_server;\n", "listen 80"),
            ("host = \"::0\"\n", "::0"),
            ("{\"Address\": \"0.0.0.0\"}", "0.0.0.0"),
            ("addr=*:9000\n", "*:9000"),
        ] {
            assert_eq!(
                template_binds_everywhere(text).as_deref(),
                Some(found),
                "{text}"
            );
        }
        for fine in [
            "bind 127.0.0.1\n",
            "listen 127.0.0.1:8080;\n",
            "add_header Access-Control-Allow-Origin *;\n",
            "include conf.d/*.conf;\n",
            "{\"Address\": \"127.0.0.1\", \"Port\": 6379}",
            "*\n",
            "time 10:30\n",
        ] {
            assert_eq!(template_binds_everywhere(fine), None, "{fine}");
        }
    }

    #[test]
    fn setting_checks() {
        let def = |kind, default| SettingDef {
            kind,
            default,
            label: None,
            description: None,
            min: Some(1),
            max: Some(8),
            choices: vec!["a".into()],
            fields: indexmap::IndexMap::new(),
            required: false,
            unique: None,
            max_items: None,
        };
        let int = def(SettingKind::Int, SettingValue::Int(4));
        assert_eq!(
            int.check(&SettingValue::Str("3".into())),
            Ok(SettingValue::Int(3))
        );
        assert!(int.check(&SettingValue::Int(9)).is_err());
        let text = def(SettingKind::String, SettingValue::Str(String::new()));
        assert!(text.check(&SettingValue::Str("a\nb".into())).is_err());
        assert!(text.check(&SettingValue::Str("{state}".into())).is_err());
        assert!(text.check(&SettingValue::Str("fine".into())).is_ok());
        let b = def(SettingKind::Bool, SettingValue::Bool(true));
        assert_eq!(
            b.check(&SettingValue::Str("off".into())),
            Ok(SettingValue::Bool(false))
        );
        let c = def(SettingKind::Choice, SettingValue::Str("a".into()));
        assert!(c.check(&SettingValue::Str("b".into())).is_err());
    }

    #[test]
    fn list_and_secret_settings() {
        let defs: BTreeMap<String, SettingDef> = toml::from_str(
            r#"
[token]
type = "secret"
default = ""

[users]
type = "list"
default = []
unique = "name"
max_items = 2

[users.fields.name]
type = "string"
default = ""
required = true

[users.fields.role]
type = "choice"
default = "read"
choices = ["read", "write"]
"#,
        )
        .expect("defs");
        let item =
            |name: &str| BTreeMap::from([("name".to_owned(), SettingValue::Str(name.into()))]);
        let chosen = BTreeMap::from([("users".to_owned(), SettingValue::List(vec![item("ann")]))]);
        let v = resolve_settings(&defs, &chosen).expect("valid");
        // Missing fields take their defaults.
        assert_eq!(
            v["users"],
            SettingValue::List(vec![BTreeMap::from([
                ("name".to_owned(), SettingValue::Str("ann".into())),
                ("role".to_owned(), SettingValue::Str("read".into())),
            ])])
        );
        let users = &defs["users"];
        for bad in [
            SettingValue::List(vec![item("ann"), item("ann")]),
            SettingValue::List(vec![item("a"), item("b"), item("c")]),
            SettingValue::List(vec![item(" ")]),
            SettingValue::List(vec![BTreeMap::from([(
                "x".to_owned(),
                SettingValue::Int(1),
            )])]),
            SettingValue::List(vec![BTreeMap::from([(
                "role".to_owned(),
                SettingValue::Str("admin".into()),
            )])]),
            SettingValue::Str("ann".into()),
        ] {
            assert!(users.check(&bad).is_err(), "{bad:?}");
        }
        assert!(
            defs["token"]
                .check(&SettingValue::List(Vec::new()))
                .is_err()
        );
        assert!(
            defs["token"]
                .check(&SettingValue::Str("a{b".into()))
                .is_err()
        );

        // A field an update dropped is ignored in what config.toml holds.
        let old = BTreeMap::from([(
            "users".to_owned(),
            SettingValue::List(vec![BTreeMap::from([
                ("name".to_owned(), SettingValue::Str("ann".into())),
                ("pass".to_owned(), SettingValue::Str("x".into())),
            ])]),
        )]);
        assert!(resolve_settings(&defs, &old).is_ok());

        // Lists in config.toml read back as lists.
        let cfg: BTreeMap<String, SettingValue> =
            toml::from_str("users = [{ name = \"ann\", role = \"write\" }]\nport = 5\n")
                .expect("toml");
        assert!(matches!(&cfg["users"], SettingValue::List(l) if l.len() == 1));
        assert_eq!(cfg["port"], SettingValue::Int(5));

        // Definition rules.
        for bad in [
            "[l]\ntype = \"list\"\ndefault = []\n",
            "[l]\ntype = \"list\"\ndefault = []\n[l.fields.p]\ntype = \"port\"\ndefault = 2000\n",
            "[l]\ntype = \"list\"\ndefault = []\nunique = \"x\"\n[l.fields.a]\ntype = \"int\"\ndefault = 1\n",
            "[l]\ntype = \"list\"\ndefault = []\nmax_items = 500\n[l.fields.a]\ntype = \"int\"\ndefault = 1\n",
            "[s]\ntype = \"string\"\ndefault = \"\"\nmax_items = 2\n",
            "[s]\ntype = \"int\"\ndefault = 1\nrequired = true\n",
            "[s]\ntype = \"string\"\ndefault = \"\"\nrequired = true\n",
        ] {
            let d: BTreeMap<String, SettingDef> = toml::from_str(bad).expect(bad);
            assert!(resolve_settings(&d, &BTreeMap::new()).is_err(), "{bad}");
        }
    }

    #[test]
    fn plugin_rules() {
        assert!(plugin(MAILPIT).is_ok());
        for bad in [
            MAILPIT.replace("api = 1\n", ""),
            MAILPIT.replace("version = \"0.1.0\"\n", ""),
            MAILPIT.replace("dev.example.mailpit", "ge.javal.env.mailpit"),
            MAILPIT.replace("127.0.0.1:{settings", "0.0.0.0:{settings"),
            MAILPIT.replace("8025]", "80]"),
            MAILPIT.replace("{settings.mode}", "{settings.nope}"),
            MAILPIT.replace("{state}/conf/extra.conf", "{state}/../x"),
            MAILPIT.replace("{state}/conf/extra.conf", "C:/x"),
            MAILPIT.replace("templates/extra.conf", "../extra.conf"),
            MAILPIT.replace("creates = \"{state}/data\"", "creates = \"/tmp/x\""),
            MAILPIT.replace(
                "binary = \"mailpit\"\nargs",
                "binary = \"mailpit\"\nconfig = \"nginx\"\nargs",
            ),
            MAILPIT.replace("default = 1025", "default = 22"),
            MAILPIT.replace("choices = [\"fast\", \"safe\"]", "choices = []"),
            MAILPIT.replace(
                "[[services.files]]",
                "[services.env]\nMP_BIND = \"0.0.0.0:1\"\n\n[[services.files]]",
            ),
            MAILPIT.replace(
                "ports = [\"{settings.smtp_port}\", 8025]",
                "ports = [\"{settings.smtp_port}\", 8025]\nport_ranges = [[80, 90]]",
            ),
            format!(
                "{MAILPIT}\n[[actions]]\nid = \"serve\"\nlabel = \"Serve\"\nbinary = \"mailpit\"\n\
                 args = [\"--listen\", \"{{input.addr}}\"]\n\n[actions.inputs.addr]\n\
                 type = \"string\"\ndefault = \"0.0.0.0:9\"\n"
            ),
        ] {
            assert!(plugin(&bad).is_err(), "{bad}");
        }
        let serve = format!(
            "{MAILPIT}\n[[actions]]\nid = \"serve\"\nlabel = \"Serve\"\nbinary = \"mailpit\"\n\
             args = [\"--listen\", \"{{input.addr}}\"]\n\n[actions.inputs.addr]\n\
             type = \"string\"\ndefault = \"127.0.0.1:9\"\n"
        );
        assert!(plugin(&serve).is_ok(), "{:?}", plugin(&serve).err());
        // Env values are not arguments: a lone `*` is fine there.
        let star = MAILPIT.replace(
            "[[services.files]]",
            "[services.env]\nMP_CORS = \"*\"\n\n[[services.files]]",
        );
        assert!(plugin(&star).is_ok());
        // Built-in modules may omit plugin fields.
        let builtin = MAILPIT
            .replace("api = 1\n", "")
            .replace("version = \"0.1.0\"\n", "");
        assert!(Manifest::parse("b", &builtin).is_ok());
    }

    #[test]
    fn code_needs_hooks_with_something_to_do() {
        let with = |code: &str| {
            plugin(&MAILPIT.replace("[description]", &format!("{code}\n[description]")))
        };
        let m = with("[code]\nhooks = [\"render-files\", \"validate-settings\"]").expect("valid");
        assert_eq!(permissions(&m).code, ["render-files", "validate-settings"]);
        for (code, why) in [
            ("[code]\nhooks = []", "never run"),
            (
                "[code]\nhooks = [\"render-files\", \"render-files\"]",
                "twice",
            ),
            ("[code]\nhooks = [\"mine-bitcoin\"]", "mine-bitcoin"),
            ("[code]\nhooks = [\"render-files\"]\nshell = true", "shell"),
        ] {
            let e = with(code).expect_err(code).to_string();
            assert!(e.contains(why), "{e}");
        }
        let bare = "api = 1\nid = \"dev.example.a\"\nname = \"A\"\nversion = \"1.0.0\"\n\
                    tool = \"a\"\ncategory = \"other\"\n[code]\nhooks = [\"render-files\"]\n";
        let e = plugin(bare).expect_err("no services").to_string();
        assert!(e.contains("has no services"), "{e}");
        let e =
            plugin(&bare.replace("render-files", "validate-settings")).expect_err("no settings");
        assert!(e.to_string().contains("has no settings"), "{e}");
    }

    #[test]
    fn code_says_what_it_may_touch() {
        let with = |code: &str| {
            plugin(&MAILPIT.replace("[description]", &format!("[code]\n{code}\n[description]")))
        };
        let m = with(
            "hooks = [\"before-start\", \"after-stop\", \"health\"]\nprograms = [\"mailpit\"]\n\
             connect = true",
        )
        .expect("valid");
        let p = permissions(&m);
        assert_eq!(p.code, ["before-start", "after-stop", "health"]);
        assert_eq!(p.code_programs, ["mailpit"]);
        assert!(p.code_connects);
        for (code, why) in [
            (
                "hooks = [\"health\"]\nprograms = [\"../sh\"]",
                "plain program name",
            ),
            (
                "hooks = [\"render-files\"]\nconnect = true",
                "cannot use them",
            ),
            ("hooks = [\"run-action\"]", "no actions with `code = true`"),
        ] {
            let e = with(code).expect_err(code).to_string();
            assert!(e.contains(why), "{e}");
        }
    }

    #[test]
    fn code_actions_have_no_program() {
        let with = |code: &str, action: &str| {
            let text = MAILPIT.replace("[description]", &format!("{code}\n[description]"));
            plugin(&format!("{text}\n[[actions]]\nid = \"do\"\n{action}\n"))
        };
        let hook = "[code]\nhooks = [\"run-action\"]";
        let m = with(hook, "code = true").expect("valid");
        assert_eq!(permissions(&m).actions, ["do"]);
        for (code, action, why) in [
            (hook, "code = true\nbinary = \"mailpit\"", "cannot have"),
            (hook, "code = true\nargs = [\"x\"]", "cannot have"),
            ("", "code = true", "does not list the hook `run-action`"),
            ("", "", "plain program name"),
        ] {
            let e = with(code, action).expect_err(action).to_string();
            assert!(e.contains(why), "{e}");
        }
    }

    #[test]
    fn generated_files_are_checked() {
        let m = plugin(MAILPIT).expect("valid");
        let check = |path: &str, text: &str| check_generated(&m.services[0], path, text);
        check("{state}/conf/users.conf", "listen 127.0.0.1:80").expect("fine");
        for path in [
            "conf/a",
            "/etc/passwd",
            "{state}",
            "{state}/",
            "{state}/../a",
            "{state}/a\\..\\b",
            "{state}/c:x",
            "{state}/.hidden",
            "{logs}/a",
        ] {
            let e = check(path, "").expect_err(path);
            assert!(e.0.contains("paths must be like"), "{e}");
        }
        let e = check("{state}/conf/EXTRA.conf", "").expect_err("template's file");
        assert!(e.0.contains("template already writes"), "{e}");
        for (path, why) in [
            ("{state}/conf", "template already writes"),
            ("{state}/conf/extra.conf/a", "template already writes"),
            ("{state}/data", "setup step creates"),
            ("{state}/data/a.conf", "setup step creates"),
            ("{state}/Logs", "folder of the service"),
        ] {
            let e = check(path, "").expect_err(path);
            assert!(e.0.contains(why), "{path}: {e}");
        }
        check("{state}/logs/a.conf", "").expect("inside it is fine");
        let e = check("{state}/a", "bind 0.0.0.0").expect_err("public");
        assert!(e.0.contains("every network interface"), "{e}");
    }

    #[test]
    fn secrets_stay_out_of_plugin_text() {
        let s = Secrets::new(
            ["hunter", "hunter22", "*", "*", ""]
                .map(str::to_owned)
                .to_vec(),
        );
        assert_eq!(s.one_line(" hunter22\nor hunter ", 100), "*** or ***");
        assert_eq!(s.one_line("a*b", 100), "a***b");
        assert_eq!(s.one_line("a\u{1b}[31mb", 100), "a [31mb");
        // Cut in the middle of a secret: nothing of it is left.
        let long = format!("{}hunter22 end", "é".repeat(8));
        assert_eq!(s.one_line(&long, 10), format!("{}***…", "é".repeat(8)));
        assert_eq!(s.one_line(&long, 8), format!("{}…", "é".repeat(8)));
        let users = MAILPIT.replace(
            "[[services]]",
            "[settings.key]\ntype = \"secret\"\ndefault = \"k1\"\n\n[[services]]",
        );
        let s = Secrets::of(&plugin(&users).expect("valid"));
        assert_eq!(s.one_line("key k1, mode fast", 100), "key ***, mode fast");
    }

    #[test]
    fn code_files_must_match_the_manifest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let write = |name: &str, bytes: &[u8]| {
            fs::write(dir.path().join(name), bytes).expect("write");
        };
        let refused = |why: &str| {
            let e = lint(dir.path(), false).expect_err(why);
            assert!(e.0.contains(why), "{e}");
        };
        fs::create_dir(dir.path().join("templates")).expect("mkdir");
        write("templates/extra.conf", b"x");
        write(PLUGIN_FILE, MAILPIT.as_bytes());
        write(CODE_FILE, b"\0asm\x0d\0\x01\0");
        refused("would never run");
        let code = MAILPIT.replace(
            "[description]",
            "[code]\nhooks = [\"render-files\"]\n[description]",
        );
        write(PLUGIN_FILE, code.as_bytes());
        lint(dir.path(), false).expect("valid");
        // Larger than other files may be, up to its own limit.
        let mut big = b"\0asm\x0d\0\x01\0".to_vec();
        big.resize(MAX_CODE_BYTES as usize, 0);
        write(CODE_FILE, &big);
        lint(dir.path(), false).expect("at the limit");
        big.push(0);
        write(CODE_FILE, &big);
        refused("larger than 8 MiB");
        write(CODE_FILE, b"\0asm\x01\0\0\0");
        refused("plain WebAssembly module");
        write(CODE_FILE, b"MZ, honestly");
        refused("not a WebAssembly component");
        fs::remove_file(dir.path().join(CODE_FILE)).expect("remove");
        refused("there is no plugin.wasm");
    }

    #[test]
    fn package_paths() {
        assert!(is_valid_package_path("templates/a.conf"));
        for bad in [
            "../a",
            "/a",
            "templates//a",
            "templates/.hidden",
            "a\\b",
            "t/a b",
        ] {
            assert!(!is_valid_package_path(bad), "{bad}");
        }
        assert!(crate::module::is_valid_state_path("{state}/conf/a.conf"));
        for bad in [
            "{state}",
            "{state}/",
            "{state}/../a",
            "{logs}/a",
            "{state}/a\\..\\b",
        ] {
            assert!(!crate::module::is_valid_state_path(bad), "{bad}");
        }
    }

    fn write_plugin(dir: &Path, text: &str) {
        fs::create_dir_all(dir.join("templates")).expect("mkdir");
        fs::write(dir.join(PLUGIN_FILE), text).expect("write");
        fs::write(
            dir.join("templates/extra.conf"),
            "port {settings.smtp_port}\n",
        )
        .expect("tmpl");
    }

    #[test]
    fn lint_and_package_files() {
        let tmp = tempfile::tempdir().expect("tmp");
        let dir = tmp.path().join("src");
        write_plugin(&dir, MAILPIT);
        fs::create_dir_all(dir.join(".git")).expect("git");
        fs::write(dir.join("templates/.DS_Store"), "x").expect("hidden");
        assert_eq!(
            package_files(&dir).expect("files"),
            vec!["plugin.toml".to_owned(), "templates/extra.conf".to_owned()]
        );
        assert_eq!(lint(&dir, false).expect("lint").id, "dev.example.mailpit");

        // A plugin for another platform lints (publishers pack anywhere) but
        // does not load here.
        let elsewhere = if cfg!(windows) { "linux" } else { "windows" };
        write_plugin(
            &dir,
            &MAILPIT.replace(
                "binaries = [\"mailpit\"]",
                &format!("binaries = [\"mailpit\"]\nplatforms = [\"{elsewhere}\"]"),
            ),
        );
        assert!(lint(&dir, false).is_ok());
        assert!(load_dir(&dir, &BTreeMap::new(), false).is_err());
        write_plugin(&dir, MAILPIT);

        fs::write(dir.join("run.sh"), "x").expect("write");
        assert!(lint(&dir, false).is_err());
        fs::remove_file(dir.join("run.sh")).expect("rm");

        fs::write(dir.join("templates/extra.conf"), "bind 0.0.0.0\n").expect("bind all");
        assert!(lint(&dir, false).is_err());

        fs::remove_file(dir.join("templates/extra.conf")).expect("rm");
        assert!(lint(&dir, false).is_err());
    }

    #[test]
    fn catalog_skips_broken_and_clashing_plugins() {
        let tmp = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(tmp.path().join("home"));
        let root = paths.plugins_dir();
        write_plugin(&root.join("dev.example.mailpit"), MAILPIT);
        // Same tool as the first one.
        write_plugin(
            &root.join("dev.example.other"),
            &MAILPIT
                .replace("dev.example.mailpit", "dev.example.other")
                .replace("binaries = [\"mailpit\"]", "binaries = [\"other\"]")
                .replace("name = \"mailpit\"", "name = \"other\""),
        );
        // Folder name does not match the id.
        write_plugin(&root.join("wrong"), MAILPIT);
        // Claims PHP's binary.
        write_plugin(
            &root.join("dev.example.php"),
            &MAILPIT
                .replace("dev.example.mailpit", "dev.example.php")
                .replace("tool = \"mailpit\"", "tool = \"phpx\"")
                .replace("binaries = [\"mailpit\"]", "binaries = [\"php\"]")
                .replace("name = \"mailpit\"", "name = \"phpx\""),
        );
        let mut config = Config::default();
        config.module_settings.insert(
            "dev.example.mailpit".into(),
            BTreeMap::from([("smtp_port".to_owned(), SettingValue::Int(2626))]),
        );
        let (catalog, problems) = catalog(&paths, &config).expect("catalog");
        let m = catalog.get("dev.example.mailpit").expect("loaded");
        assert_eq!(m.services[0].ports[0], 2626);
        let failed: Vec<&str> = problems.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            failed,
            vec!["dev.example.other", "dev.example.php", "wrong"]
        );
        assert!(catalog.get("php").is_ok());
    }
}
