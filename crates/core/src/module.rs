//! Modules: the units a user turns on and off (PHP, Nginx, MariaDB, ...).
//!
//! Each module is described by a TOML manifest. The built-in manifests live
//! in `crates/core/modules/` and are compiled in; plugins add more from
//! `<data>/plugins/<id>/plugin.toml` (see [`crate::plugin`]).
//!
//! ```toml
//! id = "ge.javal.env.php"
//! name = "PHP"
//! tool = "php"                 # registry tool and `versions/<tool>/` folder
//! category = "language"        # language | web-server | database | web-app | tool
//! description = "..."
//! homepage = "https://www.php.net/"
//! binaries = ["php", "php-cgi"] # each one gets a shim while the module is on
//!
//! [[services]]                 # long-running processes the daemon supervises
//! name = "nginx"               # unique across modules
//! binary = "nginx"             # resolved inside the selected version
//! args = ["-p", "{state}/", "-c", "{state}/conf/nginx.conf"]
//! stop_args = ["-p", "{state}/", "-s", "quit"]   # optional graceful stop
//! reload_args = ["-p", "{state}/", "-s", "reload"] # optional config reload
//! stop_event = "MySQLShutdown{pid}"   # Windows: named event that asks for a clean stop
//! reload_event = "ap{pid}_restart"    # Windows: named event that reloads (instead of reload_args)
//! check_args = ["-t"]                 # optional config test run before a reload
//! ports = [80, 443]            # checked before start
//! config = "nginx"             # built-in config the daemon renders first
//!
//! [[services.files]]           # config files rendered before every start
//! template = "templates/web.conf"   # inside the plugin folder
//! dest = "{state}/web.conf"         # always under the service's state folder
//!
//! [[services.init]]            # one-time setup before the first start
//! binary = "web"
//! args = ["--init", "{state}/data"]
//! creates = "{state}/data"     # skipped once this exists
//! ```
//!
//! Placeholders in `args`: `{version}` (the version folder), `{state}`
//! (`<data>/services/<name>`), `{logs}` (the logs folder). Plugins may also
//! use `{settings.<key>}` for their typed settings; those are filled in when
//! the manifest is loaded. Arguments are passed as a list, never through a
//! shell.
//!
//! A disabled module keeps its installed versions on disk but has no shims,
//! cannot install new versions and (from Phase 2) runs no services.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::paths::Paths;
use crate::plugin::{self, SettingDef, SettingValue};
use crate::registry::is_valid_name;

/// Prefix of first-party module ids.
pub const BUILTIN_PREFIX: &str = "ge.javal.env.";

/// Modules switched on when `config.toml` has no `[modules]` table: the
/// smallest set for a PHP site.
pub const DEFAULT_ENABLED: &[&str] = &[
    "ge.javal.env.php",
    "ge.javal.env.nginx",
    "ge.javal.env.mariadb",
];

/// File in the shims folder mapping each shim name to its tool.
pub const SHIM_MAP_FILE: &str = "shims.json";

const BUILTIN_SOURCES: &[(&str, &str)] = &[
    ("php.toml", include_str!("../modules/php.toml")),
    ("nginx.toml", include_str!("../modules/nginx.toml")),
    ("apache.toml", include_str!("../modules/apache.toml")),
    ("mariadb.toml", include_str!("../modules/mariadb.toml")),
    ("mysql.toml", include_str!("../modules/mysql.toml")),
    (
        "postgresql.toml",
        include_str!("../modules/postgresql.toml"),
    ),
    (
        "phpmyadmin.toml",
        include_str!("../modules/phpmyadmin.toml"),
    ),
];

#[derive(Debug, Error)]
pub enum ModuleError {
    #[error("invalid module manifest {file}: {message}")]
    Manifest { file: String, message: String },
    #[error("unknown module `{0}`")]
    Unknown(String),
    #[error("modules {a} and {b} both provide `{binary}`")]
    BinaryClash {
        binary: String,
        a: String,
        b: String,
    },
    #[error("modules {a} and {b} both define service `{service}`")]
    ServiceClash {
        service: String,
        a: String,
        b: String,
    },
    #[error("modules {a} and {b} both use tool `{tool}`")]
    ToolClash { tool: String, a: String, b: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Category {
    Language,
    WebServer,
    Database,
    WebApp,
    Tool,
    Cache,
    Mail,
    Storage,
    Search,
    Queue,
    Other,
}

/// Text shown to people: one string, or one per language (`en`, `ka`, ...).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LocalText {
    Plain(String),
    Translated(BTreeMap<String, String>),
}

impl Default for LocalText {
    fn default() -> Self {
        Self::Plain(String::new())
    }
}

impl LocalText {
    /// The text for `lang`, else English, else any translation.
    pub fn get(&self, lang: &str) -> &str {
        match self {
            Self::Plain(s) => s,
            Self::Translated(map) => map
                .get(lang)
                .or_else(|| map.get("en"))
                .or_else(|| map.values().next())
                .map_or("", String::as_str),
        }
    }
}

/// Where a manifest came from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Origin {
    /// Compiled into this build.
    #[default]
    Builtin,
    /// A plugin folder; templates are read from it. `official` plugins came
    /// from the official registry and may use the reserved id prefix.
    Plugin { dir: PathBuf, official: bool },
}

/// One module manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub tool: String,
    pub category: Category,
    #[serde(default)]
    pub description: LocalText,
    #[serde(default)]
    pub homepage: Option<String>,
    #[serde(default)]
    pub binaries: Vec<String>,
    /// Which of `binaries` are scripts that another command runs
    /// (`[scripts.npm]`).
    #[serde(default)]
    pub scripts: BTreeMap<String, ScriptDef>,
    #[serde(default)]
    pub services: Vec<ServiceTemplate>,
    /// Plugin format version; plugins must say `api = 1`.
    #[serde(default)]
    pub api: Option<u32>,
    /// Plugin version (not the version of the program it runs).
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    /// SPDX licence of the plugin.
    #[serde(default)]
    pub license: Option<String>,
    /// `<os>-<arch>` names it works on (`windows-x86_64`); empty means all.
    #[serde(default)]
    pub platforms: Vec<String>,
    /// Typed values the user can change; `{settings.<key>}` in services.
    #[serde(default)]
    pub settings: BTreeMap<String, SettingDef>,
    /// Commands the user can run from the app, CLI or MCP
    /// (`[[actions]]`), such as flushing a cache.
    #[serde(default)]
    pub actions: Vec<ActionDef>,
    /// Web pages its services serve (`[[web]]`), such as Mailpit's inbox,
    /// reached through the front proxy at a `.test` name of their own.
    #[serde(default)]
    pub web: Vec<WebDef>,
    /// Hooks the plugin implements in its own sandboxed code (`[code]`).
    #[serde(default)]
    pub code: Option<CodeDef>,
    #[serde(skip)]
    pub origin: Origin,
    /// Setting values in effect (defaults plus the user's choices).
    #[serde(skip)]
    pub values: BTreeMap<String, SettingValue>,
}

