//! JSON-RPC 2.0 messages exchanged between clients and the daemon.
//!
//! Framing: one JSON object per line (newline-delimited JSON) over the
//! local IPC endpoint. Every client (GUI, CLI, MCP) uses the same methods.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Method names. Grouped as `<area>.<action>`.
pub mod method {
    /// Liveness check. Result: [`super::PingResult`].
    pub const PING: &str = "daemon.ping";
    /// Daemon details. Result: [`super::StatusResult`].
    pub const STATUS: &str = "daemon.status";
    /// The newest Javal Env, as the signed version list names it.
    /// Params: [`super::NewestParams`]. Result: [`super::NewestResult`].
    pub const APP_NEWEST: &str = "app.newest";
    /// Download the newest Javal Env and start its installer, which stops
    /// the daemon and opens the app again; what ran is started again then.
    /// Result: [`super::NewestResult`], once the installer runs.
    pub const APP_UPDATE: &str = "app.update";
    /// Ask the daemon to exit gracefully. Result: `null`.
    pub const SHUTDOWN: &str = "daemon.shutdown";
    /// Installed tool versions. Params: [`super::ToolFilter`].
    /// Result: [`super::InstalledResult`].
    pub const VERSIONS_INSTALLED: &str = "versions.installed";
    /// Versions offered by the signed registry for this platform.
    /// Params: [`super::ToolFilter`]. Result: [`super::AvailableResult`].
    pub const VERSIONS_AVAILABLE: &str = "versions.available";
    /// Download, verify and unpack a version. Params: [`super::InstallParams`].
    /// Result: [`super::InstallResult`].
    pub const VERSIONS_INSTALL: &str = "versions.install";
    /// Delete an installed version. Params: [`super::RemoveParams`]. Result: `null`.
    pub const VERSIONS_REMOVE: &str = "versions.remove";
    /// Every known module and whether it is on. Result: [`super::ModulesResult`].
    pub const MODULES_LIST: &str = "modules.list";
    /// Switch a module on and create its shims. Params: [`super::ModuleParams`].
    /// Result: [`super::ModuleInfo`].
    pub const MODULES_ENABLE: &str = "modules.enable";
    /// Switch a module off and remove its shims; installed versions stay.
    /// Params: [`super::ModuleParams`]. Result: [`super::ModuleInfo`].
    pub const MODULES_DISABLE: &str = "modules.disable";
    /// Every service and its state. Result: [`super::ServicesResult`].
    pub const SERVICES_LIST: &str = "services.list";
    /// Start a service. Params: [`super::ServiceParams`]. Result: [`super::ServiceInfo`].
    pub const SERVICES_START: &str = "services.start";
    /// Stop a service. Params: [`super::ServiceParams`]. Result: [`super::ServiceInfo`].
    pub const SERVICES_STOP: &str = "services.stop";
    /// Stop then start. Params: [`super::ServiceParams`]. Result: [`super::ServiceInfo`].
    pub const SERVICES_RESTART: &str = "services.restart";
    /// Start a web service on its first request and stop it when idle.
    pub const SERVICES_SET_ON_DEMAND: &str = "services.set_on_demand";
    pub const SERVICES_SET_VERSION: &str = "services.set_version";
    /// Limits and extensions of every installed PHP minor version.
    /// Result: [`super::PhpResult`].
    pub const PHP_LIST: &str = "php.list";
    /// Change them for one version; its running workers restart. Params:
    /// [`super::PhpSetParams`]. Result: [`super::PhpInfo`].
    pub const PHP_SET: &str = "php.set";
    /// Last lines of a service log. Params: [`super::LogsParams`].
    /// Result: [`super::LogsResult`].
    pub const SERVICES_LOGS: &str = "services.logs";
    /// Ask for pushed [`super::Event`]s on this connection. Params:
    /// [`super::TopicsParams`]. Result: [`super::TopicsResult`] (every topic
    /// this connection now follows). Topics: [`super::topic::SERVICES`],
    /// [`super::topic::METRICS`] and `logs:<service>`.
    pub const EVENTS_SUBSCRIBE: &str = "events.subscribe";
    /// Stop following topics. Params: [`super::TopicsParams`].
    /// Result: [`super::TopicsResult`].
    pub const EVENTS_UNSUBSCRIBE: &str = "events.unsubscribe";
    /// Method name of the notifications the daemon pushes. Params: [`super::Event`].
    pub const EVENT: &str = "event";
    /// CPU and memory samples kept while someone followed `metrics` (up to
    /// one hour). Params: [`super::MetricsHistoryParams`].
    /// Result: [`super::MetricsHistoryResult`].
    pub const METRICS_HISTORY: &str = "metrics.history";
    /// Host, port, superuser and generated password of a database service
    /// (`mariadb`, `postgresql`). Params: [`super::ServiceParams`].
    /// Result: [`super::DbCredentials`].
    pub const DB_CREDENTIALS: &str = "db.credentials";
    /// Change a database user's password, or the superuser's (also before the
    /// first start, which then uses it). A random one when `password` is
    /// left out. Params: [`super::DbPasswordParams`].
    /// Result: [`super::DbCredentials`].
    pub const DB_SET_PASSWORD: &str = "db.set_password";
    /// Create a database, and optionally a user that may only use it.
    /// Params: [`super::DbCreateParams`]. Result: [`super::DbCredentials`].
    pub const DB_CREATE: &str = "db.create";
    /// The user's databases. Params: [`super::ServiceParams`].
    /// Result: [`super::DbListResult`].
    pub const DB_LIST: &str = "db.list";
    /// Write a database to a file. Params: [`super::DbExportParams`].
    /// Result: [`super::DbExported`].
    pub const DB_EXPORT: &str = "db.export";
    /// Run a dump in a database. Params: [`super::DbImportParams`].
    /// Result: [`super::DbImported`].
    pub const DB_IMPORT: &str = "db.import";
    /// All sites with their resolved PHP version. Returns [`super::SitesResult`].
    pub const SITES_LIST: &str = "sites.list";
    /// Look at a folder before adding it as a site
    /// ([`super::SiteDetectParams`]). Returns [`super::SiteDetected`].
    pub const SITES_DETECT: &str = "sites.detect";
    /// Add or replace a site ([`super::SiteAddParams`]); reloads the web server
    /// when it runs. Returns [`super::SiteInfo`].
    pub const SITES_ADD: &str = "sites.add";
    /// What a new site can start from. Returns [`super::SiteTemplatesResult`].
    pub const SITES_TEMPLATES: &str = "sites.templates";
    /// Make a new project from a template, with its database if it needs
    /// one, and add it as a site ([`super::SiteCreateParams`]). Can take
    /// minutes. Returns [`super::SiteInfo`].
    pub const SITES_CREATE: &str = "sites.create";
    /// Change some fields of a site ([`super::SiteUpdateParams`]) and reload
    /// the web servers that run. Returns [`super::SiteInfo`].
    pub const SITES_UPDATE: &str = "sites.update";
    /// Remove a site ([`super::SiteParams`]); reloads the web server when it runs.
    /// Returns [`super::SiteRemoved`].
    pub const SITES_REMOVE: &str = "sites.remove";
    /// Replace a site's path rules ([`super::SiteRoutesParams`]), which the
    /// front proxy serves. Returns [`super::SiteInfo`].
    pub const SITES_SET_ROUTES: &str = "sites.set_routes";
    /// The web server config of a site ([`super::SiteParams`]): the user's
    /// own rules and the whole file. Returns [`super::SiteConfig`].
    pub const SITES_CONFIG: &str = "sites.config";
    /// Replace the user's own rules ([`super::SiteRulesParams`]). The web
    /// server checks them first; refused rules change nothing. Returns
    /// [`super::SiteConfig`].
    pub const SITES_SET_CONFIG: &str = "sites.set_config";
    /// Global settings. Returns [`super::Settings`].
    pub const SETTINGS_GET: &str = "settings.get";
    /// Change settings: params [`super::SettingsPatch`] (missing fields stay
    /// as they are). Returns [`super::Settings`].
    pub const SETTINGS_SET: &str = "settings.set";
    /// Installed plugins, including ones that fail to load.
    /// Result: [`super::PluginsResult`].
    pub const PLUGINS_LIST: &str = "plugins.list";
    /// Install or update a plugin from a folder on this computer (unsigned;
    /// for plugin authors). Params: [`super::PluginInstallLocalParams`].
    /// Result: [`super::PluginInfo`].
    pub const PLUGINS_INSTALL_LOCAL: &str = "plugins.install_local";
    /// Check a plugin folder and show what it would do, without installing.
    /// Params: [`super::PluginInstallLocalParams`]. Result: [`super::PluginInfo`].
    pub const PLUGINS_INSPECT_LOCAL: &str = "plugins.inspect_local";
    /// Stop a plugin's services and delete it. Params:
    /// [`super::PluginRemoveParams`]. Result: [`super::PluginInfo`] (as it was).
    pub const PLUGINS_REMOVE: &str = "plugins.remove";
    /// Plugins the official registry and the user's sources offer.
    pub const PLUGINS_AVAILABLE: &str = "plugins.available";
    /// Download, verify and install a plugin from a registry.
    pub const PLUGINS_INSTALL: &str = "plugins.install";
    /// Install the newest version from the source a plugin came from.
    pub const PLUGINS_UPDATE: &str = "plugins.update";
    pub const PLUGINS_SOURCES_LIST: &str = "plugins.sources.list";
    pub const PLUGINS_SOURCES_ADD: &str = "plugins.sources.add";
    pub const PLUGINS_SOURCES_REMOVE: &str = "plugins.sources.remove";
    /// A module's settings with their current values. Params:
    /// [`super::ModuleParams`]. Result: [`super::ModuleSettings`].
    pub const MODULES_SETTINGS: &str = "modules.settings";
    /// Change module settings; running services of the module restart.
    /// Params: [`super::ModuleSettingsPatch`]. Result: [`super::ModuleSettings`].
    pub const MODULES_SET_SETTINGS: &str = "modules.set_settings";
    /// A module's actions (`[[actions]]`). Params: [`super::ModuleParams`].
    /// Result: [`super::ModuleActions`].
    pub const MODULES_ACTIONS: &str = "modules.actions";
    /// Run one action. Params: [`super::RunActionParams`]. Result:
    /// [`super::ActionResult`] (also when the command exits with an error).
    pub const MODULES_RUN_ACTION: &str = "modules.run_action";
    /// Whether the front proxy runs, on which ports, and where each site
    /// name goes. Result: [`super::ProxyStatus`].
    pub const PROXY_STATUS: &str = "proxy.status";
    /// Local CA path, fingerprint and trust state. Creates nothing.
    pub const TLS_STATUS: &str = "tls.status";
    /// Create the local CA if needed and add it to the user's trust store.
    pub const TLS_TRUST: &str = "tls.trust";
    /// Remove the local CA from the user's trust store.
    pub const TLS_UNTRUST: &str = "tls.untrust";
    /// Whether site names resolve: helper state and mapped names.
    /// Returns [`super::HostsStatus`].
    pub const HOSTS_STATUS: &str = "hosts.status";
    /// Send every site's domain to the helper now. Returns [`super::HostsStatus`].
    pub const HOSTS_SYNC: &str = "hosts.sync";
    /// Drops this user's names from the hosts file, and removes the helper
    /// when no other user of the computer has any (uninstalling). Returns
    /// [`super::HostsStatus`].
    pub const HOSTS_LEAVE: &str = "hosts.leave";
    /// Install the helper service (Windows asks for admin approval).
    /// Returns [`super::HostsStatus`].
    pub const HELPER_INSTALL: &str = "helper.install";
    /// Remove the helper service and every Javal Env hosts entry.
    /// Returns [`super::HostsStatus`].
    pub const HELPER_UNINSTALL: &str = "helper.uninstall";

