//! The `javal-env` command line (also installed as `jve`).

// Unsafe only in `detached` (Windows process creation).
#![deny(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use javal_env_core::ipc::{Endpoint, IpcError, connect};
use javal_env_core::module::{BUILTIN_PREFIX, Catalog};
use javal_env_core::paths::Paths;
use javal_env_core::registry::{SignatureFile, key_id, sign};
use javal_env_core::resolve::resolve_binary;
use javal_env_core::rpc::{
    AvailableResult, DbCreateParams, DbCredentials, DbPasswordParams, Event, HostsStatus,
    InstallParams, InstallResult, InstalledResult, LogsParams, LogsResult, ModuleInfo,
    ModuleParams, ModulesResult, RemoveParams, ServiceInfo, ServiceParams, ServicesResult,
    SiteAddParams, SiteInfo, SiteParams, SiteRemoved, SitesResult, StatusResult, TlsStatus,
    ToolFilter, TopicsParams, method, topic,
};
use serde_json::Value;

#[derive(Debug, Parser)]
#[command(
    name = "javal-env",
    version,
    about = "Javal Env: local development environment manager",
    after_help = "`jve` is a short alias for `javal-env`."
)]
struct Cli {
    /// Override the daemon endpoint (pipe name on Windows, socket path elsewhere).
    #[arg(long, global = true, env = "JAVAL_ENV_ENDPOINT")]
    endpoint: Option<String>,

    /// Print machine-readable JSON.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Manage the background daemon.
    Daemon {
        #[command(subcommand)]
        action: DaemonCmd,
    },
    /// Show where Javal Env keeps its files.
    Paths,
    /// Show which executable a tool resolves to in the current folder.
    Which {
        /// Tool name, e.g. `php` or `mysql`.
        tool: String,
    },
    /// List installed versions, or with `--available` what the registry offers.
    Versions {
        /// Only this tool.
        tool: Option<String>,
        /// Ask the registry instead of listing installed versions.
        #[arg(long, short)]
        available: bool,
    },
    /// Download, verify and install a tool version.
    Install {
        /// Tool name, e.g. `php`.
        tool: String,
        /// Version or prefix (`8.3`, `8.3.14`); latest if omitted.
        version: Option<String>,
    },
    /// Delete an installed version.
    Uninstall {
        tool: String,
        /// Exact installed version.
        version: String,
    },
    /// List modules and whether each one is on.
    Modules,
    /// Turn a module on (creates its shims).
    Enable {
        /// Module name (`php`) or id (`ge.javal.env.php`).
        module: String,
    },
    /// Turn a module off (removes its shims; installed versions stay).
    Disable {
        /// Module name (`php`) or id (`ge.javal.env.php`).
        module: String,
    },
    /// List services and their state.
    Services,
    /// Start a service, e.g. `nginx`.
    Start { service: String },
    /// Stop a service.
    Stop { service: String },
    /// Restart a service.
    Restart { service: String },
    /// Show how to connect to a database, change a password or create a
    /// database.
    Db {
        /// `mariadb` or `postgresql`.
        service: String,
        #[command(subcommand)]
        action: Option<DbCmd>,
    },
    /// Show the end of a service's log.
    Logs {
        service: String,
        /// Number of lines.
        #[arg(long, short = 'n', default_value_t = 50)]
        lines: usize,
        /// Keep printing new lines as they are written (Ctrl+C to stop).
        #[arg(long, short = 'f')]
        follow: bool,
    },
    /// Live CPU and memory of running services (Ctrl+C to stop).
    Top,
    /// List sites.
    Sites,
    /// Add or remove a site.
    Site {
        #[command(subcommand)]
        action: SiteCmd,
    },
    /// Site names in the hosts file, through the Windows helper service.
    Helper {
        #[command(subcommand)]
        action: HelperCmd,
    },
    /// HTTPS: the local certificate authority that signs site certificates.
    Tls {
        #[command(subcommand)]
        action: TlsCmd,
    },
    /// Tools for people who publish a registry.
    Registry {
        #[command(subcommand)]
        action: RegistryCmd,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Subcommand)]
enum HelperCmd {
    /// Show whether the helper runs and which names it maps.
    Status,
    /// Install the helper service (Windows asks for admin approval once).
    Install,
    /// Remove the helper service and every Javal Env hosts entry.
    Uninstall,
    /// Send every site name to the helper again.
    Sync,
}