/// A command that is a script (`[scripts.<command>]`), such as `composer`:
/// `php composer.phar`. Run directly, without a `.cmd` file, whose rules for
/// quoting would change some arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptDef {
    /// The command that runs it: another one of this module, then of the
    /// same version, or one of another module, then of the version that the
    /// current folder asks for.
    pub run: String,
    /// Where it is in the version folder; the first that exists.
    pub files: Vec<String>,
}

impl ScriptDef {
    fn check(&self) -> Result<(), String> {
        if !is_valid_name(&self.run) || self.run.contains('.') {
            return Err(format!("invalid command `{}` to run it", self.run));
        }
        if self.files.is_empty() {
            return Err("no `files`".into());
        }
        let part_ok = |p: &str| {
            !matches!(p, "" | "." | "..")
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        };
        match self.files.iter().find(|f| !f.split('/').all(part_ok)) {
            Some(f) => Err(format!("`{f}` is not a path in the version folder")),
            None => Ok(()),
        }
    }
}

/// A plugin's own code (`[code]`): a WebAssembly component in `plugin.wasm`
/// that the daemon runs in a sandbox. For what templates cannot express.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeDef {
    /// The hooks it implements. Nothing else in it is ever called, so the
    /// manifest alone says what the code is used for.
    pub hooks: Vec<CodeHook>,
    /// Programs from the plugin's tool that the code may run.
    #[serde(default)]
    pub programs: Vec<String>,
    /// Whether the code may connect to the plugin's own ports on 127.0.0.1.
    #[serde(default)]
    pub connect: bool,
}

/// A point where the daemon calls plugin code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CodeHook {
    /// Writes a service's config files before it starts.
    RenderFiles,
    /// Accepts or refuses settings before they are saved.
    ValidateSettings,
    /// Prepares data before a service starts.
    BeforeStart,
    /// Cleans up after a service stopped.
    AfterStop,
    /// Says when a starting service is ready.
    Health,
    /// Does the work of actions with `code = true`.
    RunAction,
}

impl CodeHook {
    /// Its name in `plugin.toml` and in the review before install.
    pub fn name(self) -> &'static str {
        match self {
            Self::RenderFiles => "render-files",
            Self::ValidateSettings => "validate-settings",
            Self::BeforeStart => "before-start",
            Self::AfterStop => "after-stop",
            Self::Health => "health",
            Self::RunAction => "run-action",
        }
    }

    /// Whether it may use files, programs and connections. The others only
    /// turn settings into an answer, so that trying them has no effect.
    pub fn has_access(self) -> bool {
        !matches!(self, Self::RenderFiles | Self::ValidateSettings)
    }
}

/// Most `[[web]]` pages one module may declare.
pub const MAX_WEB: usize = 4;

/// A web page a service serves (`[[web]]`). The front proxy gives it its
/// own name, so the user opens `https://mailpit.test/` instead of
/// remembering `127.0.0.1:8025`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebDef {
    /// Host name, ending in `.test` or `.localhost`; `<tool>.test` when not
    /// given. A user site with the same name wins.
    #[serde(default)]
    pub domain: Option<String>,
    /// Service that serves it; the module's first service when not given.
    #[serde(default)]
    pub service: Option<String>,
    /// Port on `127.0.0.1`; must be one of that service's `ports`. May be
    /// `"{settings.<key>}"`.
    pub port: u16,
    #[serde(default)]
    pub label: Option<LocalText>,
}

impl WebDef {
    pub fn domain_of(&self, m: &Manifest) -> String {
        self.domain
            .clone()
            .unwrap_or_else(|| format!("{}.test", m.tool))
    }

    pub fn service_of<'a>(&'a self, m: &'a Manifest) -> Option<&'a ServiceTemplate> {
        match &self.service {
            Some(name) => m.services.iter().find(|s| &s.name == name),
            None => m.services.first(),
        }
    }
}

fn check_web(m: &Manifest) -> Result<(), String> {
    if m.web.len() > MAX_WEB {
        return Err(format!("at most {MAX_WEB} [[web]] pages"));
    }
    let mut domains = std::collections::BTreeSet::new();
    for w in &m.web {
        let domain = w.domain_of(m);
        if !crate::site::is_valid_domain(&domain) {
            return Err(format!(
                "web domain `{domain}` must be a lowercase host name ending in {}",
                crate::site::LOCAL_TLDS.join(" or ")
            ));
        }
        if !domains.insert(domain.clone()) {
            return Err(format!("web domain `{domain}` is listed twice"));
        }
        let Some(service) = w.service_of(m) else {
            return Err(format!(
                "web page {domain}: {} has no service{}",
                m.name,
                w.service
                    .as_ref()
                    .map(|s| format!(" `{s}`"))
                    .unwrap_or_default()
            ));
        };
        if !service.ports.contains(&w.port) {
            return Err(format!(
                "web page {domain}: port {} must be one of service `{}`'s ports",
                w.port, service.name
            ));
        }
        if crate::site::is_reserved_port(w.port) {
            return Err(format!(
                "web page {domain}: port {} is used by the front proxy or a web server",
                w.port
            ));
        }
    }
    Ok(())
}

/// Most actions one module may declare.
pub const MAX_ACTIONS: usize = 32;
/// How long an action may run unless it says otherwise, and at most.
pub const ACTION_TIMEOUT_SECS: u64 = 60;
pub const MAX_ACTION_TIMEOUT_SECS: u64 = 600;

/// A command a module offers the user (`[[actions]]`): a program from the
/// module's tool run with fixed arguments, some filled from typed inputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionDef {
    /// Short name, such as `flush` (letters, digits, `-`, `_`).
    pub id: String,
    #[serde(default)]
    pub label: Option<LocalText>,
    #[serde(default)]
    pub description: Option<LocalText>,
    /// Program from the module's tool version, like a service's. Left out
    /// with `code`.
    #[serde(default)]
    pub binary: String,
    /// The plugin's own code does it (hook `run-action`), not a program.
    #[serde(default)]
    pub code: bool,
    #[serde(default)]
    pub launcher: Launcher,
    /// May use `{version}`, `{state}`, `{logs}`, `{settings.<key>}` and
    /// `{input.<key>}`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Values asked for when it runs, in this order; the same types as
    /// settings, except `list`.
    #[serde(default)]
    pub inputs: indexmap::IndexMap<String, SettingDef>,
    /// The question to ask before running (for actions that delete or
    /// overwrite something). Clients must confirm; AI clients need full
    /// access.
    #[serde(default)]
    pub confirm: Option<LocalText>,
    /// Service whose state folder, environment and running version the
    /// action uses; the module's first service when not given.
    #[serde(default)]
    pub service: Option<String>,
    /// Refuse to run while that service is stopped (a client talking to
    /// it, such as `redis-cli`).
    #[serde(default)]
    pub requires_running: bool,
    /// Refuse to run while that service runs (it changes files the running
    /// program holds open, such as Elasticsearch plugins).
    #[serde(default)]
    pub requires_stopped: bool,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

impl ActionDef {
    /// The service the action belongs to, if the module has any.
    pub fn service_of<'a>(&'a self, m: &'a Manifest) -> Option<&'a ServiceTemplate> {
        match &self.service {
            Some(name) => m.services.iter().find(|s| &s.name == name),
            None => m.services.first(),
        }
    }

    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.timeout_secs.unwrap_or(ACTION_TIMEOUT_SECS))
    }
}

