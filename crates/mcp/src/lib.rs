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
use std::time::Instant;

use audit::{Audit, Record};
use javal_env_core::ipc::{Endpoint, IpcError, connect};
use javal_env_core::launch::{self, DaemonClient};
use javal_env_core::rpc::{DbCredentials, method};
use redact::Redactor;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{
    ErrorData as McpError, ServerHandler, ServiceExt, schemars, tool, tool_handler, tool_router,
};
use serde::Deserialize;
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

impl std::str::FromStr for Level {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "read" => Ok(Self::Read),
            "change" => Ok(Self::Change),
            "full" => Ok(Self::Full),
            other => Err(format!(
                "unknown allow level `{other}`: use read, change or full"
            )),
        }
    }
}

/// Level each tool needs. Tools not listed need [`Level::Read`].
const NEEDS: [(&str, Level); 15] = [
    ("start_service", Level::Change),
    ("stop_service", Level::Change),
    ("restart_service", Level::Change),
    ("add_site", Level::Change),
    ("remove_site", Level::Change),
    ("enable_module", Level::Change),
    ("disable_module", Level::Change),
    ("install_version", Level::Change),
    ("create_database", Level::Change),
    ("set_database_password", Level::Full),
    ("remove_version", Level::Full),
    ("trust_https", Level::Full),
    ("untrust_https", Level::Full),
    ("install_hosts_helper", Level::Full),
    ("uninstall_hosts_helper", Level::Full),
];

pub fn needs(tool: &str) -> Level {
    NEEDS
        .iter()
        .find(|(t, _)| *t == tool)
        .map_or(Level::Read, |(_, l)| *l)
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
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AddSiteArg {
    /// Short name: lowercase letters, digits and `-`. The site opens at `<name>.test`.
    pub name: String,
    /// Absolute path of the folder to serve (for Laravel, its `public` folder).
    pub root: String,
    /// Other domain ending in `.test` or `.localhost`.
    pub domain: Option<String>,
    /// PHP version such as `8.3`; leave out for static files.
    pub php: Option<String>,
    /// `nginx` (default, ports 80/443) or `apache` (ports 8080/8443).
    pub server: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SiteArg {
    /// Site name as `list_sites` shows it.
    pub name: String,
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
        out
    }

    /// Run daemon calls for `tool`, redact, audit and reply. `job` gets a
    /// connection and returns the reply value plus any secret it carries
    /// on purpose (a password the agent asked for), which is kept.
    async fn run<F, Fut>(&self, tool: &str, args: Value, job: F) -> Result<CallToolResult, McpError>
    where
        F: FnOnce(DaemonClient) -> Fut,
        Fut: Future<Output = Result<(Value, Vec<String>), IpcError>>,
    {
        let started = Instant::now();
        // Secrets are fetched first, so a failed job is still redacted.
        let mut secrets = Vec::new();
        let outcome = match self.connect().await {
            Ok(mut c) => {
                secrets = self.known_secrets(&mut c).await;
                job(c).await
            }
            Err(e) => Err(e),
        };
        let (result, error) = match outcome {
            Ok((value, keep)) => {
                let hide: Vec<String> = secrets
                    .iter()
                    .filter(|s| !keep.contains(s))
                    .cloned()
                    .collect();
                let r = Redactor::new(hide);
                let mut shown = r.json(&value);
                // Restore what the agent asked to see (masked by key above).
                restore(&mut shown, &value, &keep);
                (reply(&shown), None)
            }
            Err(e) => {
                // The agent sees the daemon's reason; its secrets stay hidden.
                let msg = Redactor::new(secrets.clone()).text(&e.to_string());
                (
                    CallToolResult::error(vec![ContentBlock::text(msg.clone())]),
                    Some(msg),
                )
            }
        };
        let redactor = Redactor::new(secrets);
        let logged_args = redactor.json(&args);
        let logged_error = error.as_deref().map(|e| redactor.text(e));
        let record = Record {
            at: audit::now_millis(),
            tool,
            level: self.opts.level.as_str(),
            arguments: &logged_args,
            ok: error.is_none(),
            error: logged_error.as_deref(),
            millis: started.elapsed().as_millis(),
        };
        self.audit.write(&record).map_err(|e| {
            McpError::internal_error(
                format!(
                    "cannot write the audit log {}: {e}",
                    self.audit.path().display()
                ),
                None,
            )
        })?;
        Ok(result)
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
        self.simple(
            "service_logs",
            method::SERVICES_LOGS,
            json!({ "service": a.service, "lines": lines }),
        )
        .await
    }

    #[tool(
        description = "CPU and memory of each running service, latest sample (sampled every 2 s while asked).",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn metrics(&self) -> Result<CallToolResult, McpError> {
        self.run("metrics", json!({}), |mut c| async move {
            let h = c.call(method::METRICS_HISTORY, json!({})).await?;
            // Latest sample per service; the history is oldest first.
            let mut latest = serde_json::Map::new();
            if let Some(samples) = h["samples"].as_array() {
                for s in samples {
                    if let Some(name) = s["service"].as_str() {
                        latest.insert(name.to_string(), s.clone());
                    }
                }
            }
            Ok((Value::Object(latest), Vec::new()))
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
        description = "Serve a folder as a local site at <name>.test (HTTP and HTTPS), optionally with PHP. Returns its URLs.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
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
        });
        self.simple("add_site", method::SITES_ADD, strip_nulls(params))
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
        description = "Download, verify (signed registry) and install a version of a tool. Can take minutes.",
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
        description = "Create a database, best with its own user limited to it. The reply has the user's password and a connection URL, for the app's settings (.env).",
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
        let params =
            strip_nulls(json!({ "service": a.service, "database": a.database, "user": a.user }));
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