#[derive(Debug, Subcommand)]
enum DbCmd {
    /// Change a password (root / postgres unless --user). Before the first
    /// start, sets the password the database is created with.
    Password {
        /// New password; a random one when omitted.
        password: Option<String>,
        /// User whose password changes.
        #[arg(long)]
        user: Option<String>,
    },
    /// Create a database, and with --user a user that may only use it.
    Create {
        /// Database name: a-z, 0-9 and `_`.
        database: String,
        /// User to create (or reset) with all rights on this database.
        #[arg(long)]
        user: Option<String>,
        /// Password for --user; a random one when omitted.
        #[arg(long, requires = "user")]
        password: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, Subcommand)]
enum TlsCmd {
    /// Show where the CA is and whether this computer trusts it.
    Status,
    /// Trust the CA for the current user (Windows asks you to confirm).
    Trust,
    /// Stop trusting the CA (the files stay).
    Untrust,
}

#[derive(Debug, Subcommand)]
enum SiteCmd {
    /// Serve a folder as `<name>.test` (adding again replaces the site).
    Add {
        /// Site name: a-z, 0-9 and `-`.
        name: String,
        /// Folder to serve; the current folder if omitted.
        path: Option<PathBuf>,
        /// PHP version for this site (`8.3`, `latest`); static files only if omitted.
        #[arg(long)]
        php: Option<String>,
        /// Host name ending in .test or .localhost; `<name>.test` if omitted.
        #[arg(long)]
        domain: Option<String>,
        /// Web server: nginx (default, port 80) or apache (port 8080).
        #[arg(long, value_parser = ["nginx", "apache"])]
        server: Option<String>,
    },
    /// Remove a site (its files are not touched).
    #[command(alias = "rm")]
    Remove { name: String },
}