/// Every `{input.<key>}` in `arg`, in order.
pub fn input_tags(arg: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = arg;
    while let Some(start) = rest.find("{input.") {
        let after = &rest[start + "{input.".len()..];
        match after.find('}') {
            Some(end) => {
                out.push(&after[..end]);
                rest = &after[end + 1..];
            }
            None => break,
        }
    }
    out
}

/// A process the daemon can run for a module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceTemplate {
    pub name: String,
    pub binary: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Run `binary` with these arguments to ask the service to stop; when
    /// missing, or when it does not stop in time, the process is ended.
    #[serde(default)]
    pub stop_args: Option<Vec<String>>,
    /// Run this binary (from the same version) with `stop_args` instead of
    /// `binary`, such as `pg_ctl` for PostgreSQL.
    #[serde(default)]
    pub stop_binary: Option<String>,
    /// Windows only: name of an event the service waits on to shut down
    /// cleanly; `{pid}` is replaced with its process id.
    #[serde(default)]
    pub stop_event: Option<String>,
    /// Seconds a clean stop may take before the tree is ended (default 10,
    /// at most 600). Databases want more.
    #[serde(default)]
    pub stop_timeout_secs: Option<u64>,
    /// Run `binary` with these arguments to reload config without a restart.
    #[serde(default)]
    pub reload_args: Option<Vec<String>>,
    /// Run `binary` with these arguments to test the config before a
    /// reload; a failure keeps the old config running.
    #[serde(default)]
    pub check_args: Option<Vec<String>>,
    /// Windows only: name of an event that reloads the config; `{pid}` is
    /// replaced with the process id. Used instead of `reload_args` there.
    #[serde(default)]
    pub reload_event: Option<String>,
    #[serde(default)]
    pub ports: Vec<u16>,
    /// Name of a built-in config the daemon writes before each start.
    #[serde(default)]
    pub config: Option<String>,
    /// Keep running when the daemon exits (databases); the next daemon
    /// takes it over instead of starting it again.
    #[serde(default)]
    pub outlive: bool,
    /// Config files rendered from the plugin's templates before each start.
    #[serde(default)]
    pub files: Vec<FileTemplate>,
    /// One-time setup commands run before a start, in order.
    #[serde(default)]
    pub init: Vec<InitStep>,
    /// How `binary` is found and run: an executable (default) or a script
    /// (`.cmd`/`.bat` on Windows, such as `elasticsearch.bat`).
    #[serde(default)]
    pub launcher: Launcher,
    /// Environment variables for the service and its setup steps; values
    /// may use `{version}`, `{state}`, `{logs}` and `{settings.<key>}`.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Inclusive port ranges, such as FTP passive ports: `[[50000, 50010]]`.
    /// Merged into `ports` when the manifest is loaded.
    #[serde(default)]
    pub port_ranges: Vec<[u16; 2]>,
    /// Ports that only `port_ranges` brought in, filled when loaded.
    #[serde(skip)]
    pub range_ports: Vec<u16>,
    /// Whether the user may let it sleep until someone connects. `never` is
    /// for services that work on their own (a queue runner) or that must
    /// not stop while nobody is connected.
    #[serde(default)]
    pub on_demand: OnDemand,
}

/// Whether a service may run on demand (the user turns it on).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnDemand {
    #[default]
    Allowed,
    Never,
}

/// How a service's program is started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Launcher {
    /// `<binary>.exe` (Windows) or `<binary>`.
    #[default]
    Exe,
    /// `<binary>.cmd` or `<binary>.bat` on Windows, `<binary>.sh` or
    /// `<binary>` elsewhere. Arguments must not hold characters the command
    /// interpreter treats specially.
    Script,
}

/// Most ports one range may open.
pub const MAX_RANGE_PORTS: usize = 100;
/// Most ports one service may list, ranges included.
pub const MAX_SERVICE_PORTS: usize = 256;

/// Environment variable names a manifest may not set: they change how
/// programs are found or loaded.
const RESERVED_ENV: &[&str] = &[
    "PATH",
    "PATHEXT",
    "COMSPEC",
    "SYSTEMROOT",
    "WINDIR",
    "SYSTEMDRIVE",
    "PSMODULEPATH",
    "NODE_OPTIONS",
    "PYTHONSTARTUP",
];

/// `NAME`: letters, digits and `_`, not starting with a digit, at most 64
/// bytes, and not one that changes how programs are found or loaded.
pub fn is_valid_env_name(k: &str) -> bool {
    let upper = k.to_ascii_uppercase();
    !k.is_empty()
        && k.len() <= 64
        && !k.starts_with(|c: char| c.is_ascii_digit())
        && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !RESERVED_ENV.contains(&upper.as_str())
        && !upper.starts_with("LD_")
        && !upper.starts_with("DYLD_")
        && !upper.starts_with("JAVAL_ENV_")
}

/// An argument a script launcher can pass on safely: none of the
/// characters `cmd.exe` gives meaning to, no quotes, no control characters.
pub fn is_script_safe_arg(a: &str) -> bool {
    !a.chars().any(|c| {
        c.is_control() || matches!(c, '%' | '!' | '"' | '^' | '&' | '|' | '<' | '>' | '(' | ')')
    })
}

/// A config file a plugin ships as a template.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileTemplate {
    /// Path inside the plugin folder, such as `templates/redis.conf`.
    pub template: String,
    /// Where it goes: `{state}/...`.
    pub dest: String,
}

/// A setup command, skipped once `creates` exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitStep {
    /// Program from the same version as the service.
    pub binary: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// `{state}/...`: the step runs while this path is missing; after a
    /// successful run an empty file is written there if the step made none.
    pub creates: String,
    /// Longest the step may run (default 120 s, at most 600).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Same meaning as the service's `launcher`.
    #[serde(default)]
    pub launcher: Launcher,
}

/// Longest an init step may run when the manifest does not say.
pub const INIT_DEFAULT_TIMEOUT_SECS: u64 = 120;

/// Placeholders allowed in service arguments.
pub const PLACEHOLDERS: &[&str] = &["{version}", "{state}", "{logs}"];

/// Replace placeholders in `arg`. Paths use `/` so configs written for
/// Nginx or Apache work on Windows too.
pub fn expand_arg(arg: &str, version: &Path, state: &Path, logs: &Path) -> String {
    let slash = |p: &Path| p.to_string_lossy().replace('\\', "/");
    arg.replace("{version}", &slash(version))
        .replace("{state}", &slash(state))
        .replace("{logs}", &slash(logs))
}

/// A `{state}/...` path with no way out of the state folder.
pub fn is_valid_state_path(p: &str) -> bool {
    p.strip_prefix("{state}/").is_some_and(|rest| {
        !rest.is_empty()
            && !rest.contains(['{', '}', '\\', ':'])
            && rest
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != "..")
    })
}

