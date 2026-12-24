//! MCP server for Javal Env: lets AI agents (Claude, Cursor, ...) see and
//! manage the local environment through the daemon's JSON-RPC API, like
//! the CLI and the desktop app.
//!
//! - Transport: stdio. The agent's app starts `jve mcp`; nothing listens on
//!   the network, so only programs the user runs can reach it.
//! - Allow levels ([`Level`]): `read` only looks, `change` (default) also
//!   starts and stops services, adds sites and creates databases, `full` also
//!   shows and sets the superuser passwords, removes versions and changes
//!   trust or the hosts helper. Tools above the level are not even listed.
//! - Redaction ([`redact`]): replies and audit entries never carry the
//!   superuser passwords (unless `full` asks for them) or anything that looks
//!   like a password.
//! - Audit ([`audit`]): every call is one JSON line in
//!   `<data>/logs/mcp-audit.log`.

pub mod audit;
pub mod redact;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use audit::{Audit, Record, Status};
use javal_env_core::ipc::{Endpoint, IpcError, connect};
use javal_env_core::launch::{self, DaemonClient};
use javal_env_core::rpc::{
    DbCredentials, Event, METRICS_INTERVAL_MS, PhpSetParams, TopicsParams, method, topic,
};
use redact::Redactor;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{
    ErrorData as McpError, ServerHandler, ServiceExt, schemars, tool, tool_handler, tool_router,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// How much an agent may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Level {
    /// Look only.
    Read,
    /// Also run things: services, sites, modules, installs, new databases.
    #[default]
    Change,
    /// Also secrets and machine-wide changes.
    Full,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Change => "change",
            Self::Full => "full",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown allow level `{0}`: use read, change or full")]
pub struct UnknownLevel(pub String);

impl std::str::FromStr for Level {
    type Err = UnknownLevel;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "read" => Ok(Self::Read),
            "change" => Ok(Self::Change),
            "full" => Ok(Self::Full),
            other => Err(UnknownLevel(other.to_string())),
        }
    }
}

/// Level each tool needs. A tool missing here needs [`Level::Full`], so a
/// new tool is never offered at a lower level by mistake.
const NEEDS: [(&str, Level); 55] = [
    ("status", Level::Read),
    ("list_services", Level::Read),
    ("service_logs", Level::Read),
    ("metrics", Level::Read),
    ("list_sites", Level::Read),
    ("detect_project", Level::Read),
    ("site_config", Level::Read),
    ("list_modules", Level::Read),
    ("list_versions", Level::Read),
    ("database_info", Level::Read),
    ("https_status", Level::Read),
    ("hosts_status", Level::Read),
    ("proxy_status", Level::Read),
    ("check_for_update", Level::Read),
    ("list_plugins", Level::Read),
    ("module_settings", Level::Read),
    ("list_available_plugins", Level::Read),
    ("list_plugin_sources", Level::Read),
    ("start_service", Level::Change),
    ("stop_service", Level::Change),
    ("restart_service", Level::Change),
    ("set_service_on_demand", Level::Change),
    ("set_service_version", Level::Change),
    ("php_settings", Level::Read),
    ("list_databases", Level::Read),
    ("set_php_settings", Level::Change),
    ("add_site", Level::Change),
    ("create_site", Level::Change),
    ("remove_site", Level::Change),
    ("set_site_routes", Level::Change),
    ("update_site", Level::Change),
    ("enable_module", Level::Change),
    ("disable_module", Level::Change),
    ("install_version", Level::Change),
    ("create_database", Level::Change),
    ("set_module_settings", Level::Change),
    ("list_module_actions", Level::Read),
    ("run_module_action", Level::Change),
    ("inspect_plugin_folder", Level::Change),
    ("set_database_password", Level::Full),
    ("export_database", Level::Full),
    ("import_database", Level::Full),
    // Apache rules can start programs (piped logs).
    ("set_site_config", Level::Full),
    ("remove_version", Level::Full),
    ("trust_https", Level::Full),
    ("untrust_https", Level::Full),
    ("install_hosts_helper", Level::Full),
    ("uninstall_hosts_helper", Level::Full),
    ("install_plugin_folder", Level::Full),
    ("remove_plugin", Level::Full),
    ("install_plugin", Level::Full),
    ("update_plugin", Level::Full),
    ("add_plugin_source", Level::Full),
    ("remove_plugin_source", Level::Full),
    ("install_update", Level::Full),
];

pub fn needs(tool: &str) -> Level {
    NEEDS
        .iter()
        .find(|(t, _)| *t == tool)
        .map_or(Level::Full, |(_, l)| *l)
}

/// Where the daemon is and what the server may do.
#[derive(Debug, Clone)]
pub struct Options {
    pub endpoint: Endpoint,
    /// `javal-envd` to start when none runs; `None` only connects.
    pub daemon: Option<PathBuf>,
    pub level: Level,
    /// Audit log file.
    pub audit: PathBuf,
}

#[derive(Debug, Clone)]
pub struct JavalEnvMcp {
    opts: Arc<Options>,
    audit: Audit,
    tool_router: ToolRouter<Self>,
}