#[derive(Debug, Subcommand)]
enum RegistryCmd {
    /// Create an Ed25519 signing key. Prints the public key to trust.
    Keygen {
        /// Where to write the secret key (hex). Refuses to overwrite.
        #[arg(long)]
        out: PathBuf,
    },
    /// Sign an `index.json`, writing `index.json.sig` next to it.
    Sign {
        /// The index file to sign.
        index: PathBuf,
        /// Secret key file from `registry keygen`.
        #[arg(long)]
        key: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
enum DaemonCmd {
    /// Start the daemon in the background if it is not running.
    Start,
    /// Ask the daemon to exit.
    Stop,
    /// Show whether the daemon is running.
    Status,
}

/// Entry point shared by the `javal-env` and `jve` binaries.
pub fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(cli)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> anyhow::Result<ExitCode> {
    let paths = Paths::from_env()?;
    let endpoint = cli
        .endpoint
        .clone()
        .map(Endpoint::new)
        .unwrap_or_else(|| Endpoint::for_paths(&paths));

    match cli.command {
        Cmd::Paths => {
            let rows = [
                ("data", paths.data_dir().to_path_buf()),
                ("config", paths.config_dir().to_path_buf()),
                ("runtime", paths.runtime_dir().to_path_buf()),
                ("versions", paths.versions_dir()),
                ("shims", paths.shims_dir()),
                ("logs", paths.logs_dir()),
            ];
            if cli.json {
                let map: serde_json::Map<String, Value> = rows
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), Value::String(v.display().to_string())))
                    .collect();
                println!("{}", Value::Object(map));
            } else {
                for (k, v) in rows {
                    println!("{k:<9} {}", v.display());
                }
                println!("{:<9} {endpoint}", "endpoint");
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Which { tool } => {
            let cwd = std::env::current_dir()?;
            // `jve which mysqld` looks inside the mysql versions.
            let catalog = Catalog::builtin()?;
            let owner = catalog.tool_for_binary(&tool).unwrap_or(&tool).to_owned();
            let r = resolve_binary(&paths, &cwd, &owner, &tool)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "tool": r.tool,
                        "version": r.version,
                        "executable": r.executable,
                        "requested_by": r.requested_by,
                    })
                );
            } else {
                println!("{}", r.executable.display());
                let why = r
                    .requested_by
                    .map(|p| format!("requested by {}", p.display()))
                    .unwrap_or_else(|| "highest installed version".into());
                eprintln!("{} {} ({why})", r.tool, r.version);
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Daemon { action } => daemon(action, &endpoint, cli.json).await,
        Cmd::Versions { tool, available } => {
            let mut c = client(&endpoint).await?;
            let filter = serde_json::to_value(ToolFilter { tool })?;
            if available {
                let r: AvailableResult = c.call_as(method::VERSIONS_AVAILABLE, filter).await?;
                if cli.json {
                    println!("{}", serde_json::to_string(&r)?);
                } else if r.tools.is_empty() {
                    println!("nothing available for {}", r.platform);
                } else {
                    for t in &r.tools {
                        println!("{:<12} {}", t.tool, t.versions.join("  "));
                    }
                }
            } else {
                let r: InstalledResult = c.call_as(method::VERSIONS_INSTALLED, filter).await?;
                if cli.json {
                    println!("{}", serde_json::to_string(&r)?);
                } else if r.versions.is_empty() {
                    println!("no versions installed; try `jve versions --available`");
                } else {
                    for v in &r.versions {
                        println!("{:<12} {:<12} {}", v.tool, v.version, v.path);
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Install { tool, version } => {
            let mut c = client(&endpoint).await?;
            if !cli.json {
                eprintln!(
                    "installing {tool} {}...",
                    version.as_deref().unwrap_or("latest")
                );
            }
            let params = serde_json::to_value(InstallParams { tool, version })?;
            let r: InstallResult = c.call_as(method::VERSIONS_INSTALL, params).await?;
            if cli.json {
                println!("{}", serde_json::to_string(&r)?);
            } else if r.downloaded {
                println!(
                    "installed {} {} in {}",
                    r.installed.tool, r.installed.version, r.installed.path
                );
            } else {
                println!(
                    "{} {} is already installed",
                    r.installed.tool, r.installed.version
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Uninstall { tool, version } => {
            let mut c = client(&endpoint).await?;
            let params = serde_json::to_value(RemoveParams {
                tool: tool.clone(),
                version: version.clone(),
            })?;
            c.call(method::VERSIONS_REMOVE, params).await?;
            if !cli.json {
                println!("removed {tool} {version}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Modules => {
            let mut c = client(&endpoint).await?;
            let r: ModulesResult = c.call_as(method::MODULES_LIST, Value::Null).await?;
            if cli.json {
                println!("{}", serde_json::to_string(&r)?);
            } else {
                for m in &r.modules {
                    let short = m.id.strip_prefix(BUILTIN_PREFIX).unwrap_or(&m.id);
                    let installed = if m.installed.is_empty() {
                        "-".to_owned()
                    } else {
                        m.installed.join(", ")
                    };
                    println!(
                        "{} {:<12} {:<20} {:<11} {installed}",
                        if m.enabled { "on " } else { "off" },
                        short,
                        m.name,
                        m.category,
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        cmd @ (Cmd::Enable { .. } | Cmd::Disable { .. }) => {
            let (on, module) = match cmd {
                Cmd::Enable { module } => (true, module),
                Cmd::Disable { module } => (false, module),
                _ => unreachable!("matched above"),
            };
            let mut c = client(&endpoint).await?;
            let m: ModuleInfo = c
                .call_as(
                    if on {
                        method::MODULES_ENABLE
                    } else {
                        method::MODULES_DISABLE
                    },
                    serde_json::to_value(ModuleParams { module })?,
                )
                .await?;
            if cli.json {
                println!("{}", serde_json::to_string(&m)?);
            } else if on {
                println!("{} is on", m.name);
                if m.installed.is_empty() {
                    println!("no version installed yet; try `jve install {}`", m.tool);
                }
            } else {
                println!("{} is off; installed versions were kept", m.name);
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Services => {
            let mut c = client(&endpoint).await?;
            let r: ServicesResult = c.call_as(method::SERVICES_LIST, Value::Null).await?;
            if cli.json {
                println!("{}", serde_json::to_string(&r)?);
            } else {
                for s in &r.services {
                    print_service(s);
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        cmd @ (Cmd::Start { .. } | Cmd::Stop { .. } | Cmd::Restart { .. }) => {
            let (m, service) = match cmd {
                Cmd::Start { service } => (method::SERVICES_START, service),
                Cmd::Stop { service } => (method::SERVICES_STOP, service),
                Cmd::Restart { service } => (method::SERVICES_RESTART, service),
                _ => unreachable!("matched above"),
            };
            let mut c = client(&endpoint).await?;
            let s: ServiceInfo = c
                .call_as(m, serde_json::to_value(ServiceParams { service })?)
                .await?;
            if cli.json {
                println!("{}", serde_json::to_string(&s)?);
            } else {
                print_service(&s);
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Db { service, action } => {
            let mut c = client(&endpoint).await?;
            let (m, p) = match action {
                None => (
                    method::DB_CREDENTIALS,
                    serde_json::to_value(ServiceParams { service })?,
                ),
                Some(DbCmd::Password { password, user }) => (
                    method::DB_SET_PASSWORD,
                    serde_json::to_value(DbPasswordParams {
                        service,
                        user,
                        password,
                    })?,
                ),
                Some(DbCmd::Create {
                    database,
                    user,
                    password,
                }) => (
                    method::DB_CREATE,
                    serde_json::to_value(DbCreateParams {
                        service,
                        database,
                        user,
                        password,
                    })?,
                ),
            };
            let d: DbCredentials = c.call_as(m, p).await?;
            if cli.json {
                println!("{}", serde_json::to_string(&d)?);
            } else {
                println!("host      {}", d.host);
                println!("port      {}", d.port);
                if let Some(db) = &d.database {
                    println!("database  {db}");
                }
                println!("user      {}", d.user);
                println!(
                    "password  {}",
                    d.password.as_deref().unwrap_or("(not set by Javal Env)")
                );
                println!("url       {}", d.url);
                if let Some(n) = &d.note {
                    println!("  note: {n}");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Logs {
            service,
            lines,
            follow,
        } => {
            let mut c = client(&endpoint).await?;
            if follow {
                // Subscribe first so no line is missed between the two calls.
                c.call(
                    method::EVENTS_SUBSCRIBE,
                    serde_json::to_value(TopicsParams {
                        topics: vec![format!("{}{service}", topic::LOGS_PREFIX)],
                    })?,
                )
                .await?;
            }
            let r: LogsResult = c
                .call_as(
                    method::SERVICES_LOGS,
                    serde_json::to_value(LogsParams {
                        service,
                        lines: Some(lines),
                    })?,
                )
                .await?;
            if cli.json {
                println!("{}", serde_json::to_string(&r)?);
            } else {
                for l in &r.lines {
                    println!("{l}");
                }
            }
            if follow {
                loop {
                    match c.next_event().await? {
                        Event::Log { lines, .. } if cli.json => {
                            println!("{}", serde_json::to_string(&LogsResult { lines })?);
                        }
                        Event::Log { lines, .. } => {
                            for l in &lines {
                                println!("{l}");
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Top => {
            let mut c = client(&endpoint).await?;
            c.call(
                method::EVENTS_SUBSCRIBE,
                serde_json::to_value(TopicsParams {
                    topics: vec![topic::METRICS.into()],
                })?,
            )
            .await?;
            loop {
                let Event::Metrics { samples } = c.next_event().await? else {
                    continue;
                };
                if cli.json {
                    println!("{}", serde_json::to_string(&samples)?);
                    continue;
                }
                println!(
                    "{:<20} {:>6} {:>10} {:>5}",
                    "SERVICE", "CPU", "MEMORY", "PROCS"
                );
                if samples.is_empty() {
                    println!("(no services running)");
                }
                for s in &samples {
                    println!(
                        "{:<20} {:>5.1}% {:>10} {:>5}",
                        s.service,
                        s.cpu_percent,
                        human_bytes(s.memory_bytes),
                        s.processes
                    );
                }
                println!();
            }
        }
        Cmd::Sites => {
            let mut c = client(&endpoint).await?;
            let r: SitesResult = c.call_as(method::SITES_LIST, Value::Null).await?;
            if cli.json {
                println!("{}", serde_json::to_string(&r)?);
            } else if r.sites.is_empty() {
                println!("no sites yet; try `jve site add <name> [folder] --php 8.3`");
            } else {
                for s in &r.sites {
                    print_site(s);
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Site {
            action:
                SiteCmd::Add {
                    name,
                    path,
                    php,
                    domain,
                    server,
                },
        } => {
            let folder = match path {
                Some(p) => p,
                None => std::env::current_dir()?,
            };
            // The daemon may run with another working folder.
            let folder = std::path::absolute(&folder)?;
            let mut c = client(&endpoint).await?;
            let s: SiteInfo = c
                .call_as(
                    method::SITES_ADD,
                    serde_json::to_value(SiteAddParams {
                        name,
                        root: folder.display().to_string(),
                        domain,
                        php,
                        server,
                    })?,
                )
                .await?;
            if cli.json {
                println!("{}", serde_json::to_string(&s)?);
            } else {
                print_site(&s);
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Site {
            action: SiteCmd::Remove { name },
        } => {
            let mut c = client(&endpoint).await?;
            let r: SiteRemoved = c
                .call_as(
                    method::SITES_REMOVE,
                    serde_json::to_value(SiteParams { name: name.clone() })?,
                )
                .await?;
            if cli.json {
                println!("{}", serde_json::to_string(&r)?);
            } else {
                println!("removed site {name}");
                for w in &r.warnings {
                    println!("  warning: {w}");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Helper { action } => {
            let m = match action {
                HelperCmd::Status => method::HOSTS_STATUS,
                HelperCmd::Install => method::HELPER_INSTALL,
                HelperCmd::Uninstall => method::HELPER_UNINSTALL,
                HelperCmd::Sync => method::HOSTS_SYNC,
            };
            let mut c = client(&endpoint).await?;
            if cfg!(windows)
                && matches!(action, HelperCmd::Install | HelperCmd::Uninstall)
                && !cli.json
            {
                println!(
                    "approve the Windows admin prompt to continue (if it does not appear, check \
                     the taskbar)..."
                );
            }
            let st: HostsStatus = c.call_as(m, Value::Null).await?;
            if cli.json {
                println!("{}", serde_json::to_string(&st)?);
            } else {
                print_hosts(&st);
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Tls { action } => {
            let m = match action {
                TlsCmd::Status => method::TLS_STATUS,
                TlsCmd::Trust => method::TLS_TRUST,
                TlsCmd::Untrust => method::TLS_UNTRUST,
            };
            let mut c = client(&endpoint).await?;
            if cfg!(windows) && matches!(action, TlsCmd::Trust | TlsCmd::Untrust) && !cli.json {
                println!("confirm in the Windows dialog if one opens...");
            }
            let st: TlsStatus = c.call_as(m, Value::Null).await?;
            if cli.json {
                println!("{}", serde_json::to_string(&st)?);
            } else {
                print_tls(&st);
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Registry { action } => {
            registry(action)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn print_hosts(st: &HostsStatus) {
    let helper = match (st.supported, st.helper) {
        (false, _) => "not available on this platform",
        (true, true) => "running",
        (true, false) => "not running (`jve helper install`)",
    };
    println!("helper      {helper}");
    let missing: Vec<&str> = st
        .wanted
        .iter()
        .filter(|w| !st.mapped.contains(w))
        .map(String::as_str)
        .collect();
    println!(
        "mapped      {}",
        if st.mapped.is_empty() {
            "-".to_owned()
        } else {
            st.mapped.join(", ")
        }
    );
    if !missing.is_empty() {
        println!("not mapped  {}", missing.join(", "));
    }
    for w in &st.warnings {
        println!("  warning: {w}");
    }
}

fn print_tls(st: &TlsStatus) {
    if !st.exists {
        println!("no local CA yet; it is created when Nginx starts or by `jve tls trust`");
        return;
    }
    println!("CA          {}", st.ca_cert);
    if let Some(fp) = &st.fingerprint {
        println!("SHA-256     {fp}");
    }
    println!("signs only  {}", st.permitted.join(", "));
    let trusted = match st.trusted {
        Some(true) => "yes",
        Some(false) => "no (run `jve tls trust`)",
        None => "unknown (add the CA file to your trust store yourself)",
    };
    println!("trusted     {trusted}");
}

fn print_site(s: &SiteInfo) {
    let php = match (&s.php_version, &s.php) {
        (Some(v), _) => format!("php {v}"),
        (None, Some(r)) => format!("php {r}?"),
        (None, None) => "static".to_owned(),
    };
    println!("{:<16} {:<32} {:<12} {}", s.name, s.url, php, s.root);
    if !s.https_url.is_empty() {
        println!("{:<16} {}", "", s.https_url);
    }
    if let Some(m) = &s.module {
        println!("{:<16} built in, from module {m}", "");
    }
    for w in &s.warnings {
        println!("  warning: {w}");
    }
}

fn print_service(s: &ServiceInfo) {
    let ports: Vec<String> = s.ports.iter().map(u16::to_string).collect();
    let detail = match (&s.pid, &s.message) {
        (Some(pid), Some(m)) => format!("pid {pid} ({m})"),
        (Some(pid), None) => format!("pid {pid}"),
        (_, Some(m)) => m.clone(),
        _ if !s.module_enabled => "module off".to_owned(),
        _ => String::new(),
    };
    println!(
        "{:<10} {:<10} {:<10} ports {:<8} {detail}",
        s.name,
        s.status,
        s.version.as_deref().unwrap_or("-"),
        ports.join(","),
    );
}

/// `1536` -> `1.5 KiB`.
fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut v = n as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[unit])
    }
}

/// Connect to the daemon, starting it first if it is not running.
async fn client(
    endpoint: &Endpoint,
) -> anyhow::Result<
    javal_env_core::ipc::Client<impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>,
> {
    match connect(endpoint).await {
        Ok(c) => return Ok(c),
        Err(IpcError::NotRunning(_)) => {}
        Err(e) => return Err(e.into()),
    }
    spawn_daemon(endpoint)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match connect(endpoint).await {
            Ok(c) => return Ok(c),
            Err(IpcError::NotRunning(_)) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => bail!("daemon did not start: {e}"),
        }
    }
}

fn registry(action: RegistryCmd) -> anyhow::Result<()> {
    match action {
        RegistryCmd::Keygen { out } => {
            let public = keygen(&out)?;
            println!("{public}");
            eprintln!(
                "secret key written to {}; keep it offline. Trust the public key above \
                 with `trusted_keys` in config.toml.",
                out.display()
            );
        }
        RegistryCmd::Sign { index, key } => {
            let sig_path = sign_index(&index, &key)?;
            println!("wrote {}", sig_path.display());
        }
    }
    Ok(())
}

/// Write a new secret key to `out` and return the public key (hex).
fn keygen(out: &Path) -> anyhow::Result<String> {
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| anyhow::anyhow!("no system randomness: {e}"))?;
    let key = ed25519_dalek::SigningKey::from_bytes(&seed);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(out)
        .with_context(|| format!("creating {} (it must not exist yet)", out.display()))?;
    std::io::Write::write_all(&mut file, hex::encode(seed).as_bytes())
        .with_context(|| format!("writing {}", out.display()))?;
    Ok(hex::encode(key.verifying_key().as_bytes()))
}

/// Sign `index` with the key in `key_file`, keeping other keys' signatures.
fn sign_index(index: &Path, key_file: &Path) -> anyhow::Result<PathBuf> {
    let text = std::fs::read_to_string(key_file)
        .with_context(|| format!("reading {}", key_file.display()))?;
    let seed: [u8; 32] = hex::decode(text.trim())
        .ok()
        .and_then(|b| b.try_into().ok())
        .with_context(|| format!("{} is not a 64-character hex key", key_file.display()))?;
    let key = ed25519_dalek::SigningKey::from_bytes(&seed);
    let bytes = std::fs::read(index).with_context(|| format!("reading {}", index.display()))?;
    let mut sig_name = index.as_os_str().to_owned();
    sig_name.push(".sig");
    let sig_path = PathBuf::from(sig_name);
    let existing: Option<SignatureFile> = match std::fs::read(&sig_path) {
        Ok(b) => Some(
            serde_json::from_slice(&b)
                .with_context(|| format!("reading {}", sig_path.display()))?,
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("reading {}", sig_path.display())),
    };
    let sigs = sign(&bytes, &key, existing);
    let mine = key_id(&key.verifying_key());
    let others: Vec<&str> = sigs
        .signatures
        .iter()
        .map(|s| s.key_id.as_str())
        .filter(|id| *id != mine)
        .collect();
    if !others.is_empty() {
        eprintln!(
            "kept signatures from {}; if index.json changed since they signed, \
             they must sign again or clients that trust only them will refuse it",
            others.join(", ")
        );
    }
    std::fs::write(&sig_path, serde_json::to_vec_pretty(&sigs)?)
        .with_context(|| format!("writing {}", sig_path.display()))?;
    eprintln!("signed with key {}", key_id(&key.verifying_key()));
    Ok(sig_path)
}

async fn daemon(action: DaemonCmd, endpoint: &Endpoint, json: bool) -> anyhow::Result<ExitCode> {
    match action {
        DaemonCmd::Status => match status(endpoint).await {
            Ok(s) => {
                print_status(&s, json);
                Ok(ExitCode::SUCCESS)
            }
            Err(IpcError::NotRunning(_)) => {
                if json {
                    println!("{}", serde_json::json!({ "running": false }));
                } else {
                    println!("daemon is not running");
                }
                Ok(ExitCode::from(3))
            }
            Err(e) => Err(e.into()),
        },
        DaemonCmd::Stop => match connect(endpoint).await {
            Ok(mut c) => {
                c.call(method::SHUTDOWN, Value::Null).await?;
                println!("daemon stopped");
                Ok(ExitCode::SUCCESS)
            }
            Err(IpcError::NotRunning(_)) => {
                println!("daemon is not running");
                Ok(ExitCode::SUCCESS)
            }
            Err(e) => Err(e.into()),
        },
        DaemonCmd::Start => {
            if let Ok(s) = status(endpoint).await {
                println!("daemon already running (pid {})", s.pid);
                return Ok(ExitCode::SUCCESS);
            }
            spawn_daemon(endpoint)?;
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match status(endpoint).await {
                    Ok(s) => {
                        print_status(&s, json);
                        return Ok(ExitCode::SUCCESS);
                    }
                    Err(IpcError::NotRunning(_)) if Instant::now() < deadline => {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Err(e) => bail!("daemon did not start: {e}"),
                }
            }
        }
    }
}

async fn status(endpoint: &Endpoint) -> Result<StatusResult, IpcError> {
    connect(endpoint)
        .await?
        .call_as(method::STATUS, Value::Null)
        .await
}

fn print_status(s: &StatusResult, json: bool) {
    if json {
        println!("{}", serde_json::json!({ "running": true, "status": s }));
    } else {
        println!(
            "daemon running: pid {}, version {}, up {}s\nendpoint {}",
            s.pid, s.version, s.uptime_secs, s.endpoint
        );
    }
}

/// Start `javal-envd` from the folder of the current executable, detached
/// from this console.
fn spawn_daemon(endpoint: &Endpoint) -> anyhow::Result<()> {
    let exe = daemon_path()?;
    #[cfg(windows)]
    {
        detached::spawn(&exe, &["--endpoint", endpoint.as_str()])
            .with_context(|| format!("starting {}", exe.display()))
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("--endpoint")
            .arg(endpoint.as_str())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0);
        cmd.spawn()
            .with_context(|| format!("starting {}", exe.display()))?;
        Ok(())
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod detached {
    //! Start the daemon without inheriting any handle. `std::process`
    //! passes every inheritable handle to the child, including the pipe a
    //! caller reads our output from (`jve ... | findstr`, a script, an IDE
    //! task); the long-lived daemon would hold it open and the caller would
    //! wait forever.

    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CreateProcessW, DETACHED_PROCESS,
        PROCESS_INFORMATION, STARTUPINFOW,
    };

    /// Quote one argument the way `CommandLineToArgvW` reads it back.
    pub(crate) fn quote(arg: &str, out: &mut String) {
        out.push('"');
        let mut backslashes = 0;
        for c in arg.chars() {
            match c {
                '\\' => backslashes += 1,
                '"' => {
                    out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                    out.push('"');
                    backslashes = 0;
                    continue;
                }
                _ => {}
            }
            if c != '\\' {
                out.extend(std::iter::repeat_n('\\', backslashes));
                backslashes = 0;
                out.push(c);
            }
        }
        out.extend(std::iter::repeat_n('\\', backslashes * 2));
        out.push('"');
    }

    pub fn spawn(exe: &Path, args: &[&str]) -> std::io::Result<()> {
        let app: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut line = String::new();
        quote(&exe.to_string_lossy(), &mut line);
        for a in args {
            line.push(' ');
            quote(a, &mut line);
        }
        let mut line: Vec<u16> = line.encode_utf16().chain(Some(0)).collect();
        // SAFETY: plain-data structs (all-zero is valid); `app` and `line`
        // are NUL-terminated and outlive the call (`line` must be mutable);
        // both returned handles are closed.
        unsafe {
            let mut si: STARTUPINFOW = std::mem::zeroed();
            si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
            let ok = CreateProcessW(
                app.as_ptr(),
                line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0, // inherit no handles
                DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW,
                std::ptr::null(),
                std::ptr::null(),
                &si,
                &mut pi,
            );
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        fn q(s: &str) -> String {
            let mut out = String::new();
            super::quote(s, &mut out);
            out
        }

        #[test]
        fn quoting_round_trips_backslashes_and_quotes() {
            assert_eq!(q(r"C:\Program Files\x.exe"), r#""C:\Program Files\x.exe""#);
            assert_eq!(q(r"\\.\pipe\a"), r#""\\.\pipe\a""#);
            assert_eq!(q(r"dir\"), r#""dir\\""#);
            assert_eq!(q(r#"a"b"#), r#""a\"b""#);
            assert_eq!(q(r#"a\"b"#), r#""a\\\"b""#);
        }
    }
}

fn daemon_path() -> anyhow::Result<PathBuf> {
    let me = std::env::current_exe().context("locating the current executable")?;
    let name = format!("javal-envd{}", std::env::consts::EXE_SUFFIX);
    let candidate = me.with_file_name(&name);
    if candidate.is_file() {
        Ok(candidate)
    } else {
        bail!("{name} not found next to {}", me.display())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn service_commands_parse() {
        let c = Cli::try_parse_from(["jve", "logs", "nginx", "-n", "20"]).expect("logs");
        assert!(matches!(
            c.command,
            Cmd::Logs {
                lines: 20,
                follow: false,
                ..
            }
        ));
        let c = Cli::try_parse_from(["jve", "logs", "nginx", "-f"]).expect("follow");
        assert!(matches!(c.command, Cmd::Logs { follow: true, .. }));
        let c = Cli::try_parse_from(["jve", "top"]).expect("top");
        assert!(matches!(c.command, Cmd::Top));
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.0 GiB");
        let c = Cli::try_parse_from(["jve", "db", "mariadb"]).expect("db");
        assert!(matches!(c.command, Cmd::Db { service, action: None } if service == "mariadb"));
        let c = Cli::try_parse_from(["jve", "db", "postgresql", "password", "--user", "app"])
            .expect("password");
        assert!(matches!(
            c.command,
            Cmd::Db { action: Some(DbCmd::Password { password: None, user: Some(u) }), .. }
                if u == "app"
        ));
        let c = Cli::try_parse_from([
            "jve",
            "db",
            "mariadb",
            "create",
            "shop",
            "--user",
            "shop",
            "--password",
            "pw",
        ])
        .expect("create");
        assert!(matches!(
            c.command,
            Cmd::Db { action: Some(DbCmd::Create { database, password: Some(_), .. }), .. }
                if database == "shop"
        ));
        // A password without a user has nobody to belong to.
        assert!(
            Cli::try_parse_from(["jve", "db", "mariadb", "create", "x", "--password", "p"])
                .is_err()
        );
        let c = Cli::try_parse_from(["jve", "restart", "nginx"]).expect("restart");
        assert!(matches!(c.command, Cmd::Restart { service } if service == "nginx"));
    }

    #[test]
    fn site_commands_parse() {
        let c = Cli::try_parse_from(["jve", "site", "add", "shop", "C:/www/shop", "--php", "8.3"])
            .expect("add");
        assert!(matches!(
            c.command,
            Cmd::Site { action: SiteCmd::Add { name, php: Some(p), path: Some(_), domain: None, server: None } }
                if name == "shop" && p == "8.3"
        ));
        let c = Cli::try_parse_from(["jve", "site", "rm", "shop"]).expect("rm");
        assert!(matches!(
            c.command,
            Cmd::Site {
                action: SiteCmd::Remove { .. }
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["jve", "sites"])
                .expect("sites")
                .command,
            Cmd::Sites
        ));
    }

    #[test]
    fn helper_commands_parse() {
        for (arg, want) in [
            ("status", HelperCmd::Status),
            ("install", HelperCmd::Install),
            ("uninstall", HelperCmd::Uninstall),
            ("sync", HelperCmd::Sync),
        ] {
            let c = Cli::try_parse_from(["jve", "helper", arg]).expect("helper");
            assert!(
                matches!(c.command, Cmd::Helper { action } if action == want),
                "{arg}"
            );
        }
    }

    #[test]
    fn tls_commands_parse() {
        for (arg, want) in [
            ("status", TlsCmd::Status),
            ("trust", TlsCmd::Trust),
            ("untrust", TlsCmd::Untrust),
        ] {
            let c = Cli::try_parse_from(["jve", "tls", arg]).expect("tls");
            assert!(
                matches!(c.command, Cmd::Tls { action } if std::mem::discriminant(&action) == std::mem::discriminant(&want)),
                "{arg}"
            );
        }
    }

    #[test]
    fn module_commands_parse() {
        let c = Cli::try_parse_from(["jve", "enable", "php"]).expect("enable");
        assert!(matches!(c.command, Cmd::Enable { module } if module == "php"));
        let c = Cli::try_parse_from(["jve", "disable", "ge.javal.env.apache"]).expect("disable");
        assert!(matches!(c.command, Cmd::Disable { .. }));
        assert!(matches!(
            Cli::try_parse_from(["jve", "modules", "--json"])
                .expect("modules")
                .command,
            Cmd::Modules
        ));
    }

    #[test]
    fn keygen_then_sign_verifies() {
        let dir = tempfile::tempdir().expect("tmp");
        let key = dir.path().join("key.hex");
        let public = keygen(&key).expect("keygen");
        assert!(keygen(&key).is_err(), "must not overwrite a key");

        let index = dir.path().join("index.json");
        let body = br#"{"schema":1,"serial":1,"expires":4000000000,"tools":{}}"#;
        std::fs::write(&index, body).expect("index");
        let sig = sign_index(&index, &key).expect("sign");
        let sig_bytes = std::fs::read(sig).expect("sig");
        javal_env_core::registry::verify_index(body, &sig_bytes, &[public], 1, 0)
            .expect("verifies");
    }
}