/// Arguments that would make a service listen on every interface:
/// `0.0.0.0`, `[::]`, `::`, `*`, or an address with no host such as
/// `:8025`, `*:8025` or `--listen=:8025`.
pub fn binds_everywhere(arg: &str) -> bool {
    if arg.contains("0.0.0.0") || arg.contains("[::]") || arg.contains("[::0]") {
        return true;
    }
    std::iter::once(arg)
        .chain(arg.split_once('=').map(|(_, v)| v))
        .any(|v| {
            let port_only =
                |rest: &str| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
            matches!(v, "::" | "::0" | "*")
                || [":", "*:", "0:"]
                    .iter()
                    .any(|p| v.strip_prefix(p).is_some_and(port_only))
        })
}

fn check_actions(m: &Manifest) -> Result<(), String> {
    if m.actions.len() > MAX_ACTIONS {
        return Err(format!("at most {MAX_ACTIONS} actions"));
    }
    let mut ids = std::collections::BTreeSet::new();
    for a in &m.actions {
        let id = &a.id;
        if !is_valid_name(id) || id.contains('.') || id.len() > 32 {
            return Err(format!("action id `{id}` must be letters, digits, - and _"));
        }
        if !ids.insert(id) {
            return Err(format!("action `{id}` is listed twice"));
        }
        if a.code {
            if !a.binary.is_empty() || !a.args.is_empty() || a.launcher != Launcher::Exe {
                return Err(format!(
                    "action `{id}` has `code = true`, so it cannot have `binary`, `args` or \
                     `launcher`"
                ));
            }
        } else if !is_valid_name(&a.binary) || a.binary.contains('.') {
            return Err(format!(
                "action `{id}`: binary must be a plain program name"
            ));
        }
        if a.timeout_secs
            .is_some_and(|t| t == 0 || t > MAX_ACTION_TIMEOUT_SECS)
        {
            return Err(format!(
                "action `{id}`: timeout_secs must be 1 to {MAX_ACTION_TIMEOUT_SECS}"
            ));
        }
        if let Some(name) = &a.service
            && !m.services.iter().any(|s| &s.name == name)
        {
            return Err(format!("action `{id}`: {} has no service `{name}`", m.name));
        }
        let uses_state = a.args.iter().any(|x| x.contains("{state}"));
        if a.requires_running && a.requires_stopped {
            return Err(format!(
                "action `{id}` cannot have both `requires_running` and `requires_stopped`"
            ));
        }
        if (a.requires_running || a.requires_stopped || uses_state) && a.service_of(m).is_none() {
            return Err(format!(
                "action `{id}` needs a service (for `requires_running`, `requires_stopped` or \
                 `{{state}}`), and {} has none",
                m.name
            ));
        }
        plugin::check_input_defs(&a.inputs).map_err(|e| format!("action `{id}`: {e}"))?;
        for arg in &a.args {
            for k in input_tags(arg) {
                if !a.inputs.contains_key(k) {
                    return Err(format!("action `{id}`: `{{input.{k}}}` names no input"));
                }
            }
            let rest: String = a
                .inputs
                .keys()
                .fold(arg.clone(), |t, k| t.replace(&format!("{{input.{k}}}"), ""));
            if !check_placeholders(&rest) {
                return Err(format!(
                    "action `{id}`: argument `{arg}` has an unknown placeholder"
                ));
            }
            if a.launcher == Launcher::Script && !is_script_safe_arg(arg) {
                return Err(format!(
                    "action `{id}` argument `{arg}` has a character scripts cannot be given \
                     safely (% ! \" ^ & | < > ( ) or control characters)"
                ));
            }
        }
    }
    Ok(())
}

fn check_placeholders(arg: &str) -> bool {
    let mut rest = arg;
    while let Some(start) = rest.find('{') {
        let Some(len) = rest[start..].find('}') else {
            return false;
        };
        if !PLACEHOLDERS.contains(&&rest[start..=start + len]) {
            return false;
        }
        rest = &rest[start + len + 1..];
    }
    true
}

impl Manifest {
    /// Parse and validate one built-in manifest; `file` names it in errors.
    pub fn parse(file: &str, text: &str) -> Result<Self, ModuleError> {
        Self::parse_as(file, text, Origin::Builtin, &BTreeMap::new())
    }