    /// Helper service methods (spoken on its own pipe, not the daemon's).
    /// Version of the helper. Result: `{"version": "..."}`.
    pub const HELPER_PING: &str = "helper.ping";
    /// Replace the caller's hosts block. Params and result: [`super::HostNames`].
    pub const HELPER_SET_HOSTS: &str = "helper.set_hosts";
    /// The caller's mapped names. Result: [`super::HostNames`].
    pub const HELPER_GET_HOSTS: &str = "helper.get_hosts";
}

/// Standard and application error codes.
pub mod code {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    /// The registry index could not be fetched or failed verification.
    pub const REGISTRY: i64 = -32001;
    /// The requested tool or version does not exist.
    pub const NOT_FOUND: i64 = -32002;
    /// Download, verification or unpacking failed.
    pub const INSTALL_FAILED: i64 = -32003;
    /// The tool's module is switched off.
    pub const MODULE_DISABLED: i64 = -32004;
    /// A port the service needs is taken by another program.
    pub const PORT_IN_USE: i64 = -32005;
}

/// Request id. Requests always carry one; only the daemon sends
/// notifications (no id), and only after `events.subscribe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Id {
    Num(u64),
    Str(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: String,
    pub id: Id,
    pub method: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

impl Request {
    pub fn new(id: u64, method: &str, params: Value) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id: Id::Num(id),
            method: method.into(),
            params,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (code {})", self.message, self.code)
    }
}