/// Services that have a superuser password.
const DB_SERVICES: [&str; 2] = ["mariadb", "postgresql"];

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ServiceArg {
    /// Service name as `list_services` shows it, e.g. `nginx`, `mariadb`, `php-8.3`.
    pub service: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LogsArg {
    /// Service name, e.g. `nginx`.
    pub service: String,
    /// Last lines to return (default 100, at most 1000).
    pub lines: Option<usize>,
    /// Only lines with this text, in any case, from the whole log.
    pub search: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AddSiteArg {
    /// Short name: lowercase letters, digits and `-`. The site opens at `<name>.test`.
    pub name: String,
    /// Absolute path of the folder to serve (for Laravel, its `public`
    /// folder). Leave out for an app site (`proxy`).
    pub root: Option<String>,
    /// Other domain ending in `.test` or `.localhost`.
    pub domain: Option<String>,
    /// PHP version such as `8.3`; leave out for static files.
    pub php: Option<String>,
    /// `nginx` (default) or `apache`. Both serve on ports 80/443 through the
    /// front proxy (with the proxy off, Apache uses 8080/8443).
    pub server: Option<String>,
    /// App site: send every request to this port on 127.0.0.1 (a Node, Go
    /// or Python dev server) instead of serving a folder. Leave out `root`,
    /// `php` and `server`. Needs the front proxy.
    pub proxy: Option<u16>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CreateSiteArg {
    /// Short name: lowercase letters, digits and `-`. The site opens at
    /// `<name>.test`; its database gets the same name.
    pub name: String,
    /// `laravel`, `wordpress` or `php` (one empty page).
    pub template: String,
    /// Absolute path of the project's new folder, which must be empty or not
    /// exist. `Sites/<name>` in the home folder when left out.
    pub folder: Option<String>,
    /// PHP version such as `8.3`; the newest installed one when left out.
    pub php: Option<String>,
    /// `nginx` (default) or `apache`.
    pub server: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DetectArg {
    /// Absolute path of the project folder.
    pub folder: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct UpdateSiteArg {
    /// Site name as `list_sites` shows it.
    pub name: String,
    /// Absolute path of the folder to serve.
    pub root: Option<String>,
    /// Domain ending in `.test` or `.localhost`; `""` goes back to `<name>.test`.
    pub domain: Option<String>,
    /// Installed PHP version such as `8.3`; `""` turns PHP off.
    pub php: Option<String>,
    /// `nginx` or `apache`.
    pub server: Option<String>,
    /// App site: its port on 127.0.0.1.
    pub proxy: Option<u16>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct OnDemandArg {
    /// A web server (`nginx`, `apache`) or a service with a web page.
    pub service: String,
    /// On: it sleeps until its first request. Off: it runs only when started.
    pub enabled: bool,
    /// Minutes without requests before it stops (1-1440, default 15).
    #[serde(default)]
    pub idle_minutes: Option<u16>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ServiceVersionArg {
    /// Service name as `list_services` shows it (not PHP: sites choose theirs).
    pub service: String,
    /// An installed version or the start of one (`11.4`); `latest` for the
    /// newest installed.
    pub version: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DatabaseServiceArg {
    /// `mariadb` or `postgresql`.
    pub service: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DatabaseFileArg {
    /// `mariadb` or `postgresql`.
    pub service: String,
    pub database: String,
    /// Full path of the file.
    pub file: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PhpSettingsArg {
    /// Minor version as `php_settings` shows it (`8.4`).
    pub php: String,
    /// Memory a page may use, in MB.
    pub memory_mb: Option<u32>,
    /// Largest uploaded file, in MB.
    pub upload_mb: Option<u32>,
    /// Longest time a page may take, in seconds; 0 for no limit.
    pub max_seconds: Option<u32>,
    /// Extensions to turn on (true) or off (false), by name.
    #[serde(default)]
    pub extensions: std::collections::BTreeMap<String, bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SiteRoutesArg {
    /// Site name as `list_sites` shows it.
    pub name: String,
    /// The whole new list (empty removes all). Each sends a path and
    /// everything below it to a port on 127.0.0.1, path unchanged.
    pub routes: Vec<RouteArg>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RouteArg {
    /// Starts with `/`, such as `/socket` or `/api`.
    pub path: String,
    pub port: u16,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SiteRulesArg {
    /// Site name as `list_sites` shows it.
    pub name: String,
    /// The whole new text, for the inside of the site's Nginx `server` or
    /// Apache `VirtualHost` block; `""` removes it.
    pub rules: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SiteArg {
    /// Site name as `list_sites` shows it.
    pub name: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PluginFolderArg {
    /// Absolute path of a folder with plugin.toml on this computer.
    pub path: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PluginInstallArg {
    /// Plugin id as `list_available_plugins` shows it.
    pub id: String,
    /// Version such as `1.2` or `1.2.3`; the newest if omitted.
    #[serde(default)]
    pub version: Option<String>,
    /// Source name or URL; needed only when several sources offer the id.
    #[serde(default)]
    pub source: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PluginIdArg {
    /// Plugin id as `list_plugins` shows it.
    pub id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PluginSourceAddArg {
    /// https:// base URL holding index.json and index.json.sig.
    pub url: String,
    /// Hex Ed25519 public key the source signs its index with.
    pub key: String,
    /// Short name shown next to its plugins.
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PluginSourceArg {
    /// Source name or URL as `list_plugin_sources` shows it.
    pub source: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PluginRemoveArg {
    /// Plugin id as `list_plugins` shows it.
    pub id: String,
    /// Also delete its services' data and saved settings.
    #[serde(default)]
    pub purge: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ModuleSettingsArg {
    /// Module or plugin id.
    pub module: String,
    /// Setting key to new value, such as {"port": 2525}.
    pub values: std::collections::BTreeMap<String, Value>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RunActionArg {
    /// Module or plugin id.
    pub module: String,
    /// Action id, from list_module_actions.
    pub action: String,
    /// Input key to value, such as {"key": "user:1"}; missing inputs take
    /// their defaults.
    #[serde(default)]
    pub inputs: std::collections::BTreeMap<String, Value>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ModuleArg {
    /// Module id (`ge.javal.env.php`) or short name (`php`).
    pub module: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ToolArg {
    /// Tool such as `php`, `nginx`, `mariadb`; leave out for all.
    pub tool: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct InstallArg {
    /// Tool such as `php`.
    pub tool: String,
    /// Version or prefix (`8`, `8.3`, `8.3.14`); leave out for the newest.
    pub version: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RemoveVersionArg {
    pub tool: String,
    /// Exact installed version.
    pub version: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DbServiceArg {
    /// `mariadb` or `postgresql`.
    pub service: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct CreateDbArg {
    /// `mariadb` or `postgresql`.
    pub service: String,
    /// New database: a-z, 0-9 and `_`, starting with a letter or `_`.
    pub database: String,
    /// User that may use only this database (created, or its password reset).
    /// Recommended for apps; the reply then carries its password.
    pub user: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SetPasswordArg {
    /// `mariadb` or `postgresql`.
    pub service: String,
    /// The superuser (`root` / `postgres`) when left out.
    pub user: Option<String>,
    /// New password, 1-128 printable ASCII characters without spaces; random when left out.
    pub password: Option<String>,
}

fn reply(v: &Value) -> CallToolResult {
    let text = serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string());
    CallToolResult::success(vec![ContentBlock::text(text)])
}

impl JavalEnvMcp {
    pub fn new(opts: Options) -> Self {
        let mut tool_router = Self::tool_router();
        let names: Vec<String> = tool_router
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        for name in names {
            if needs(&name) > opts.level {
                tool_router.remove_route(&name);
            }
        }
        Self {
            audit: Audit::new(opts.audit.clone()),
            opts: Arc::new(opts),
            tool_router,
        }
    }

    /// Fail early when the audit log cannot be written: no unlogged calls.
    pub fn check_audit(&self) -> Result<(), ServeError> {
        self.audit.check().map_err(|source| ServeError::Audit {
            path: self.audit.path().to_path_buf(),
            source,
        })
    }

    /// Names of the tools this server offers.
    pub fn tool_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .tool_router
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        names.sort();
        names
    }

    async fn connect(&self) -> Result<DaemonClient, IpcError> {
        match &self.opts.daemon {
            Some(exe) => launch::connect_or_start(&self.opts.endpoint, exe).await,
            None => connect(&self.opts.endpoint).await,
        }
    }

    /// Superuser passwords, to mask wherever they show up.
    async fn known_secrets(&self, c: &mut DaemonClient) -> Vec<String> {
        let mut out = Vec::new();
        for service in DB_SERVICES {
            if let Ok(v) = c
                .call(method::DB_CREDENTIALS, json!({ "service": service }))
                .await
                && let Ok(cred) = serde_json::from_value::<DbCredentials>(v)
                && let Some(p) = cred.password
            {
                out.push(p);
            }
        }
        // Below full, plugin secret settings are masked wherever they show
        // up, such as a service log that prints its arguments.
        if self.opts.level < Level::Full
            && let Ok(v) = c.call(method::PLUGINS_LIST, json!({})).await
        {
            for id in v["plugins"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| p["id"].as_str())
            {
                if let Ok(settings) = c
                    .call(method::MODULES_SETTINGS, json!({ "module": id }))
                    .await
                {
                    out.extend(secret_setting_values(&settings));
                }
            }
        }
        out.retain(|s| !s.is_empty());
        out
    }

    /// Run daemon calls for `tool`, redact, audit and reply. `job` gets a
    /// connection and returns the reply value plus any secret it carries
    /// on purpose (a password the agent asked for), which is kept.
    async fn run<F, Fut>(&self, tool: &str, args: Value, job: F) -> Result<CallToolResult, McpError>
    where
        F: FnOnce(DaemonClient) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(Value, Vec<String>), IpcError>> + Send + 'static,
    {
        self.run_hiding(tool, args, Vec::new(), job).await
    }

    /// [`Self::run`], also masking `hide` (secret setting values or secret
    /// inputs) in the audit log, errors and the reply.
    async fn run_hiding<F, Fut>(
        &self,
        tool: &str,
        args: Value,
        hide: Vec<String>,
        job: F,
    ) -> Result<CallToolResult, McpError>
    where
        F: FnOnce(DaemonClient) -> Fut + Send + 'static,
        Fut: Future<Output = Result<(Value, Vec<String>), IpcError>> + Send + 'static,
    {
        let started = Instant::now();
        let changes = needs(tool) > Level::Read;
        // Secrets are fetched first, so a failed job is still redacted;
        // secrets in the arguments (a chosen password) are hidden too.
        let (client, mut secrets) = match self.connect().await {
            Ok(mut c) => {
                let secrets = self.known_secrets(&mut c).await;
                (Ok(c), secrets)
            }
            Err(e) => (Err(e), Vec::new()),
        };
        secrets.extend(hide.into_iter().filter(|h| !h.is_empty()));
        let arg_secrets = redact::secrets_in(&args);
        let logged_args = Redactor::new(secrets.clone()).json(&args);
        let audit = self.audit.clone();
        let level = self.opts.level.as_str();
        let tool = tool.to_owned();
        let write = move |status, error: Option<&str>, millis| {
            audit.write(&Record {
                at: audit::now_millis(),
                tool: &tool,
                level,
                arguments: &logged_args,
                status,
                error,
                millis,
            })
        };
        let audit_path = self.audit.path().to_path_buf();
        let audit_error = move |e: std::io::Error| {
            format!("cannot write the audit log {}: {e}", audit_path.display())
        };
        // A change is logged before it runs: if that fails, it does not run.
        if changes && client.is_ok() {
            write(Status::Started, None, None)
                .map_err(|e| McpError::internal_error(audit_error.clone()(e), None))?;
        }
        let me = self.clone();
        // In its own task, so a call the client cancels still finishes and
        // gets its closing audit line.
        let task = tokio::spawn(async move {
            let outcome = match client {
                Ok(c) => job(c).await,
                Err(e) => Err(e),
            };
            let (result, error) = match outcome {
                Ok((value, keep)) => {
                    let hide: Vec<String> = secrets
                        .iter()
                        .filter(|s| !keep.contains(s))
                        .cloned()
                        .collect();
                    let mut shown = Redactor::new(hide).json(&value);
                    // Restore what the agent asked to see (masked above); a
                    // URL holds it percent-encoded.
                    let keep: Vec<String> = keep
                        .iter()
                        .flat_map(|k| [k.clone(), redact::url_encoded(k)])
                        .collect();
                    restore(&mut shown, &value, &keep);
                    (reply(&shown), None)
                }
                Err(e) => {
                    // A failed change may have set a password the daemon
                    // then names in its error: read the secrets again.
                    if changes && let Ok(mut c) = me.connect().await {
                        secrets.extend(me.known_secrets(&mut c).await);
                    }
                    secrets.extend(arg_secrets);
                    let msg = Redactor::new(secrets).text(&e.to_string());
                    (
                        CallToolResult::error(vec![ContentBlock::text(msg.clone())]),
                        Some(msg),
                    )
                }
            };
            let status = if error.is_some() {
                Status::Failed
            } else {
                Status::Ok
            };
            let millis = Some(started.elapsed().as_millis());
            if let Err(e) = write(status, error.as_deref(), millis) {
                if !changes {
                    return Err(McpError::internal_error(audit_error(e), None));
                }
                // The change already ran and its `started` line is in the
                // log: report the real outcome so the agent does not repeat it.
                eprintln!("javal-env mcp: {}", audit_error(e));
            }
            Ok(result)
        });
        task.await
            .map_err(|e| McpError::internal_error(format!("tool call failed: {e}"), None))?
    }

    /// A call that returns module settings: `secret` values are hidden
    /// below full access.
    async fn settings_call(
        &self,
        tool: &str,
        rpc: &'static str,
        params: Value,
    ) -> Result<CallToolResult, McpError> {
        let reveal = self.opts.level >= Level::Full;
        let args = params.clone();
        self.run(tool, args, move |mut c| async move {
            let mut v = c.call(rpc, params).await?;
            if !reveal {
                mask_secret_settings(&mut v);
            }
            Ok((v, Vec::new()))
        })
        .await
    }

    async fn simple(
        &self,
        tool: &str,
        rpc: &'static str,
        params: Value,
    ) -> Result<CallToolResult, McpError> {
        let args = params.clone();
        self.run(tool, args, move |mut c| async move {
            Ok((c.call(rpc, params).await?, Vec::new()))
        })
        .await
    }
}

const HIDDEN: &str = "[redacted]";

/// The last `lines` lines of a masked log reply that still hold `search`.
fn visible_matches(found: CallToolResult, search: &str, lines: usize) -> CallToolResult {
    let search = search.to_lowercase();
    let text = found.content.first().and_then(|c| c.as_text());
    let Some(Ok(javal_env_core::rpc::LogsResult { lines: mut all })) =
        text.map(|t| serde_json::from_str(&t.text))
    else {
        return found; // an error message
    };
    all.retain(|l| l.to_lowercase().contains(&search));
    all.drain(..all.len().saturating_sub(lines));
    reply(&json!({ "lines": all }))
}

/// Values the agent gave for an action's `secret` inputs.
fn secret_inputs(
    info: Option<&Value>,
    given: &std::collections::BTreeMap<String, Value>,
) -> Vec<String> {
    info.and_then(|i| i["inputs"].as_array())
        .into_iter()
        .flatten()
        .filter(|i| i["kind"] == "secret")
        .filter_map(|i| given.get(i["key"].as_str()?)?.as_str().map(str::to_owned))
        .filter(|v| !v.is_empty())
        .collect()
}

/// Values of `secret` settings (and secret list fields) in a settings reply.
fn secret_setting_values(settings: &Value) -> Vec<String> {
    let (top, lists) = secret_shape(settings);
    let mut out = Vec::new();
    for s in settings["settings"].as_array().into_iter().flatten() {
        let Some(key) = s["key"].as_str() else {
            continue;
        };
        if top.iter().any(|t| t == key)
            && let Some(v) = s["value"].as_str()
        {
            out.push(v.to_owned());
        }
        if let Some((_, fields, _)) = lists.iter().find(|(k, _, _)| k == key) {
            for item in s["value"].as_array().into_iter().flatten() {
                for f in fields {
                    if let Some(v) = item[f].as_str() {
                        out.push(v.to_owned());
                    }
                }
            }
        }
    }
    out.retain(|v| !v.is_empty());
    out
}

/// Secret settings and list fields in a settings reply: top-level secret
/// keys, and per list key its secret fields and unique field.
type ListSecrets = Vec<(String, Vec<String>, Option<String>)>;

fn secret_shape(settings: &Value) -> (Vec<String>, ListSecrets) {
    let mut top = Vec::new();
    let mut lists = Vec::new();
    for s in settings["settings"].as_array().into_iter().flatten() {
        let Some(key) = s["key"].as_str() else {
            continue;
        };
        match s["kind"].as_str() {
            Some("secret") => top.push(key.to_owned()),
            Some("list") => {
                let fields: Vec<String> = s["fields"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|f| f["kind"] == "secret")
                    .filter_map(|f| f["key"].as_str().map(str::to_owned))
                    .collect();
                if !fields.is_empty() {
                    lists.push((
                        key.to_owned(),
                        fields,
                        s["unique"].as_str().map(str::to_owned),
                    ));
                }
            }
            _ => {}
        }
    }
    (top, lists)
}

/// In a settings patch from an agent, put back the stored value wherever it
/// sent a secret it only saw masked (a list item is matched by the list's
/// unique field). Returns the secret values the patch really sets, to keep
/// them out of the audit log.
fn restore_masked_secrets(
    values: &mut std::collections::BTreeMap<String, Value>,
    current: &Value,
) -> Result<Vec<String>, String> {
    let (top, lists) = secret_shape(current);
    let stored = |key: &str| {
        current["settings"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|s| s["key"] == key)
            .map(|s| s["value"].clone())
            .unwrap_or(Value::Null)
    };
    let mut secrets = Vec::new();
    for key in &top {
        match values.get(key) {
            Some(Value::String(v)) if v == HIDDEN => {
                values.remove(key);
            }
            Some(Value::String(v)) if !v.is_empty() => secrets.push(v.clone()),
            _ => {}
        }
    }
    for (key, fields, unique) in &lists {
        let Some(items) = values.get_mut(key).and_then(Value::as_array_mut) else {
            continue;
        };
        let old = stored(key);
        for (n, item) in items.iter_mut().enumerate() {
            for f in fields {
                match item.get(f) {
                    Some(Value::String(v)) if v == HIDDEN => {
                        let found = unique.as_ref().and_then(|u| {
                            old.as_array()?
                                .iter()
                                .find(|o| o[u] == item[u])
                                .map(|o| o[f].clone())
                        });
                        match found {
                            Some(real) => item[f] = real,
                            None => {
                                return Err(format!(
                                    "setting `{key}`, item {}: field `{f}` is hidden ({HIDDEN}); \
                                     send its real value",
                                    n + 1
                                ));
                            }
                        }
                    }
                    Some(Value::String(v)) if !v.is_empty() => secrets.push(v.clone()),
                    _ => {}
                }
            }
        }
    }
    Ok(secrets)
}

/// Hide the values of `secret` settings (and `secret` fields of list
/// settings) in a [`javal_env_core::rpc::ModuleSettings`] reply.
fn mask_secret_settings(v: &mut Value) {
    let Some(settings) = v.get_mut("settings").and_then(Value::as_array_mut) else {
        return;
    };
    let hide = |x: &mut Value| {
        if x.as_str().is_some_and(|s| !s.is_empty()) {
            *x = Value::String(HIDDEN.to_owned());
        }
    };
    for s in settings {
        match s["kind"].as_str() {
            Some("secret") => {
                hide(&mut s["value"]);
                hide(&mut s["default"]);
            }
            Some("list") => {
                let secret_fields: Vec<String> = s["fields"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|f| f["kind"] == "secret")
                    .filter_map(|f| f["key"].as_str().map(str::to_owned))
                    .collect();
                for part in ["value", "default"] {
                    for item in s[part].as_array_mut().into_iter().flatten() {
                        for f in &secret_fields {
                            if let Some(x) = item.get_mut(f) {
                                hide(x);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Put back, in `shown`, string values of `original` that are in `keep`
/// and were masked.
fn restore(shown: &mut Value, original: &Value, keep: &[String]) {
    match (shown, original) {
        (Value::String(s), Value::String(o)) if keep.iter().any(|k| o.contains(k.as_str())) => {
            *s = o.clone();
        }
        (Value::Array(a), Value::Array(b)) => {
            for (x, y) in a.iter_mut().zip(b) {
                restore(x, y, keep);
            }
        }
        (Value::Object(a), Value::Object(b)) => {
            for (k, x) in a.iter_mut() {
                if let Some(y) = b.get(k) {
                    restore(x, y, keep);
                }
            }
        }
        _ => {}
    }
}

#[tool_router]
impl JavalEnvMcp {
    #[tool(
        description = "Overview: daemon version and uptime, every service with its status and ports, and every site with its URL. Start here.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn status(&self) -> Result<CallToolResult, McpError> {
        self.run("status", json!({}), |mut c| async move {
            let daemon = c.call(method::STATUS, Value::Null).await?;
            let services = c.call(method::SERVICES_LIST, Value::Null).await?;
            let sites = c.call(method::SITES_LIST, Value::Null).await?;
            Ok((
                json!({ "daemon": daemon, "services": services["services"], "sites": sites["sites"] }),
                Vec::new(),
            ))
        })
        .await
    }

    #[tool(
        description = "List services (web servers, PHP pools, databases) with status, version, ports, PID and log file.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_services(&self) -> Result<CallToolResult, McpError> {
        self.simple("list_services", method::SERVICES_LIST, Value::Null)
            .await
    }

    #[tool(
        description = "Last lines of a service's log, for finding out why it failed or what a site did. Passwords are masked.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn service_logs(
        &self,
        Parameters(a): Parameters<LogsArg>,
    ) -> Result<CallToolResult, McpError> {
        let lines = a.lines.unwrap_or(100).min(1000);
        let Some(search) = a.search.filter(|s| !s.is_empty()) else {
            let params = json!({ "service": a.service, "lines": lines });
            return self
                .simple("service_logs", method::SERVICES_LOGS, params)
                .await;
        };
        // The daemon sees passwords in the log. A line that is found only by
        // its masked part must not show, or the agent could guess them.
        let params = json!({ "service": a.service, "lines": 5000, "search": search });
        let found = self
            .simple("service_logs", method::SERVICES_LOGS, params)
            .await?;
        Ok(visible_matches(found, &search, lines))
    }

    #[tool(
        description = "CPU and memory of each running service right now. Takes 2 to 4 seconds: the daemon samples only while someone asks.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn metrics(&self) -> Result<CallToolResult, McpError> {
        self.run("metrics", json!({}), |mut c| async move {
            // The daemon samples only while subscribed. The first sample of
            // a fresh sampler has no CPU rate yet, so take the second one.
            c.call(
                method::EVENTS_SUBSCRIBE,
                serde_json::to_value(TopicsParams {
                    topics: vec![topic::METRICS.into()],
                    log_lines: None,
                })?,
            )
            .await?;
            let wait = Duration::from_millis(METRICS_INTERVAL_MS * 3 + 1000);
            let mut latest = Vec::new();
            let mut seen = 0;
            tokio::time::timeout(wait, async {
                while seen < 2 {
                    if let Event::Metrics { samples } = c.next_event().await? {
                        latest = samples;
                        seen += 1;
                    }
                }
                Ok::<_, IpcError>(())
            })
            .await
            .map_err(|_| {
                IpcError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("no CPU sample from the daemon within {} s", wait.as_secs()),
                ))
            })??;
            let by_service: serde_json::Map<String, Value> = latest
                .into_iter()
                .map(|s| Ok((s.service.clone(), serde_json::to_value(s)?)))
                .collect::<Result<_, serde_json::Error>>()?;
            Ok((Value::Object(by_service), Vec::new()))
        })
        .await
    }

    #[tool(
        description = "List sites: domain, folder, PHP version, web server, HTTP and HTTPS URLs, and warnings.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_sites(&self) -> Result<CallToolResult, McpError> {
        self.simple("list_sites", method::SITES_LIST, Value::Null)
            .await
    }

    #[tool(
        description = "Look at a project folder before add_site: its framework, the folder to serve (Laravel's is `public`), whether it needs PHP, the port of its own dev server, and a site name.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn detect_project(
        &self,
        Parameters(a): Parameters<DetectArg>,
    ) -> Result<CallToolResult, McpError> {
        let params = json!({ "folder": a.folder });
        self.simple("detect_project", method::SITES_DETECT, params)
            .await
    }

    #[tool(
        description = "List installed plugins (modules that do not ship with Javal Env): version, source, whether each is on, the ports and commands it uses, and why it does not load when it does not.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_plugins(&self) -> Result<CallToolResult, McpError> {
        self.simple("list_plugins", method::PLUGINS_LIST, Value::Null)
            .await
    }

    #[tool(
        description = "A module's settings (such as a plugin's ports) with their current and default values.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn module_settings(
        &self,
        Parameters(a): Parameters<ModuleArg>,
    ) -> Result<CallToolResult, McpError> {
        self.settings_call(
            "module_settings",
            method::MODULES_SETTINGS,
            json!({ "module": a.module }),
        )
        .await
    }

    #[tool(
        description = "Change module settings; the module's running services restart. Values are checked against each setting's type and range.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn set_module_settings(
        &self,
        Parameters(a): Parameters<ModuleSettingsArg>,
    ) -> Result<CallToolResult, McpError> {
        // The settings as stored, to put back secrets the agent only saw
        // masked and to keep the new secret values out of the audit log.
        let current = match self.connect().await {
            Ok(mut c) => c
                .call(method::MODULES_SETTINGS, json!({ "module": a.module }))
                .await
                .ok(),
            Err(_) => None,
        };
        let mut values = a.values;
        let secrets = match &current {
            Some(cur) => restore_masked_secrets(&mut values, cur)
                .map_err(|e| McpError::invalid_params(e, None))?,
            None => Vec::new(),
        };
        let params = json!({ "module": a.module, "values": values });
        let reveal = self.opts.level >= Level::Full;
        let args = params.clone();
        self.run_hiding(
            "set_module_settings",
            args,
            secrets,
            move |mut c| async move {
                let mut v = c.call(method::MODULES_SET_SETTINGS, params).await?;
                if !reveal {
                    mask_secret_settings(&mut v);
                }
                Ok((v, Vec::new()))
            },
        )
        .await
    }

    #[tool(
        description = "Actions a module offers (such as flushing a cache), with the inputs each takes and whether it asks for confirmation.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_module_actions(
        &self,
        Parameters(a): Parameters<ModuleArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "list_module_actions",
            method::MODULES_ACTIONS,
            json!({ "module": a.module }),
        )
        .await
    }

    #[tool(
        description = "Run one of a module's actions and return its output. Actions that ask for confirmation (they delete or overwrite something) need full access.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn run_module_action(
        &self,
        Parameters(a): Parameters<RunActionArg>,
    ) -> Result<CallToolResult, McpError> {
        let full = self.opts.level >= Level::Full;
        // The action's definition: whether it asks first, and which inputs
        // are secret (kept out of the audit log).
        let info = match self.connect().await {
            Ok(mut c) => c
                .call(method::MODULES_ACTIONS, json!({ "module": a.module }))
                .await
                .ok()
                .and_then(|v| {
                    v["actions"]
                        .as_array()?
                        .iter()
                        .find(|x| x["id"] == a.action.as_str())
                        .cloned()
                }),
            Err(_) => None,
        };
        let asks = info.as_ref().is_some_and(|i| !i["confirm"].is_null());
        if asks && !full {
            return Err(McpError::invalid_params(
                format!(
                    "action `{}` asks for confirmation ({}); it needs full access, so ask the \
                     user to run it in the app or with `jve action`",
                    a.action,
                    info.as_ref()
                        .and_then(|i| i["confirm"].as_str())
                        .unwrap_or_default()
                ),
                None,
            ));
        }
        let mut hide = secret_inputs(info.as_ref(), &a.inputs);
        // Below full access, secret settings stay hidden even when an
        // action prints them.
        if !full
            && let Ok(mut c) = self.connect().await
            && let Ok(v) = c
                .call(method::MODULES_SETTINGS, json!({ "module": a.module }))
                .await
        {
            hide.extend(secret_setting_values(&v));
        }
        let params = json!({
            "module": a.module,
            "action": a.action,
            "inputs": a.inputs,
            "confirmed": asks && full,
        });
        let args = params.clone();
        self.run_hiding("run_module_action", args, hide, move |mut c| async move {
            Ok((
                c.call(method::MODULES_RUN_ACTION, params).await?,
                Vec::new(),
            ))
        })
        .await
    }

    #[tool(
        description = "Check a plugin folder on this computer and show what installing it would do (ports, commands, setup steps), without installing.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn inspect_plugin_folder(
        &self,
        Parameters(a): Parameters<PluginFolderArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "inspect_plugin_folder",
            method::PLUGINS_INSPECT_LOCAL,
            json!({ "path": a.path }),
        )
        .await
    }

    #[tool(
        description = "Install or update an unsigned plugin from a folder on this computer (for plugin authors). Its programs run with the user's rights; inspect it first.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn install_plugin_folder(
        &self,
        Parameters(a): Parameters<PluginFolderArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "install_plugin_folder",
            method::PLUGINS_INSTALL_LOCAL,
            json!({ "path": a.path }),
        )
        .await
    }

    #[tool(
        description = "Stop a plugin's services and delete it. With purge, its services' data and saved settings go too.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn remove_plugin(
        &self,
        Parameters(a): Parameters<PluginRemoveArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "remove_plugin",
            method::PLUGINS_REMOVE,
            json!({ "id": a.id, "purge": a.purge }),
        )
        .await
    }

    #[tool(
        description = "List plugins the official registry and the user's plugin sources offer: newest version, source, permissions (ports, commands, setup steps), installed version and whether an update is available.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn list_available_plugins(&self) -> Result<CallToolResult, McpError> {
        self.simple(
            "list_available_plugins",
            method::PLUGINS_AVAILABLE,
            Value::Null,
        )
        .await
    }

    #[tool(
        description = "List plugin sources: the official registry and registries the user added, with their signing keys.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_plugin_sources(&self) -> Result<CallToolResult, McpError> {
        self.simple(
            "list_plugin_sources",
            method::PLUGINS_SOURCES_LIST,
            Value::Null,
        )
        .await
    }

    #[tool(
        description = "Download, verify (signature, size, SHA-256, permissions) and install a plugin from a registry. Its programs run with the user's rights; show the user its permissions from list_available_plugins first.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn install_plugin(
        &self,
        Parameters(a): Parameters<PluginInstallArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "install_plugin",
            method::PLUGINS_INSTALL,
            json!({ "id": a.id, "version": a.version, "source": a.source }),
        )
        .await
    }

    #[tool(
        description = "Install the newest version of a plugin from the source it came from; its running services restart.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn update_plugin(
        &self,
        Parameters(a): Parameters<PluginIdArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "update_plugin",
            method::PLUGINS_UPDATE,
            json!({ "id": a.id }),
        )
        .await
    }

    #[tool(
        description = "Add a third-party plugin source. Only plugins signed with its key are accepted from it, and it cannot offer official (ge.javal.*) ids. Add only sources the user asked for.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn add_plugin_source(
        &self,
        Parameters(a): Parameters<PluginSourceAddArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "add_plugin_source",
            method::PLUGINS_SOURCES_ADD,
            json!({ "url": a.url, "key": a.key, "name": a.name }),
        )
        .await
    }

    #[tool(
        description = "Remove a user-added plugin source. Plugins installed from it stay but get no updates.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn remove_plugin_source(
        &self,
        Parameters(a): Parameters<PluginSourceArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "remove_plugin_source",
            method::PLUGINS_SOURCES_REMOVE,
            json!({ "source": a.source }),
        )
        .await
    }

    #[tool(
        description = "List modules (Nginx, Apache, PHP, MariaDB, PostgreSQL, phpMyAdmin, ...) with whether each is on and its installed versions.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_modules(&self) -> Result<CallToolResult, McpError> {
        self.simple("list_modules", method::MODULES_LIST, Value::Null)
            .await
    }

    #[tool(
        description = "Installed versions and the versions the registry offers for this computer, for one tool or all.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn list_versions(
        &self,
        Parameters(a): Parameters<ToolArg>,
    ) -> Result<CallToolResult, McpError> {
        let filter = json!({ "tool": a.tool });
        self.run("list_versions", filter.clone(), |mut c| async move {
            let installed = c.call(method::VERSIONS_INSTALLED, filter.clone()).await?;
            // The registry can be unreachable; installed versions still help.
            let available = match c.call(method::VERSIONS_AVAILABLE, filter).await {
                Ok(v) => v,
                Err(e) => json!({ "error": e.to_string() }),
            };
            Ok((
                json!({ "installed": installed["versions"], "available": available }),
                Vec::new(),
            ))
        })
        .await
    }

    #[tool(
        description = "How to connect to a database server: host, port, superuser and URL. The password is shown only when the server runs with --allow full.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn database_info(
        &self,
        Parameters(a): Parameters<DbServiceArg>,
    ) -> Result<CallToolResult, McpError> {
        let reveal = self.opts.level >= Level::Full;
        let params = json!({ "service": a.service });
        self.run("database_info", params.clone(), move |mut c| async move {
            let v = c.call(method::DB_CREDENTIALS, params).await?;
            let keep = match (reveal, v["password"].as_str()) {
                (true, Some(p)) => vec![p.to_string()],
                _ => Vec::new(),
            };
            Ok((v, keep))
        })
        .await
    }

    #[tool(
        description = "HTTPS: where the local certificate authority is and whether this computer trusts it.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn https_status(&self) -> Result<CallToolResult, McpError> {
        self.simple("https_status", method::TLS_STATUS, Value::Null)
            .await
    }

    #[tool(
        description = "Whether site names resolve: hosts helper state, names wanted and names mapped.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn hosts_status(&self) -> Result<CallToolResult, McpError> {
        self.simple("hosts_status", method::HOSTS_STATUS, Value::Null)
            .await
    }

    #[tool(
        description = "Front proxy on ports 80/443: whether it is on and running, its ports, and which web server (and internal port) each site name goes to.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn proxy_status(&self) -> Result<CallToolResult, McpError> {
        self.simple("proxy_status", method::PROXY_STATUS, Value::Null)
            .await
    }

    #[tool(
        description = "Whether a newer Javal Env is out, and the page to get it from. It installs nothing.",
        annotations(read_only_hint = true, open_world_hint = true)
    )]
    async fn check_for_update(&self) -> Result<CallToolResult, McpError> {
        self.simple(
            "check_for_update",
            method::APP_NEWEST,
            json!({ "refresh": true }),
        )
        .await
    }

    #[tool(
        description = "Install the newest Javal Env (check_for_update tells whether one is out; can_install, whether this works here). Every service and this connection's daemon stop for about a minute; the app then opens and starts what ran again. Ask the user first.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn install_update(&self) -> Result<CallToolResult, McpError> {
        self.simple("install_update", method::APP_UPDATE, Value::Null)
            .await
    }

    #[tool(
        description = "Start a service (and the PHP pools its sites need). Returns its new status.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn start_service(
        &self,
        Parameters(a): Parameters<ServiceArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "start_service",
            method::SERVICES_START,
            json!({ "service": a.service }),
        )
        .await
    }

    #[tool(
        description = "Stop a service. Sites it serves stop answering until it starts again.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn stop_service(
        &self,
        Parameters(a): Parameters<ServiceArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "stop_service",
            method::SERVICES_STOP,
            json!({ "service": a.service }),
        )
        .await
    }

    #[tool(
        description = "Restart a service, for example after changing its configuration.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn restart_service(
        &self,
        Parameters(a): Parameters<ServiceArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "restart_service",
            method::SERVICES_RESTART,
            json!({ "service": a.service }),
        )
        .await
    }

    #[tool(
        description = "Make a service run on demand: it sleeps until the first request (web servers nginx and apache, through the front proxy) or connection to its port (databases, caches, mail and others) starts it, and stops after idle_minutes without use. Off: it runs only when started.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn set_service_on_demand(
        &self,
        Parameters(a): Parameters<OnDemandArg>,
    ) -> Result<CallToolResult, McpError> {
        let mut params = json!({ "service": a.service, "enabled": a.enabled });
        if let Some(m) = a.idle_minutes {
            params["idle_minutes"] = json!(m);
        }
        self.simple(
            "set_service_on_demand",
            method::SERVICES_SET_ON_DEMAND,
            params,
        )
        .await
    }

    #[tool(
        description = "Choose which installed version a service runs; a running service restarts on it. A database cannot go back to an older release once a newer one has used its data, so ask the user before moving a database to a newer release.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn set_service_version(
        &self,
        Parameters(a): Parameters<ServiceVersionArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "set_service_version",
            method::SERVICES_SET_VERSION,
            json!({ "service": a.service, "version": a.version }),
        )
        .await
    }

    #[tool(
        description = "Limits (memory, upload, time) and extensions of every installed PHP minor version. They hold for its sites and for php on the command line.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn php_settings(&self) -> Result<CallToolResult, McpError> {
        self.simple("php_settings", method::PHP_LIST, Value::Null)
            .await
    }

    #[tool(
        description = "Change limits or extensions of one PHP minor version; what is left out stays. Its running workers restart. An extension PHP does not ship (xdebug) is downloaded from the signed registry. Xdebug listens for requests with XDEBUG_TRIGGER and connects to port 9003.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn set_php_settings(
        &self,
        Parameters(a): Parameters<PhpSettingsArg>,
    ) -> Result<CallToolResult, McpError> {
        let p = PhpSetParams {
            php: a.php,
            memory_mb: a.memory_mb,
            upload_mb: a.upload_mb,
            max_seconds: a.max_seconds,
            extensions: a.extensions,
        };
        self.simple("set_php_settings", method::PHP_SET, json!(p))
            .await
    }

    #[tool(
        description = "Serve a folder as a local site at <name>.test (HTTP and HTTPS), optionally with PHP, or give a dev server on a local port a .test name (proxy). Returns its URLs. A site with the same name is replaced; its path rules are kept (check list_sites first).",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn add_site(
        &self,
        Parameters(a): Parameters<AddSiteArg>,
    ) -> Result<CallToolResult, McpError> {
        let params = json!({
            "name": a.name, "root": a.root, "domain": a.domain, "php": a.php, "server": a.server,
            "proxy": a.proxy,
        });
        self.simple("add_site", method::SITES_ADD, strip_nulls(params))
            .await
    }

    #[tool(
        description = "Make a new project from a template in a new folder and serve it at <name>.test: laravel (made by Composer), wordpress (with its own MariaDB database), php (one empty page). The error says what to install first. Can take minutes. For a project that exists, use add_site.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn create_site(
        &self,
        Parameters(a): Parameters<CreateSiteArg>,
    ) -> Result<CallToolResult, McpError> {
        let params = json!({
            "name": a.name, "template": a.template, "folder": a.folder, "php": a.php,
            "server": a.server,
        });
        self.simple("create_site", method::SITES_CREATE, strip_nulls(params))
            .await
    }

    #[tool(
        description = "Change a site's PHP version, web server, folder, domain or app port. What you leave out stays as it is, so prefer this to add_site for a site that exists. Applies at once while its web server runs.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn update_site(
        &self,
        Parameters(a): Parameters<UpdateSiteArg>,
    ) -> Result<CallToolResult, McpError> {
        let params = json!({
            "name": a.name, "root": a.root, "domain": a.domain, "php": a.php, "server": a.server,
            "proxy": a.proxy,
        });
        self.simple("update_site", method::SITES_UPDATE, strip_nulls(params))
            .await
    }

    #[tool(
        description = "Replace a site's path rules: each sends a path (and everything below it) to another port on 127.0.0.1, such as /socket to a WebSocket server on 6001. Served by the front proxy. Read the current rules with list_sites first.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn set_site_routes(
        &self,
        Parameters(a): Parameters<SiteRoutesArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "set_site_routes",
            method::SITES_SET_ROUTES,
            json!({ "name": a.name, "routes": a.routes }),
        )
        .await
    }

    #[tool(
        description = "A site's web server config: the user's own rules, the file they are in, and the whole config the server uses.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn site_config(
        &self,
        Parameters(a): Parameters<SiteArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "site_config",
            method::SITES_CONFIG,
            json!({ "name": a.name }),
        )
        .await
    }

    #[tool(
        description = "Replace the user's own Nginx or Apache rules of a site and reload the server. The server checks them first; if it refuses them, nothing changes. Read the current rules with site_config first.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn set_site_config(
        &self,
        Parameters(a): Parameters<SiteRulesArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "set_site_config",
            method::SITES_SET_CONFIG,
            json!({ "name": a.name, "rules": a.rules }),
        )
        .await
    }

    #[tool(
        description = "Stop serving a site. Its folder and files are not touched.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn remove_site(
        &self,
        Parameters(a): Parameters<SiteArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "remove_site",
            method::SITES_REMOVE,
            json!({ "name": a.name }),
        )
        .await
    }

    #[tool(
        description = "Turn a module on: its commands work in terminals and its services can start.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn enable_module(
        &self,
        Parameters(a): Parameters<ModuleArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "enable_module",
            method::MODULES_ENABLE,
            json!({ "module": a.module }),
        )
        .await
    }

    #[tool(
        description = "Turn a module off: its services stop being offered and its commands go away. Installed versions and data stay.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn disable_module(
        &self,
        Parameters(a): Parameters<ModuleArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "disable_module",
            method::MODULES_DISABLE,
            json!({ "module": a.module }),
        )
        .await
    }

    #[tool(
        description = "Download, verify (signed registry) and install a version of a tool, and turn its module on. Can take minutes.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    async fn install_version(
        &self,
        Parameters(a): Parameters<InstallArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "install_version",
            method::VERSIONS_INSTALL,
            strip_nulls(json!({ "tool": a.tool, "version": a.version })),
        )
        .await
    }

    #[tool(
        description = "Create a database, best with its own new user limited to it. The reply has the user's password and a connection URL, for the app's settings (.env). An existing user is refused below the `full` level (its password would change).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn create_database(
        &self,
        Parameters(a): Parameters<CreateDbArg>,
    ) -> Result<CallToolResult, McpError> {
        let with_user = a.user.is_some();
        // Changing an existing user's password needs `full`, as in
        // set_database_password.
        let new_only = self.opts.level < Level::Full;
        let params = strip_nulls(json!({
            "service": a.service,
            "database": a.database,
            "user": a.user,
            "require_new_user": new_only.then_some(true),
        }));
        self.run("create_database", params.clone(), move |mut c| async move {
            let v = c.call(method::DB_CREATE, params).await?;
            // A new user's password is the point of the call; without a user
            // the reply describes the superuser, whose password stays hidden.
            let keep = match (with_user, v["password"].as_str()) {
                (true, Some(p)) => vec![p.to_string()],
                _ => Vec::new(),
            };
            Ok((v, keep))
        })
        .await
    }

    #[tool(
        description = "Names and sizes of the databases in MariaDB or PostgreSQL. Starts the server when it sleeps.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_databases(
        &self,
        Parameters(a): Parameters<DatabaseServiceArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "list_databases",
            method::DB_LIST,
            json!({ "service": a.service }),
        )
        .await
    }

    #[tool(
        description = "Write a database to a new SQL file on this computer (.sql, or .sql.gz for a packed one). A file that exists is not replaced.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn export_database(
        &self,
        Parameters(a): Parameters<DatabaseFileArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "export_database",
            method::DB_EXPORT,
            json!({ "service": a.service, "database": a.database, "file": a.file }),
        )
        .await
    }

    #[tool(
        description = "Run an SQL file (.sql, .sql.gz, or a pg_dump -Fc archive) in a database, which is created when it does not exist. Tables the file also has are usually replaced, and the SQL runs with the superuser's rights: ask the user first, and export the database when it holds anything.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn import_database(
        &self,
        Parameters(a): Parameters<DatabaseFileArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "import_database",
            method::DB_IMPORT,
            json!({ "service": a.service, "database": a.database, "file": a.file }),
        )
        .await
    }

    #[tool(
        description = "Set a database user's password (the superuser when no user is given). Returns the new details including the password.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn set_database_password(
        &self,
        Parameters(a): Parameters<SetPasswordArg>,
    ) -> Result<CallToolResult, McpError> {
        let params =
            strip_nulls(json!({ "service": a.service, "user": a.user, "password": a.password }));
        self.run(
            "set_database_password",
            params.clone(),
            move |mut c| async move {
                let v = c.call(method::DB_SET_PASSWORD, params).await?;
                let keep = v["password"]
                    .as_str()
                    .map(|p| vec![p.to_string()])
                    .unwrap_or_default();
                Ok((v, keep))
            },
        )
        .await
    }

    #[tool(
        description = "Delete an installed version's files. Data folders and sites stay.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn remove_version(
        &self,
        Parameters(a): Parameters<RemoveVersionArg>,
    ) -> Result<CallToolResult, McpError> {
        self.simple(
            "remove_version",
            method::VERSIONS_REMOVE,
            json!({ "tool": a.tool, "version": a.version }),
        )
        .await
    }

    #[tool(
        description = "Trust the local certificate authority for this user, so browsers accept the .test sites' HTTPS. Windows shows a confirmation.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn trust_https(&self) -> Result<CallToolResult, McpError> {
        self.simple("trust_https", method::TLS_TRUST, Value::Null)
            .await
    }

    #[tool(
        description = "Stop trusting the local certificate authority. HTTPS sites then show certificate warnings.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn untrust_https(&self) -> Result<CallToolResult, McpError> {
        self.simple("untrust_https", method::TLS_UNTRUST, Value::Null)
            .await
    }

    #[tool(
        description = "Install the hosts helper service so .test names resolve. Windows asks the user for admin approval.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn install_hosts_helper(&self) -> Result<CallToolResult, McpError> {
        self.simple("install_hosts_helper", method::HELPER_INSTALL, Value::Null)
            .await
    }

    #[tool(
        description = "Remove the hosts helper service and every Javal Env hosts entry.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn uninstall_hosts_helper(&self) -> Result<CallToolResult, McpError> {
        self.simple(
            "uninstall_hosts_helper",
            method::HELPER_UNINSTALL,
            Value::Null,
        )
        .await
    }
}