    /// Parse and validate a manifest from `origin`, filling
    /// `{settings.<key>}` from `chosen` (the user's values; defaults for the
    /// rest). Plugins get stricter checks than built-in modules.
    pub fn parse_as(
        file: &str,
        text: &str,
        origin: Origin,
        chosen: &BTreeMap<String, SettingValue>,
    ) -> Result<Self, ModuleError> {
        let bad = |message: String| ModuleError::Manifest {
            file: file.to_owned(),
            message,
        };
        let mut table: toml::Table = toml::from_str(text).map_err(|e| bad(e.to_string()))?;
        let defs: BTreeMap<String, SettingDef> = match table.get("settings") {
            Some(v) => v
                .clone()
                .try_into()
                .map_err(|e| bad(format!("settings: {e}")))?,
            None => BTreeMap::new(),
        };
        let values = plugin::resolve_settings(&defs, chosen).map_err(bad)?;
        let port_uses = table
            .get("services")
            .map(|s| plugin::port_settings_used(s, &defs))
            .unwrap_or_default();
        if let Some(services) = table.get_mut("services") {
            plugin::fill_settings(services, &values).map_err(bad)?;
        }
        if let Some(actions) = table.get_mut("actions") {
            plugin::fill_settings(actions, &values).map_err(bad)?;
        }
        if let Some(web) = table.get_mut("web") {
            plugin::fill_web_settings(web, &values).map_err(bad)?;
        }
        let mut m: Manifest = toml::Value::Table(table)
            .try_into()
            .map_err(|e: toml::de::Error| bad(e.to_string()))?;
        m.origin = origin;
        m.values = values;
        for s in &mut m.services {
            let explicit = s.ports.clone();
            for [lo, hi] in &s.port_ranges {
                if lo > hi || usize::from(hi - lo) >= MAX_RANGE_PORTS {
                    return Err(bad(format!(
                        "service `{}`: port range {lo}-{hi} must go up and hold at most \
                         {MAX_RANGE_PORTS} ports",
                        s.name
                    )));
                }
                s.ports.extend(*lo..=*hi);
                s.range_ports
                    .extend((*lo..=*hi).filter(|p| !explicit.contains(p)));
            }
            s.range_ports.sort_unstable();
            s.range_ports.dedup();
            let mut seen = std::collections::BTreeSet::new();
            s.ports.retain(|p| seen.insert(*p));
            if s.ports.len() > MAX_SERVICE_PORTS {
                return Err(bad(format!(
                    "service `{}` lists more than {MAX_SERVICE_PORTS} ports",
                    s.name
                )));
            }
        }
        for (s, keys) in m.services.iter().zip(&port_uses) {
            for k in keys {
                if let Some(SettingValue::Int(p)) = m.values.get(k)
                    && !s.ports.iter().any(|x| i64::from(*x) == *p)
                {
                    return Err(bad(format!(
                        "service `{}` uses port setting `{k}`, so `ports` must list \
                         \"{{settings.{k}}}\"",
                        s.name
                    )));
                }
            }
        }
        if !is_valid_id(&m.id) {
            return Err(bad(format!("invalid id `{}`", m.id)));
        }
        if m.name.trim().is_empty() {
            return Err(bad("name is empty".into()));
        }
        if !is_valid_name(&m.tool) {
            return Err(bad(format!("invalid tool `{}`", m.tool)));
        }
        let mut seen = std::collections::BTreeSet::new();
        for b in &m.binaries {
            if !is_valid_name(b) || b.contains('.') {
                return Err(bad(format!("invalid binary name `{b}`")));
            }
            if !seen.insert(b.to_ascii_lowercase()) {
                return Err(bad(format!("binary `{b}` is listed twice")));
            }
        }
        for (name, script) in &m.scripts {
            if !m.binaries.contains(name) {
                return Err(bad(format!("script `{name}` is not in `binaries`")));
            }
            if m.scripts.contains_key(&script.run) {
                return Err(bad(format!("script `{name}` is run by another script")));
            }
            script
                .check()
                .map_err(|e| bad(format!("script `{name}`: {e}")))?;
        }
        if let Some(h) = &m.homepage
            && !h.starts_with("https://")
        {
            return Err(bad(format!("homepage `{h}` must use https")));
        }
        let mut names = std::collections::BTreeSet::new();
        for s in &m.services {
            if !is_valid_name(&s.name) || s.name.contains('.') {
                return Err(bad(format!("invalid service name `{}`", s.name)));
            }
            if let Some(e) = &s.stop_event
                && !is_valid_stop_event(e)
            {
                return Err(bad(format!(
                    "service `{}` stop_event `{e}` must contain {{pid}} and only letters, digits and `_`",
                    s.name
                )));
            }
            if let Some(e) = &s.reload_event
                && !is_valid_stop_event(e)
            {
                return Err(bad(format!(
                    "service `{}` reload_event `{e}` must contain {{pid}} and only letters, digits and `_`",
                    s.name
                )));
            }
            if s.stop_timeout_secs.is_some_and(|t| t == 0 || t > 600) {
                return Err(bad(format!(
                    "service `{}` stop_timeout_secs must be 1-600",
                    s.name
                )));
            }
            if s.name.starts_with("php-") {
                return Err(bad(format!(
                    "service name `{}` is reserved for PHP pools",
                    s.name
                )));
            }
            if !names.insert(s.name.clone()) {
                return Err(bad(format!("service `{}` is listed twice", s.name)));
            }
            if !is_valid_name(&s.binary) || s.binary.contains('.') {
                return Err(bad(format!("invalid service binary `{}`", s.binary)));
            }
            if let Some(b) = &s.stop_binary {
                if !is_valid_name(b) || b.contains('.') {
                    return Err(bad(format!("invalid stop binary `{b}`")));
                }
                if s.stop_args.is_none() {
                    return Err(bad(format!(
                        "service `{}` has stop_binary but no stop_args",
                        s.name
                    )));
                }
            }
            let all_args = s
                .args
                .iter()
                .chain(s.stop_args.iter().flatten())
                .chain(s.reload_args.iter().flatten())
                .chain(s.check_args.iter().flatten());
            for a in all_args {
                if !check_placeholders(a) {
                    return Err(bad(format!(
                        "service `{}` argument `{a}` uses an unknown placeholder",
                        s.name
                    )));
                }
            }
            if s.ports.contains(&0) {
                return Err(bad(format!("service `{}` lists port 0", s.name)));
            }
            for f in &s.files {
                if !is_valid_state_path(&f.dest) {
                    return Err(bad(format!(
                        "service `{}` file dest `{}` must be `{{state}}/<path>`",
                        s.name, f.dest
                    )));
                }
                if !plugin::is_valid_package_path(&f.template) {
                    return Err(bad(format!(
                        "service `{}` template `{}` must be a relative path inside the plugin",
                        s.name, f.template
                    )));
                }
            }
            for step in &s.init {
                if !is_valid_name(&step.binary) || step.binary.contains('.') {
                    return Err(bad(format!("invalid init binary `{}`", step.binary)));
                }
                if !is_valid_state_path(&step.creates) {
                    return Err(bad(format!(
                        "service `{}` init `creates` must be `{{state}}/<path>`",
                        s.name
                    )));
                }
                if step.timeout_secs.is_some_and(|t| t == 0 || t > 600) {
                    return Err(bad(format!(
                        "service `{}` init timeout_secs must be 1-600",
                        s.name
                    )));
                }
                if let Some(a) = step.args.iter().find(|a| !check_placeholders(a)) {
                    return Err(bad(format!(
                        "service `{}` init argument `{a}` uses an unknown placeholder",
                        s.name
                    )));
                }
                if step.launcher == Launcher::Script
                    && let Some(a) = step.args.iter().find(|a| !is_script_safe_arg(a))
                {
                    return Err(bad(format!(
                        "service `{}` init argument `{a}` has a character scripts cannot be \
                         given safely (% ! \" ^ & | < > ( ) or control characters)",
                        s.name
                    )));
                }
            }
            if s.launcher == Launcher::Script {
                // Stop, reload and check commands run `binary` too.
                let script_args = s
                    .args
                    .iter()
                    .chain(s.reload_args.iter().flatten())
                    .chain(s.check_args.iter().flatten())
                    .chain(
                        s.stop_args
                            .iter()
                            .flatten()
                            .filter(|_| s.stop_binary.is_none()),
                    );
                for a in script_args {
                    if !is_script_safe_arg(a) {
                        return Err(bad(format!(
                            "service `{}` argument `{a}` has a character scripts cannot be \
                             given safely (% ! \" ^ & | < > ( ) or control characters)",
                            s.name
                        )));
                    }
                }
            }
            for (k, v) in &s.env {
                if !is_valid_env_name(k) {
                    return Err(bad(format!(
                        "service `{}`: `{k}` cannot be set (letters, digits and _, and not \
                         PATH or other variables that change how programs load)",
                        s.name
                    )));
                }
                if v.len() > 4096 || v.chars().any(char::is_control) || !check_placeholders(v) {
                    return Err(bad(format!(
                        "service `{}`: value of `{k}` is too long, has control characters or \
                         an unknown placeholder",
                        s.name
                    )));
                }
            }
        }
        check_actions(&m).map_err(bad)?;
        check_web(&m).map_err(bad)?;
        if let Origin::Plugin { .. } = m.origin {
            plugin::check_plugin_rules(&m).map_err(bad)?;
        } else if m.code.is_some() {
            return Err(bad("only plugins may have a [code] block".to_owned()));
        }
        Ok(m)
    }

    /// The description in `lang`, falling back to English.
    pub fn describe(&self, lang: &str) -> &str {
        self.description.get(lang)
    }

    /// Whether this module came from a plugin.
    pub fn is_plugin(&self) -> bool {
        matches!(self.origin, Origin::Plugin { .. })
    }

    /// `php` for `ge.javal.env.php`; the full id for other publishers.
    pub fn short_name(&self) -> &str {
        self.id.strip_prefix(BUILTIN_PREFIX).unwrap_or(&self.id)
    }
}