impl std::error::Error for RpcError {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: String,
    /// `None` only when the request could not be parsed at all.
    pub id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    pub fn ok(id: Id, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id: Some(id),
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Option<Id>, error: RpcError) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(error),
        }
    }

    /// Turn the response into the result value or the error it carries.
    pub fn into_result(self) -> Result<Value, RpcError> {
        match (self.result, self.error) {
            (_, Some(e)) => Err(e),
            (Some(v), None) => Ok(v),
            (None, None) => Ok(Value::Null),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PingResult {
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusResult {
    pub version: String,
    pub pid: u32,
    pub uptime_secs: u64,
    pub endpoint: String,
    pub data_dir: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewestParams {
    /// Read the list now. Otherwise an answer of the last day is enough, and
    /// a list that cannot be read is no error.
    #[serde(default)]
    pub refresh: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewestResult {
    /// Version of the daemon.
    pub current: String,
    /// Missing when the list names none, or could not be read yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<crate::registry::AppRelease>,
    /// Whether `release` is newer than `current`.
    pub newer: bool,
    /// Whether `app.update` can install it here.
    #[serde(default)]
    pub can_install: bool,
}

/// Optional tool filter, e.g. `{"tool": "php"}`; omit for every tool.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledVersion {
    pub tool: String,
    pub version: String,
    pub path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledResult {
    pub versions: Vec<InstalledVersion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailableTool {
    pub tool: String,
    /// Highest first.
    pub versions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailableResult {
    pub platform: String,
    pub registry: String,
    pub serial: u64,
    pub tools: Vec<AvailableTool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallParams {
    pub tool: String,
    /// Version or prefix (`8`, `8.3`, `8.3.14`); omit for the latest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallResult {
    #[serde(flatten)]
    pub installed: InstalledVersion,
    /// `false` when that exact version was already installed.
    pub downloaded: bool,
    /// The tool's module was off and is on now.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub turned_on: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveParams {
    pub tool: String,
    /// Exact installed version.
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleInfo {
    pub id: String,
    pub name: String,
    pub tool: String,
    /// `language`, `web-server`, `database`, `web-app`, `tool`, `cache`,
    /// `mail`, `storage`, `search`, `queue` or `other`.
    pub category: String,
    pub description: String,
    pub enabled: bool,
    pub binaries: Vec<String>,
    /// Installed versions, highest first.
    pub installed: Vec<String>,
    /// Whether the module comes from a plugin rather than this build.
    #[serde(default)]
    pub plugin: bool,
    /// Web pages its services serve (`[[web]]`), reached through the front
    /// proxy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub web: Vec<WebPage>,
}

/// One `[[web]]` page of a module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebPage {
    pub domain: String,
    /// `https://<domain>/`.
    pub url: String,
    pub service: String,
    /// Port on `127.0.0.1` the service serves it on.
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Why it cannot be opened through its name right now (front proxy
    /// off, a site uses the same name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModulesResult {
    pub modules: Vec<ModuleInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleParams {
    /// Full id (`ge.javal.env.php`) or short name (`php`).
    pub module: String,
}

/// What a plugin will do on this computer, shown before it is installed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginPermissions {
    /// Ports its services listen on (127.0.0.1 only).
    pub ports: Vec<u16>,
    /// Commands it adds to PATH while it is on.
    pub binaries: Vec<String>,
    /// Long-running services it can start.
    pub services: Vec<String>,
    /// A service keeps running after Javal Env exits.
    pub keeps_running: bool,
    /// Number of one-time setup commands.
    pub setup_steps: usize,
    /// Commands the user can run on demand (`[[actions]]`), by id.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<String>,
    /// Host names its web pages get through the front proxy (`[[web]]`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub web: Vec<String>,
    /// Hooks its own code (`plugin.wasm`) runs for, in a sandbox that reaches
    /// no files but its services' folders.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub code: Vec<String>,
    /// Programs from its tool that its code may run.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub code_programs: Vec<String>,
    /// Its code may connect to its services' ports.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub code_connects: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInfo {
    /// Plugin id (also its folder name).
    pub id: String,
    /// Display name; the id when the plugin does not load.
    pub name: String,
    pub version: Option<String>,
    pub author: Option<String>,
    pub license: Option<String>,
    pub description: String,
    pub homepage: Option<String>,
    /// Where it came from: `local` (a folder, unsigned).
    pub source: String,
    pub enabled: bool,
    /// Why it does not load, when it does not.
    pub error: Option<String>,
    pub permissions: PluginPermissions,
    /// Problems after an install that did not stop it, such as a service
    /// that did not start again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginsResult {
    pub plugins: Vec<PluginInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInstallLocalParams {
    /// Absolute path of the plugin folder.
    pub path: String,
    /// What the user reviewed (from `plugins.inspect_local`); the install is
    /// refused when the folder no longer matches it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<PluginExpected>,
}

/// The id, version and permissions a user approved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginExpected {
    pub id: String,
    pub version: Option<String>,
    pub permissions: PluginPermissions,
}

/// A plugin a registry offers (its newest version that runs here).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailablePlugin {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub author: Option<String>,
    pub license: Option<String>,
    pub homepage: Option<String>,
    pub category: Option<String>,
    /// Display name of the source (`official` for the official registry).
    pub source: String,
    /// Base URL of the source.
    pub source_url: String,
    pub official: bool,
    pub permissions: PluginPermissions,
    /// The version installed now, if any.
    pub installed_version: Option<String>,
    /// A newer version than the installed one, from the same source.
    pub update: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginsAvailableResult {
    pub plugins: Vec<AvailablePlugin>,
    /// Sources that could not be read (the others are still listed).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInstallParams {
    pub id: String,
    /// Version request (`1.2`, `1.2.3`, `latest`); default latest.
    #[serde(default)]
    pub version: Option<String>,
    /// Source URL or name; needed only when several sources list the id.
    #[serde(default)]
    pub source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginIdParams {
    pub id: String,
}

/// A plugin registry the daemon reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSourceInfo {
    pub name: String,
    pub url: String,
    /// Hex public key; empty for the official registry (its keys are built in).
    pub key: String,
    pub official: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSourcesResult {
    pub sources: Vec<PluginSourceInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSourceAddParams {
    /// `https://` (or `file://`) base URL holding `index.json` and `index.json.sig`.
    pub url: String,
    /// Hex Ed25519 public key that signs the source's index.
    pub key: String,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSourceRemoveParams {
    /// URL or name of the source.
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginRemoveParams {
    pub id: String,
    /// Also delete the services' data folders and the saved settings.
    #[serde(default)]
    pub purge: bool,
}

/// One setting of a module, with its value in effect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingInfo {
    pub key: String,
    /// `port`, `int`, `bool`, `string`, `secret`, `choice` or `list`.
    pub kind: String,
    pub label: String,
    pub description: String,
    pub default: Value,
    pub value: Value,
    pub min: Option<i64>,
    pub max: Option<i64>,
    pub choices: Vec<String>,
    /// Text that may not be empty (list fields).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
    /// For a list: each item's fields (their `value` is null).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<SettingInfo>,
    /// For a list: the field no two items may share.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unique: Option<String>,
    /// For a list: most items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_items: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleSettings {
    pub module: String,
    pub settings: Vec<SettingInfo>,
    /// Services restarted to apply a change.
    #[serde(default)]
    pub restarted: Vec<String>,
    /// Services that did not restart, with the reason (the change is saved).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
}

/// One action of a module, for clients to show as a button.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionInfo {
    pub id: String,
    pub label: String,
    pub description: String,
    /// Values to ask for, in order (their `value` is null).
    pub inputs: Vec<SettingInfo>,
    /// Question to ask before running; such actions need `confirmed`.
    pub confirm: Option<String>,
    /// The service it uses, if any.
    pub service: Option<String>,
    /// It only runs while that service runs.
    pub requires_running: bool,
    /// It only runs while that service is stopped.
    #[serde(default)]
    pub requires_stopped: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleActions {
    pub module: String,
    pub actions: Vec<ActionInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunActionParams {
    pub module: String,
    pub action: String,
    /// Input key to value; missing inputs take their defaults.
    #[serde(default)]
    pub inputs: std::collections::BTreeMap<String, Value>,
    /// The user answered the action's `confirm` question.
    #[serde(default)]
    pub confirmed: bool,
}

/// How an action ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionResult {
    pub module: String,
    pub action: String,
    /// It exited with status 0.
    pub ok: bool,
    pub exit_code: Option<i32>,
    /// Standard output, then standard error, cut to the last 64 KiB.
    pub output: String,
    /// Output was cut.
    #[serde(default)]
    pub truncated: bool,
    pub millis: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleSettingsPatch {
    pub module: String,
    /// Setting key to new value (number, flag or text).
    pub values: std::collections::BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceInfo {
    pub name: String,
    /// Module id that owns the service.
    pub module: String,
    pub module_enabled: bool,
    /// `stopped`, `running`, `restarting`, `failed`, or `sleeping` (stopped,
    /// but the next request starts it).
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Unix seconds when the current process started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<u64>,
    /// Version that runs, or would run on a start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Version chosen with `services.set_version`, as written (`11.4`);
    /// without one the newest installed runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chosen_version: Option<String>,
    /// Newest version that used a database's files. A newer release changes
    /// them for good, an older one is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_version: Option<String>,
    pub ports: Vec<u16>,
    /// Why it failed, when `status` is `failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub log: String,
    /// Set when the service starts on its first request and stops when
    /// idle (`services.set_on_demand`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_demand: Option<OnDemandInfo>,
    /// Whether it can run on demand: a web server, or a service with a web
    /// page.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub on_demand_capable: bool,
}

/// A service's on-demand setting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnDemandInfo {
    /// Minutes without use (requests or connections) before it stops.
    pub idle_minutes: u16,
    /// Whether a request or connection can wake it now: false while its
    /// module is off, no version is installed or another program has its
    /// port (`ServiceInfo.message` says so); for web servers also while the
    /// front proxy is off. A stopped service whose setting is active has
    /// status `sleeping`.
    pub active: bool,
}

/// Params of `services.set_on_demand`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnDemandParams {
    pub service: String,
    pub enabled: bool,
    /// Minutes without requests before it stops (1-1440); default 15, or
    /// the current value when already on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_minutes: Option<u16>,
}

/// Params of `services.set_version`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceVersionParams {
    pub service: String,
    /// An installed version or the start of one (`11.4`); none or `latest`
    /// for the newest installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Result of `php.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhpResult {
    /// Newest first.
    pub versions: Vec<PhpInfo>,
}

/// Settings of one PHP minor version, for its sites and the command line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhpInfo {
    /// Minor version, `8.4`.
    pub php: String,
    /// Installed version that runs, `8.4.15`.
    pub version: String,
    pub memory_mb: u32,
    /// Largest uploaded file.
    pub upload_mb: u32,
    /// Longest time a page may take; 0 for no limit.
    pub max_seconds: u32,
    /// Sorted by name.
    pub extensions: Vec<PhpExtension>,
    /// The user's own `php.ini` lines, which win over these settings.
    pub custom_ini: String,
    /// What went wrong after the settings were saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhpExtension {
    pub name: String,
    pub on: bool,
    /// Turning on one that is not installed downloads it first.
    pub installed: bool,
}

/// Params of `php.set`. What is missing stays as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhpSetParams {
    /// Minor version, `8.4`.
    pub php: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_mb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_seconds: Option<u32>,
    /// Extensions to turn on or off, by name.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub extensions: std::collections::BTreeMap<String, bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServicesResult {
    pub services: Vec<ServiceInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceParams {
    pub service: String,
}

/// Result of `db.credentials`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbCredentials {
    pub service: String,
    pub host: String,
    pub port: u16,
    /// Superuser: `root` (MariaDB) or `postgres`.
    pub user: String,
    /// Generated when Javal Env created the data folder; `None` for a
    /// folder made before that (or not made yet, see `note`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// Database these details are for (`db.create`); `None` for the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// `mysql://root:<password>@127.0.0.1:3307/` or `postgresql://...`.
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbPasswordParams {
    /// `mariadb` or `postgresql`.
    pub service: String,
    /// The superuser (`root` / `postgres`) when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// New password: 1-128 printable ASCII characters, no spaces. A random
    /// one when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbCreateParams {
    /// `mariadb` or `postgresql`.
    pub service: String,
    /// New database: a-z, 0-9 and `_`, starting with a letter or `_`.
    pub database: String,
    /// User that gets all rights on this database only (created, or its
    /// password reset when it exists). The superuser's details are returned
    /// when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Password for `user`; random when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// Refuse when `user` already exists instead of resetting its password
    /// (the MCP server below its `full` level).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_new_user: bool,
}

/// Result of `db.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbListResult {
    /// Sorted by name, without the server's own.
    pub databases: Vec<DbInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbInfo {
    pub name: String,
    pub size_bytes: u64,
}

/// Params of `db.export`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DbExportParams {
    pub service: String,
    pub database: String,
    /// Full path that ends with `.sql`, or `.sql.gz` for a packed file.
    pub file: String,
    /// Write over a file that exists; otherwise that is an error.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replace: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbExported {
    pub file: String,
    pub bytes: u64,
}

/// Params of `db.import`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DbImportParams {
    pub service: String,
    /// Created first when it does not exist.
    pub database: String,
    /// Full path of an SQL file, also packed with gzip, or of an archive that
    /// `pg_dump -Fc` made.
    pub file: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbImported {
    pub database: String,
    /// The database is new.
    pub created: bool,
    /// Tables it has now. None can mean that the dump names another database.
    pub tables: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogsParams {
    pub service: String,
    /// Default 100, at most 5000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<usize>,
    /// Only lines with this text, in any case, from the whole log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogsResult {
    pub lines: Vec<String>,
}

/// Event topics.
pub mod topic {
    /// Status changes of services. Events: [`super::Event::Service`].
    pub const SERVICES: &str = "services";
    /// CPU and memory of running services every
    /// [`super::METRICS_INTERVAL_MS`]. Events: [`super::Event::Metrics`].
    /// Sampling runs only while at least one client follows this topic.
    pub const METRICS: &str = "metrics";
    /// Prefix of `logs:<service>`: new lines of that service's log.
    /// Events: [`super::Event::Log`].
    pub const LOGS_PREFIX: &str = "logs:";
}

/// How often metrics are sampled while someone follows them.
pub const METRICS_INTERVAL_MS: u64 = 2000;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicsParams {
    pub topics: Vec<String>,
    /// For each new `logs:<service>` topic, first send this many earlier
    /// lines (at most 5000) as one `log` event. They end exactly where
    /// following starts, so nothing is missed or repeated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_lines: Option<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicsResult {
    /// Every topic the connection follows after the call.
    pub topics: Vec<String>,
}

/// One CPU and memory reading of a service (all processes of it together;
/// all workers for a PHP pool).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricSample {
    pub service: String,
    /// Unix milliseconds.
    pub at: u64,
    /// Share of the whole machine, 0 to 100.
    pub cpu_percent: f32,
    /// Resident memory (working set on Windows).
    pub memory_bytes: u64,
    pub processes: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricsHistoryParams {
    /// One service, or all when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MetricsHistoryResult {
    pub interval_ms: u64,
    /// Oldest first.
    pub samples: Vec<MetricSample>,
}

/// What the daemon pushes, as params of an `event` notification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "topic", rename_all = "snake_case")]
pub enum Event {
    /// A service changed status; carries its current info.
    Service { service: ServiceInfo },
    /// One sample per running service.
    Metrics { samples: Vec<MetricSample> },
    /// New complete lines of a log.
    Log { service: String, lines: Vec<String> },
    /// Events of `of` were dropped because the client read too slowly;
    /// fetch the current state again.
    Lagged { of: String },
}

/// A message without an id. The daemon sends only [`method::EVENT`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Notification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

impl Notification {
    pub fn event(event: &Event) -> Result<Self, serde_json::Error> {
        Ok(Self {
            jsonrpc: "2.0".into(),
            method: method::EVENT.into(),
            params: serde_json::to_value(event)?,
        })
    }
}

fn default_server() -> String {
    "nginx".to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteInfo {
    pub name: String,
    pub domain: String,
    /// Folder it serves; empty for an app site.
    #[serde(default)]
    pub root: String,
    /// App site: the port on `127.0.0.1` the front proxy sends it to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<u16>,
    /// Path rules: paths the front proxy sends to other local ports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<crate::site::PathRoute>,
    /// PHP version request as stored (`8.3`), if the site uses PHP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub php: Option<String>,
    /// Installed PHP version it resolves to, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub php_version: Option<String>,
    /// PHP pool service (`php-8.3`) that serves it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
    /// Web server that serves it (`nginx` or `apache`).
    #[serde(default = "default_server")]
    pub server: String,
    /// `http://<domain>/`. With the front proxy off, Apache sites carry their
    /// port (`:8080`).
    pub url: String,
    /// `https://<domain>/` (Apache with the front proxy off: `:8443`), with a
    /// certificate from the local CA.
    #[serde(default)]
    pub https_url: String,
    /// Problems that keep the site from working (missing root, PHP not installed).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Module id of a built-in site (phpMyAdmin), which comes and goes with
    /// its module and cannot be removed with `sites.remove`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
    /// The project's own folder, the one to open in an editor: for a
    /// Laravel site the one above `root`. Empty for an app site.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub folder: String,
    /// What the project is ("Laravel"), if recognised.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SiteDetectParams {
    /// Absolute folder: a project, or the folder it serves.
    pub folder: String,
}

/// What a folder holds and how to add it as a site.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteDetected {
    /// The project's own folder.
    pub folder: String,
    /// Folder to serve (`root` of `sites.add`).
    pub root: String,
    /// `laravel`, `wordpress`, `nextjs`...; none when not recognised.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// `kind` for people ("Laravel").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// It needs PHP.
    pub php: bool,
    /// It runs its own dev server, usually on this port: add it with
    /// `proxy` instead of `root`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// A site name made from the folder's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SitesResult {
    pub sites: Vec<SiteInfo>,
}

/// Result of `sites.templates`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteTemplatesResult {
    pub templates: Vec<SiteTemplateInfo>,
    /// Where `sites.create` puts a project when no folder is given.
    pub folder: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteTemplateInfo {
    /// `laravel`, `wordpress` or `php`.
    pub id: String,
    pub name: String,
    pub description: String,
    /// Tools to install first, such as `composer`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<String>,
}

/// Params of `sites.create`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SiteCreateParams {
    /// Name of the new site; its database gets the same one.
    pub name: String,
    pub template: String,
    /// Full path of the project's new folder, which must be empty or not
    /// exist; `Sites/<name>` in the home folder when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// PHP version request; the newest installed one when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub php: Option<String>,
    /// `nginx` (default) or `apache`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteAddParams {
    pub name: String,
    /// Absolute folder to serve; leave empty for an app site (`proxy`).
    #[serde(default)]
    pub root: String,
    /// App site: send every request to this port on `127.0.0.1` (a Node,
    /// Go or Python dev server) instead of serving a folder. Needs the
    /// front proxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<u16>,
    /// Path rules (`/socket` to port 6001); need the front proxy. Left out,
    /// a site that is replaced keeps its rules; `[]` removes them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routes: Option<Vec<crate::site::PathRoute>>,
    /// Defaults to `<name>.test`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// PHP version request; none serves static files only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub php: Option<String>,
    /// `nginx` (default) or `apache`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
}

/// Params of `sites.update`: fields left out stay as they are. A site keeps
/// its kind: a folder site has `root`, `php` and `server`, an app site
/// `proxy`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SiteUpdateParams {
    pub name: String,
    /// Absolute folder to serve.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    /// Empty goes back to `<name>.test`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// PHP version request; empty turns PHP off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub php: Option<String>,
    /// `nginx` or `apache`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// App site: its port on `127.0.0.1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteParams {
    pub name: String,
}

/// Params of `sites.set_routes`: the whole new list (empty removes all).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteRoutesParams {
    pub name: String,
    #[serde(default)]
    pub routes: Vec<crate::site::PathRoute>,
}

/// Params of `sites.set_config`: the whole new text (blank removes it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteRulesParams {
    pub name: String,
    pub rules: String,
    /// The server and rules from the `sites.config` that the change started
    /// from; when either is different by now, the call is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub was: Option<String>,
}

/// Result of `sites.config` and `sites.set_config`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteConfig {
    pub name: String,
    /// `nginx` or `apache`: whose language the rules are in.
    pub server: String,
    /// The user's own rules, empty when there are none.
    pub rules: String,
    /// Where the rules are kept.
    pub path: String,
    /// The whole file as last written for the web server, which includes the
    /// rules by path. Empty before the server's first start.
    pub file: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Result of `sites.remove`. The site is removed even when `warnings` says
/// the running web server could not be updated.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteRemoved {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Global settings, kept in `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    /// Leave MariaDB and PostgreSQL running when the daemon exits (the next
    /// daemon takes them over). Off: exiting stops every service.
    pub keep_databases_running: bool,
    /// The front proxy owns ports 80/443 and forwards to Nginx and Apache
    /// on internal ports. Off: Nginx serves 80/443, Apache 8080/8443.
    #[serde(default = "default_true")]
    pub front_proxy: bool,
    /// The app starts in the tray when the user signs in. Missing where that
    /// is not offered (only Windows has it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_with_windows: Option<bool>,
    /// From `settings.set`: the setting was saved, but applying it hit
    /// problems (a web server that did not start again, for example).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

fn default_true() -> bool {
    true
}

/// Params of `settings.set`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_databases_running: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub front_proxy: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_with_windows: Option<bool>,
}

/// Result of `proxy.status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyStatus {
    /// The `front_proxy` setting.
    pub enabled: bool,
    /// Whether the proxy listens now (it runs while Nginx or Apache runs
    /// behind it).
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_port: Option<u16>,
    /// `None` while running when port 443 was taken or certificates failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub https_port: Option<u16>,
    /// Where each site name goes, sorted by name.
    #[serde(default)]
    pub routes: Vec<ProxyRoute>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// One name the front proxy forwards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyRoute {
    pub domain: String,
    /// `site` (Nginx or Apache), `app` (an app site's port) or `web` (a
    /// module's web page).
    #[serde(default = "default_route_kind")]
    pub kind: String,
    /// What serves it: `nginx`, `apache`, the service of a web page, or
    /// `app`.
    pub server: String,
    /// Port it goes to; `None` when that server or service is not running
    /// (the proxy then answers 503 with a hint).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Path rules that go elsewhere, longest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<crate::site::PathRoute>,
    /// Its server or service runs on demand and is stopped now; the first
    /// request starts it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sleeping: bool,
}

fn default_route_kind() -> String {
    "site".into()
}

/// Result of `tls.status`, `tls.trust` and `tls.untrust`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TlsStatus {
    /// Path of the CA certificate (PEM).
    pub ca_cert: String,
    /// Whether the CA has been created yet (on first HTTPS use or `tls.trust`).
    pub exists: bool,
    /// SHA-256 of the CA certificate, lowercase hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    /// CA expiry, Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<u64>,
    /// Whether the user's trust store holds the CA; `None` when unknown
    /// (no automatic trust on this platform yet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted: Option<bool>,
    /// Name suffixes the CA can sign for (`.test`, `.localhost`).
    #[serde(default)]
    pub permitted: Vec<String>,
    /// Problems, such as damaged CA files or a web server that could not be
    /// updated after `tls.trust`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Names for (or from) the caller's block in the hosts file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostNames {
    pub names: Vec<String>,
}

/// Result of `hosts.*` and `helper.*`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostsStatus {
    /// Whether this platform has a helper (Windows only for now).
    pub supported: bool,
    /// Whether the helper service answered.
    pub helper: bool,
    /// Site domains that should resolve to 127.0.0.1.
    pub wanted: Vec<String>,
    /// Names in this user's block of the hosts file right now.
    pub mapped: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn events_are_tagged_by_topic() {
        let e = Event::Log {
            service: "nginx".into(),
            lines: vec!["a".into()],
        };
        let n = Notification::event(&e).expect("encode");
        let v = serde_json::to_value(&n).expect("value");
        assert_eq!(
            v,
            json!({"jsonrpc": "2.0", "method": "event",
                   "params": {"topic": "log", "service": "nginx", "lines": ["a"]}})
        );
        assert!(v.get("id").is_none());
        let back: Event = serde_json::from_value(n.params).expect("decode");
        assert_eq!(back, e);
    }

    #[test]
    fn request_round_trip() {
        let req = Request::new(7, method::PING, Value::Null);
        let text = serde_json::to_string(&req).expect("serialize");
        assert_eq!(text, r#"{"jsonrpc":"2.0","id":7,"method":"daemon.ping"}"#);
        let back: Request = serde_json::from_str(&text).expect("parse");
        assert_eq!(back, req);
    }

    #[test]
    fn response_into_result() {
        let ok = Response::ok(Id::Num(1), json!({"version": "0.0.1"}));
        assert_eq!(ok.into_result().expect("ok")["version"], "0.0.1");
        let err = Response::err(
            Some(Id::Num(2)),
            RpcError::new(code::METHOD_NOT_FOUND, "nope"),
        );
        assert_eq!(
            err.into_result().expect_err("err").code,
            code::METHOD_NOT_FOUND
        );
    }

    #[test]
    fn string_ids_are_accepted() {
        let req: Request =
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":"a1","method":"daemon.status"}"#)
                .expect("parse");
        assert_eq!(req.id, Id::Str("a1".into()));
        assert_eq!(req.params, Value::Null);
    }
}