/// Drop `null` members, which the daemon reads as "not given" anyway.
fn strip_nulls(v: Value) -> Value {
    match v {
        Value::Object(o) => Value::Object(o.into_iter().filter(|(_, x)| !x.is_null()).collect()),
        other => other,
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for JavalEnvMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("javal-env", env!("CARGO_PKG_VERSION")))
            .with_instructions(format!(
                "Javal Env runs a local web development environment: web servers (Nginx, Apache), PHP, \
                 MariaDB and PostgreSQL, serving folders as sites at <name>.test. Call `status` first. \
                 Allow level: {}. Secrets are masked as [redacted]; every call is logged for the user.",
                self.opts.level.as_str()
            ))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error("cannot write the audit log {path}: {source}")]
    Audit {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("MCP handshake failed: {0}")]
    Init(Box<rmcp::service::ServerInitializeError>),
    #[error("MCP server stopped: {0}")]
    Join(#[from] tokio::task::JoinError),
}

/// Serve MCP on stdin/stdout until the client goes away.
pub async fn serve_stdio(opts: Options) -> Result<(), ServeError> {
    let server = JavalEnvMcp::new(opts);
    server.check_audit()?;
    let service = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|e| ServeError::Init(Box::new(e)))?;
    service.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_has_an_explicit_level() {
        let server = JavalEnvMcp::new(Options {
            endpoint: Endpoint::new("unused"),
            daemon: None,
            level: Level::Full,
            audit: PathBuf::from("unused.log"),
        });
        let names = server.tool_names();
        assert_eq!(names.len(), NEEDS.len());
        for name in names {
            assert!(
                NEEDS.iter().any(|(t, _)| *t == name),
                "{name} is missing from NEEDS"
            );
        }
        assert_eq!(
            needs("not_a_tool"),
            Level::Full,
            "unknown tools fail closed"
        );
    }

    #[test]
    fn secret_settings_are_masked() {
        let mut v = json!({"module": "x", "settings": [
            {"key": "token", "kind": "secret", "value": "s3cret", "default": ""},
            {"key": "name", "kind": "string", "value": "bob", "default": "a"},
            {"key": "users", "kind": "list", "value": [
                {"name": "ann", "password": "pw1"},
                {"name": "ben", "password": ""}
            ], "fields": [
                {"key": "name", "kind": "string"},
                {"key": "password", "kind": "secret"}
            ]}
        ]});
        mask_secret_settings(&mut v);
        assert_eq!(v["settings"][0]["value"], "[redacted]");
        assert_eq!(v["settings"][0]["default"], "");
        assert_eq!(v["settings"][1]["value"], "bob");
        assert_eq!(v["settings"][2]["value"][0]["password"], "[redacted]");
        assert_eq!(v["settings"][2]["value"][0]["name"], "ann");
        assert_eq!(v["settings"][2]["value"][1]["password"], "");
    }

    #[test]
    fn masked_secrets_are_put_back() {
        let current = json!({"settings": [
            {"key": "token", "kind": "secret", "value": "old-token"},
            {"key": "users", "kind": "list", "unique": "name",
             "value": [{"name": "ann", "password": "pw1"}],
             "fields": [{"key": "name", "kind": "string"}, {"key": "password", "kind": "secret"}]}
        ]});
        let mut values = std::collections::BTreeMap::from([
            ("token".to_owned(), json!("[redacted]")),
            (
                "users".to_owned(),
                json!([
                    {"name": "ann", "password": "[redacted]"},
                    {"name": "ben", "password": "new-pw"}
                ]),
            ),
        ]);
        let secrets = restore_masked_secrets(&mut values, &current).expect("restore");
        assert!(!values.contains_key("token"));
        assert_eq!(values["users"][0]["password"], "pw1");
        assert_eq!(values["users"][1]["password"], "new-pw");
        assert_eq!(secrets, vec!["new-pw".to_owned()]);
        let mut unknown = std::collections::BTreeMap::from([(
            "users".to_owned(),
            json!([{"name": "zed", "password": "[redacted]"}]),
        )]);
        assert!(restore_masked_secrets(&mut unknown, &current).is_err());
    }

    #[test]
    fn secret_values_and_inputs_are_found() {
        let settings = json!({"settings": [
            {"key": "token", "kind": "secret", "value": "tok"},
            {"key": "name", "kind": "string", "value": "bob"},
            {"key": "users", "kind": "list", "value": [{"name": "a", "pw": "p1"}, {"name": "b", "pw": ""}],
             "fields": [{"key": "name", "kind": "string"}, {"key": "pw", "kind": "secret"}]}
        ]});
        assert_eq!(secret_setting_values(&settings), ["tok", "p1"]);
        let info = json!({"inputs": [{"key": "pass", "kind": "secret"}, {"key": "user", "kind": "string"}]});
        let given = std::collections::BTreeMap::from([
            ("pass".to_owned(), json!("s3")),
            ("user".to_owned(), json!("ann")),
        ]);
        assert_eq!(secret_inputs(Some(&info), &given), ["s3"]);
        assert!(secret_inputs(None, &given).is_empty());
    }
}