/// Reverse-DNS style: lowercase letters, digits, `-`, at least two dots.
/// A per-process event name such as `MySQLShutdown{pid}`: it must name the
/// service's own pid and cannot reach a `Global\` or other namespace.
pub fn is_valid_stop_event(e: &str) -> bool {
    e.matches("{pid}").count() == 1
        && e.len() <= 64
        && e.replace("{pid}", "")
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub fn is_valid_id(id: &str) -> bool {
    id.len() <= 128
        && id.split('.').count() >= 3
        && id.split('.').all(|part| {
            !part.is_empty()
                && !part.starts_with('-')
                && part
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
}

/// All known modules, sorted by id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Catalog {
    modules: Vec<Manifest>,
}

impl Catalog {
    /// The first-party modules shipped with this build. Unit tests keep
    /// them valid; the error path exists so a bad edit cannot panic.
    pub fn builtin() -> Result<Self, ModuleError> {
        let manifests = BUILTIN_SOURCES
            .iter()
            .map(|(file, text)| Manifest::parse(file, text))
            .collect::<Result<Vec<_>, _>>()?;
        Self::from_manifests(manifests)
    }

    /// Build a catalog, refusing two modules that claim the same tool or
    /// binary (a shim can only point at one tool).
    pub fn from_manifests(mut modules: Vec<Manifest>) -> Result<Self, ModuleError> {
        modules.sort_by(|a, b| a.id.cmp(&b.id));
        let mut services: BTreeMap<&str, &str> = BTreeMap::new();
        for m in &modules {
            for s in &m.services {
                if let Some(other) = services.insert(&s.name, &m.id) {
                    return Err(ModuleError::ServiceClash {
                        service: s.name.clone(),
                        a: other.to_owned(),
                        b: m.id.clone(),
                    });
                }
            }
        }
        let mut tools: BTreeMap<&str, &str> = BTreeMap::new();
        let mut binaries: BTreeMap<String, &str> = BTreeMap::new();
        for m in &modules {
            if let Some(other) = tools.insert(&m.tool, &m.id) {
                return Err(ModuleError::ToolClash {
                    tool: m.tool.clone(),
                    a: other.to_owned(),
                    b: m.id.clone(),
                });
            }
            for b in &m.binaries {
                if let Some(other) = binaries.insert(b.to_ascii_lowercase(), &m.id) {
                    return Err(ModuleError::BinaryClash {
                        binary: b.clone(),
                        a: other.to_owned(),
                        b: m.id.clone(),
                    });
                }
            }
        }
        Ok(Self { modules })
    }

    pub fn all(&self) -> &[Manifest] {
        &self.modules
    }

    /// Find by full id (`ge.javal.env.php`) or short name (`php`).
    pub fn get(&self, name: &str) -> Result<&Manifest, ModuleError> {
        let name = name.trim().to_ascii_lowercase();
        self.modules
            .iter()
            .find(|m| m.id == name || m.short_name() == name)
            .ok_or(ModuleError::Unknown(name))
    }

    /// The module that owns `tool`.
    pub fn for_tool(&self, tool: &str) -> Option<&Manifest> {
        self.modules.iter().find(|m| m.tool == tool)
    }

    /// Find a service by name, with the module that owns it.
    pub fn service(&self, name: &str) -> Option<(&Manifest, &ServiceTemplate)> {
        self.modules
            .iter()
            .find_map(|m| m.services.iter().find(|s| s.name == name).map(|s| (m, s)))
    }

    /// The tool that provides `binary` (any module, enabled or not).
    pub fn tool_for_binary(&self, binary: &str) -> Option<&str> {
        let binary = binary.to_ascii_lowercase();
        self.modules
            .iter()
            .find(|m| m.binaries.iter().any(|b| b.to_ascii_lowercase() == binary))
            .map(|m| m.tool.as_str())
    }
}

/// What a shim runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShimTarget {
    /// The tool whose version holds it.
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<ScriptDef>,
}

/// Shim name to its target, written by the daemon next to the shims.
pub type ShimMap = BTreeMap<String, ShimTarget>;

pub fn shim_map_path(paths: &Paths) -> PathBuf {
    paths.shims_dir().join(SHIM_MAP_FILE)
}

/// Read the shim map; a missing or unreadable file gives an empty map so a
/// shim still works for tools whose binary has the tool's own name.
pub fn read_shim_map(path: &Path) -> ShimMap {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_manifests_are_valid_and_distinct() {
        let c = Catalog::builtin().expect("built-in manifests");
        assert_eq!(c.all().len(), BUILTIN_SOURCES.len());
        for id in DEFAULT_ENABLED {
            assert!(c.get(id).is_ok(), "{id}");
        }
        for m in c.all() {
            assert!(m.id.starts_with(BUILTIN_PREFIX), "{}", m.id);
        }
        assert_eq!(c.get("php").expect("php").tool, "php");
        assert_eq!(c.get("ge.javal.env.mysql").expect("mysql").tool, "mysql");
        assert_eq!(c.tool_for_binary("mysqld"), Some("mysql"));
        assert_eq!(c.tool_for_binary("PHP-CGI"), Some("php"));
        assert_eq!(c.tool_for_binary("mariadbd"), Some("mariadb"));
        assert!(c.get("nope").is_err());
    }

    #[test]
    fn manifest_validation() {
        let ok = r#"id = "com.example.redis"
name = "Redis"
tool = "redis"
category = "database"
binaries = ["redis-server", "redis-cli"]"#;
        let m = Manifest::parse("redis.toml", ok).expect("valid");
        assert_eq!(m.short_name(), "com.example.redis");

        for bad in [
            ok.replace("com.example.redis", "redis"),
            ok.replace("com.example.redis", "Com.Example.Redis"),
            ok.replace("\"redis\"\n", "\"../redis\"\n"),
            ok.replace("\"redis-cli\"", "\"redis-server\""),
            ok.replace("\"redis-cli\"", "\"redis.exe\""),
            ok.replace("database", "daemon"),
            format!("{ok}\nhomepage = \"http://x.test\""),
            format!("{ok}\nunknown = 1"),
        ] {
            assert!(Manifest::parse("bad.toml", &bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn stop_event_names_are_checked() {
        assert!(is_valid_stop_event("MySQLShutdown{pid}"));
        assert!(!is_valid_stop_event("MySQLShutdown"));
        assert!(!is_valid_stop_event("Global\\Other{pid}"));
        assert!(!is_valid_stop_event("A{PID}"));
        assert!(!is_valid_stop_event("{pid}{pid}"));
    }

    #[test]
    fn services_parse_and_expand() {
        let text = r#"id = "com.example.web"
name = "Web"
tool = "web"
category = "web-server"
[[services]]
name = "web"
binary = "web"
args = ["-c", "{state}/conf/web.conf", "--root={version}"]
stop_args = ["-s", "quit"]
ports = [8080]
"#;
        let m = Manifest::parse("web.toml", text).expect("valid");
        let s = &m.services[0];
        assert_eq!(s.ports, vec![8080]);
        let ctl = text.replace("ports = [8080]", "stop_binary = \"webctl\"\nports = [8080]");
        let m2 = Manifest::parse("web.toml", &ctl).expect("stop_binary");
        assert_eq!(m2.services[0].stop_binary.as_deref(), Some("webctl"));
        let ev = text.replace(
            "ports = [8080]",
            "reload_event = \"web{pid}_reload\"\nports = [8080]",
        );
        let m3 = Manifest::parse("web.toml", &ev).expect("reload_event");
        assert_eq!(
            m3.services[0].reload_event.as_deref(),
            Some("web{pid}_reload")
        );
        let got = expand_arg(
            &s.args[1],
            Path::new("/v/web/1.0"),
            Path::new("C:\\data\\services\\web"),
            Path::new("/logs"),
        );
        assert_eq!(got, "C:/data/services/web/conf/web.conf");
        for bad in [
            text.replace("{state}/conf", "{home}/conf"),
            text.replace("{state}/conf", "{state/conf"),
            text.replace("8080", "0"),
            text.replace("name = \"web\"\nbinary", "name = \"we b\"\nbinary"),
            text.replace("stop_args = [\"-s\", \"quit\"]", "stop_binary = \"webctl\""),
            text.replace(
                "ports = [8080]",
                "stop_binary = \"../evil\"\nports = [8080]",
            ),
            text.replace(
                "ports = [8080]",
                "reload_event = \"Global\\\\x{pid}\"\nports = [8080]",
            ),
            text.replace(
                "ports = [8080]",
                "reload_event = \"reload\"\nports = [8080]",
            ),
        ] {
            assert!(Manifest::parse("bad.toml", &bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn launchers_env_and_port_ranges() {
        let text = r#"id = "com.example.search"
name = "Search"
tool = "search"
category = "database"
[[services]]
name = "search"
binary = "search"
launcher = "script"
args = ["-Epath.data={state}/data"]
ports = [9200]
port_ranges = [[9300, 9302], [9301, 9305]]
[services.env]
SEARCH_HOME = "{version}"
SEARCH_JAVA_OPTS = "-Xms512m -Xmx512m"
[[services.init]]
binary = "search-setup"
launcher = "script"
args = ["--dir", "{state}/data"]
creates = "{state}/data"
"#;
        let m = Manifest::parse("search.toml", text).expect("valid");
        let s = &m.services[0];
        assert_eq!(s.launcher, Launcher::Script);
        assert_eq!(s.init[0].launcher, Launcher::Script);
        assert_eq!(s.ports, vec![9200, 9300, 9301, 9302, 9303, 9304, 9305]);
        assert_eq!(s.range_ports, vec![9300, 9301, 9302, 9303, 9304, 9305]);
        assert_eq!(s.env["SEARCH_HOME"], "{version}");
        let exe = Manifest::parse("e.toml", &text.replace("launcher = \"script\"\n", ""))
            .expect("exe default");
        assert_eq!(exe.services[0].launcher, Launcher::Exe);
        for bad in [
            text.replace("[9300, 9302]", "[9302, 9300]"),
            text.replace("[9300, 9302]", "[9000, 9100]"),
            text.replace("[9300, 9302]", "[0, 2]"),
            text.replace("SEARCH_HOME", "PATH"),
            text.replace("SEARCH_HOME", "path"),
            text.replace("SEARCH_HOME", "LD_PRELOAD"),
            text.replace("SEARCH_HOME", "JAVAL_ENV_X"),
            text.replace("SEARCH_HOME", "1BAD"),
            text.replace("SEARCH_HOME", "A=B"),
            text.replace("\"{version}\"", "\"{home}\""),
            text.replace("\"{version}\"", "\"a\\nb\""),
            text.replace("-Epath.data", "%PATH%-Epath.data"),
            text.replace("-Epath.data", "a&b"),
            text.replace("\"--dir\"", "\"--dir|x\""),
            text.replace("\"--dir\"", "\"x\\\"y\""),
            text.replace(
                "version}\"\n",
                &format!("version}}{}\"\n", "x".repeat(4100)),
            ),
        ] {
            assert!(Manifest::parse("bad.toml", &bad).is_err(), "{bad}");
        }
        // The same characters are fine for an exe launcher.
        let exe_args = text
            .replace("launcher = \"script\"\n", "")
            .replace("-Epath.data", "a&b");
        assert!(Manifest::parse("ok.toml", &exe_args).is_ok());
    }

    #[test]
    fn web_pages() {
        let text = r#"id = "com.example.mail"
name = "Mail"
tool = "mail"
category = "mail"
[settings.ui]
type = "port"
default = 8025
[[services]]
name = "mail"
binary = "mail"
args = ["--listen", "127.0.0.1:{settings.ui}"]
ports = [1025, "{settings.ui}"]
[[web]]
port = "{settings.ui}"
"#;
        let m = Manifest::parse("mail.toml", text).expect("valid");
        assert_eq!(m.web[0].port, 8025);
        // Only a page's `port` becomes a number; an env value named `port`
        // stays text.
        let env = Manifest::parse(
            "mail.toml",
            &text.replace(
                "[[web]]\n",
                "[services.env]\nport = \"{settings.ui}\"\n[[web]]\n",
            ),
        )
        .expect("env port");
        assert_eq!(env.services[0].env["port"], "8025");
        assert_eq!(m.web[0].domain_of(&m), "mail.test");
        assert_eq!(
            m.web[0].service_of(&m).map(|s| s.name.as_str()),
            Some("mail")
        );
        let named = Manifest::parse(
            "mail.toml",
            &text.replace(
                "[[web]]\n",
                "[[web]]\ndomain = \"inbox.mail.test\"\nservice = \"mail\"\n",
            ),
        )
        .expect("named");
        assert_eq!(named.web[0].domain_of(&named), "inbox.mail.test");
        for bad in [
            text.replace("port = \"{settings.ui}\"", "port = 9999"),
            text.replace("[[web]]\n", "[[web]]\ndomain = \"mail.com\"\n"),
            text.replace("[[web]]\n", "[[web]]\nservice = \"other\"\n"),
            text.replace("[[web]]\n", "[[web]]\nhost = \"x\"\n"),
            format!("{text}[[web]]\nport = 1025\n"),
            text.replace("1025, ", "1025, 443, ")
                .replace("port = \"{settings.ui}\"\n", "port = 443\n"),
        ] {
            assert!(Manifest::parse("bad.toml", &bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn port_ranges_take_settings() {
        let text = r#"id = "com.example.ftp"
name = "FTP"
tool = "ftp"
category = "other"
[settings.low]
type = "port"
default = 21100
[settings.high]
type = "port"
default = 21102
[[services]]
name = "ftp"
binary = "ftp"
args = ["--passive={settings.low}-{settings.high}"]
ports = [2121]
port_ranges = [["{settings.low}", "{settings.high}"]]
"#;
        let m = Manifest::parse("ftp.toml", text).expect("valid");
        assert_eq!(m.services[0].ports, vec![2121, 21100, 21101, 21102]);
        // A listed port inside a range is still waited on at start.
        let inside = text.replace("ports = [2121]", "ports = [21101]");
        let m2 = Manifest::parse("ftp.toml", &inside).expect("inside");
        assert_eq!(m2.services[0].ports, vec![21101, 21100, 21102]);
        assert_eq!(m2.services[0].range_ports, vec![21100, 21102]);
        let chosen = BTreeMap::from([("high".to_owned(), SettingValue::Int(21101))]);
        let m = Manifest::parse_as("ftp.toml", text, Origin::Builtin, &chosen).expect("chosen");
        assert_eq!(m.services[0].ports, vec![2121, 21100, 21101]);
        let chosen = BTreeMap::from([("high".to_owned(), SettingValue::Int(21000))]);
        assert!(Manifest::parse_as("ftp.toml", text, Origin::Builtin, &chosen).is_err());
    }

    #[test]
    fn env_names_and_script_args() {
        assert!(is_valid_env_name("ES_HOME"));
        assert!(is_valid_env_name("_x1"));
        for bad in [
            "",
            "1A",
            "A-B",
            "A B",
            "Path",
            "COMSPEC",
            "LD_LIBRARY_PATH",
            "DYLD_X",
            "JAVAL_ENV_DATA",
        ] {
            assert!(!is_valid_env_name(bad), "{bad}");
        }
        assert!(is_script_safe_arg("-Ehttp.port=9200"));
        assert!(is_script_safe_arg("C:/data/x y/conf"));
        for bad in [
            "%PATH%", "a!b", "a\"b", "a^b", "a&b", "a|b", "a<b", "a>b", "(a)", "a\nb",
        ] {
            assert!(!is_script_safe_arg(bad), "{bad}");
        }
    }

    #[test]
    fn actions_are_checked() {
        let text = r#"id = "com.example.kv"
name = "KV"
tool = "kv"
category = "cache"
[settings.port]
type = "port"
default = 6400
[[services]]
name = "kv"
binary = "kv-server"
ports = ["{settings.port}"]
[[actions]]
id = "flush"
binary = "kv-cli"
args = ["-p", "{settings.port}", "flush", "{input.db}"]
confirm = "Delete every key?"
requires_running = true
[actions.inputs.db]
type = "int"
default = 0
min = 0
max = 15
[[actions]]
id = "info"
binary = "kv-cli"
args = ["--dir", "{state}", "info"]
"#;
        let m = Manifest::parse("kv.toml", text).expect("valid");
        assert_eq!(m.actions.len(), 2);
        assert_eq!(m.actions[0].args[1], "6400", "settings are filled in");
        assert_eq!(
            m.actions[0].service_of(&m).map(|s| s.name.as_str()),
            Some("kv")
        );
        assert_eq!(input_tags("a{input.x}b{input.y}"), ["x", "y"]);
        for bad in [
            text.replace("id = \"info\"", "id = \"flush\""),
            text.replace("id = \"info\"", "id = \"in fo\""),
            text.replace(
                "binary = \"kv-cli\"\nargs = [\"--dir\"",
                "binary = \"../kv\"\nargs = [\"--dir\"",
            ),
            text.replace("{input.db}", "{input.nope}"),
            text.replace("\"info\"]", "\"{home}\"]"),
            text.replace(
                "type = \"int\"\ndefault = 0",
                "type = \"list\"\ndefault = []",
            ),
            text.replace("default = 0\nmin = 0", "default = 99\nmin = 0"),
            text.replace(
                "requires_running = true",
                "requires_running = true\nservice = \"other\"",
            ),
            text.replace("requires_running = true", "timeout_secs = 0"),
            text.replace(
                "requires_running = true",
                "requires_running = true\nrequires_stopped = true",
            ),
            text.replace(
                "[[actions]]\nid = \"info\"",
                "[[actions]]\nid = \"info\"\nlauncher = \"script\"",
            )
            .replace("\"info\"]", "\"a&b\"]"),
        ] {
            assert!(Manifest::parse("bad.toml", &bad).is_err(), "{bad}");
        }
        // Without a service, {state} and requires_running have nothing to use.
        let lone = r#"id = "com.example.tool"
name = "Tool"
tool = "tool"
category = "tool"
[[actions]]
id = "go"
binary = "tool"
args = ["{state}"]
"#;
        assert!(Manifest::parse("t.toml", lone).is_err());
        assert!(Manifest::parse("t.toml", &lone.replace("{state}", "{version}")).is_ok());
    }

    #[test]
    fn clashes_are_refused() {
        let a = Manifest::parse(
            "a",
            "id = \"a.b.one\"\nname = \"One\"\ntool = \"one\"\ncategory = \"tool\"\nbinaries = [\"x\"]",
        )
        .expect("a");
        let mut b = a.clone();
        b.id = "a.b.two".into();
        b.tool = "two".into();
        assert!(matches!(
            Catalog::from_manifests(vec![a.clone(), b.clone()]),
            Err(ModuleError::BinaryClash { .. })
        ));
        b.binaries = vec!["y".into()];
        b.tool = "one".into();
        assert!(matches!(
            Catalog::from_manifests(vec![a, b]),
            Err(ModuleError::ToolClash { .. })
        ));
    }

    #[test]
    fn scripts_are_checked() {
        let with = |scripts: &str| {
            Manifest::parse(
                "t",
                &format!(
                    "id = \"a.b.js\"\nname = \"JS\"\ntool = \"js\"\ncategory = \"language\"\n\
                     binaries = [\"js\", \"pack\", \"px\"]\n{scripts}"
                ),
            )
            .map_err(|e| e.to_string())
        };
        let m = with("[scripts.pack]\nrun = \"js\"\nfiles = [\"lib/pack/cli.js\", \"cli.js\"]")
            .expect("valid");
        assert_eq!(m.scripts["pack"].run, "js");
        for (bad, why) in [
            (
                "[scripts.none]\nrun = \"js\"\nfiles = [\"a\"]",
                "not in `binaries`",
            ),
            (
                "[scripts.pack]\nrun = \"../js\"\nfiles = [\"a\"]",
                "invalid command",
            ),
            ("[scripts.pack]\nrun = \"js\"\nfiles = []", "no `files`"),
            (
                "[scripts.pack]\nrun = \"js\"\nfiles = [\"../a\"]",
                "not a path",
            ),
            (
                "[scripts.pack]\nrun = \"js\"\nfiles = [\"/a\"]",
                "not a path",
            ),
            (
                "[scripts.pack]\nrun = \"js\"\nfiles = [\"C:\\\\a\"]",
                "not a path",
            ),
            (
                "[scripts.pack]\nrun = \"px\"\nfiles = [\"a\"]\n[scripts.px]\nrun = \"js\"\nfiles = [\"b\"]",
                "another script",
            ),
        ] {
            let e = with(bad).expect_err(bad);
            assert!(e.contains(why), "{e}");
        }
    }

    #[test]
    fn shim_map_missing_is_empty() {
        let dir = tempfile::tempdir().expect("tmp");
        assert!(read_shim_map(&dir.path().join("none.json")).is_empty());
        std::fs::write(dir.path().join("m.json"), r#"{"mysqld":{"tool":"mysql"}}"#).expect("write");
        assert_eq!(
            read_shim_map(&dir.path().join("m.json"))["mysqld"].tool,
            "mysql"
        );
    }
}
