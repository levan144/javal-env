//! The `javal-env` command line (also installed as `jve`).

#![deny(unsafe_code)]

mod cleanup;
mod doctor;
mod pack;
mod scaffold;
mod user_path;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use javal_env_core::ipc::{Endpoint, IpcError, connect};
use javal_env_core::launch;
use javal_env_core::module::BUILTIN_PREFIX;
use javal_env_core::paths::Paths;
use javal_env_core::registry::{SignatureFile, key_id, sign};
use javal_env_core::resolve::resolve_command;
use javal_env_core::rpc::{
    ActionResult, AvailableResult, DbCreateParams, DbCredentials, DbExportParams, DbExported,
    DbImportParams, DbImported, DbListResult, DbPasswordParams, Event, HostsStatus, InstallParams,
    InstallResult, InstalledResult, LogsParams, LogsResult, ModuleActions, ModuleInfo,
    ModuleParams, ModuleSettings, ModuleSettingsPatch, ModulesResult, NewestParams, NewestResult,
    OnDemandParams, PhpInfo, PhpResult, PhpSetParams, PluginIdParams, PluginInfo,
    PluginInstallLocalParams, PluginInstallParams, PluginRemoveParams, PluginSourceAddParams,
    PluginSourceRemoveParams, PluginSourcesResult, PluginsAvailableResult, PluginsResult,
    ProxyStatus, RemoveParams, RunActionParams, ServiceInfo, ServiceParams, ServiceVersionParams,
    ServicesResult, Settings, SettingsPatch, SiteAddParams, SiteConfig, SiteCreateParams,
    SiteDetectParams, SiteDetected, SiteInfo, SiteParams, SiteRemoved, SiteRoutesParams,
    SiteRulesParams, SiteTemplatesResult, SiteUpdateParams, SitesResult, StatusResult, TlsStatus,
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
    /// Look for what keeps your sites and commands from working, and say how
    /// to fix it.
    Doctor,
    /// Tell whether a newer Javal Env is out, and where to get it.
    Update {
        /// Download and install it. Services stop meanwhile, the app opens
        /// when it is done.
        #[arg(long)]
        install: bool,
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
    /// Choose which installed version a service runs: `jve use nginx 1.28`,
    /// or `latest` to follow the newest. Without a version, show the choice.
    /// A running service restarts on it.
    Use {
        service: String,
        /// An installed version or the start of one.
        version: Option<String>,
    },
    /// Limits and extensions of a PHP version, for its sites and for `php`
    /// here: `jve php 8.4 --memory 1024 --on xdebug`. Without options, show
    /// them. Running sites get the change at once.
    Php {
        /// Minor version, `8.4`; without it, every installed one is shown.
        version: Option<String>,
        /// Memory a page may use, in MB.
        #[arg(long, value_name = "MB", requires = "version")]
        memory: Option<u32>,
        /// Largest uploaded file, in MB.
        #[arg(long, value_name = "MB", requires = "version")]
        upload: Option<u32>,
        /// Longest time a page may take, in seconds; 0 for no limit.
        #[arg(long, value_name = "SECONDS", requires = "version")]
        time: Option<u32>,
        /// Extensions to turn on; one that PHP does not ship is downloaded.
        #[arg(long, value_name = "NAME", value_delimiter = ',', requires = "version")]
        on: Vec<String>,
        /// Extensions to turn off.
        #[arg(long, value_name = "NAME", value_delimiter = ',', requires = "version")]
        off: Vec<String>,
    },
    /// Let a web server, database or other service start on its first
    /// request or connection and stop after idle time:
    /// `jve on-demand mariadb on --idle 15`.
    /// Without on/off, show the setting.
    OnDemand {
        service: String,
        #[arg(value_name = "on|off", value_parser = parse_on_off)]
        state: Option<bool>,
        /// Minutes without use before it stops (1-1440, default 15).
        #[arg(long, value_name = "MINUTES")]
        idle: Option<u16>,
    },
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
        /// Only lines with this text, from the whole log.
        #[arg(long, short = 's', conflicts_with = "follow")]
        search: Option<String>,
    },
    /// Live CPU and memory of running services (Ctrl+C to stop).
    Top,
    /// Run the MCP server on stdin/stdout, for AI agents (Claude, Cursor, ...).
    ///
    /// Add it to the agent's MCP settings as the command `jve` with the
    /// arguments `mcp`. Every call is logged to `<data>/logs/mcp-audit.log`.
    Mcp {
        /// What the agent may do: `read` (look only), `change` (also run
        /// services, sites, modules, installs, new databases) or `full` (also
        /// superuser passwords, removals, HTTPS trust, hosts helper).
        #[arg(long, default_value = "change", env = "JAVAL_ENV_MCP_ALLOW")]
        allow: javal_env_mcp::Level,
    },
    /// Show or change global settings.
    Settings {
        /// Leave MariaDB and PostgreSQL running when the daemon exits
        /// (`on`), or stop every service on exit (`off`, the default).
        #[arg(long, value_name = "on|off", value_parser = parse_on_off)]
        keep_databases_running: Option<bool>,
        /// Put the front proxy on ports 80/443 in front of Nginx and Apache
        /// (`on`, the default), or let each server use its own public ports
        /// (`off`). Running web servers restart.
        #[arg(long, value_name = "on|off", value_parser = parse_on_off)]
        front_proxy: Option<bool>,
        /// Start the app in the tray when you sign in to Windows (`off` by
        /// default).
        #[arg(long, value_name = "on|off", value_parser = parse_on_off)]
        start_with_windows: Option<bool>,
    },
    /// Put `jve`, `php` and the other commands on your PATH, or take them
    /// off it (Windows). The installer does this.
    Path {
        #[command(subcommand)]
        action: PathCmd,
    },
    /// Undo what the installer and the app changed on this computer. The
    /// uninstaller runs it.
    #[command(hide = true)]
    Cleanup {
        /// Also delete the settings, programs and databases.
        #[arg(long)]
        data: bool,
    },
    /// Front proxy on ports 80/443: whether it runs and where each site
    /// name goes.
    Proxy,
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
    /// Plugins: modules that do not ship with Javal Env.
    Plugin {
        #[command(subcommand)]
        action: PluginCmd,
    },
    /// Run a module's action: `jve action <module> <action> key=value`.
    /// Without an action, list them.
    Action {
        /// Module or plugin id.
        module: String,
        /// Action id; leave out to list the module's actions.
        action: Option<String>,
        /// Inputs as `key=value` pairs.
        #[arg(value_parser = parse_key_value)]
        inputs: Vec<(String, String)>,
        /// Answer yes to the action's confirmation question.
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
enum PluginCmd {
    /// List installed plugins and whether they load.
    List,
    /// Plugins the official registry and your sources offer.
    #[command(alias = "available")]
    Search {
        /// Only plugins whose id, name or description contains this.
        query: Option<String>,
    },
    /// Install a plugin: `jve plugin install dev.example.mailpit[@1.2]`, or a
    /// folder with `--dev` (unsigned, for plugin authors).
    Install {
        /// Plugin id (optionally `@version`), or a folder with `--dev`.
        target: String,
        /// Install the unsigned plugin in this folder.
        #[arg(long)]
        dev: bool,
        /// Source URL or name, when several sources offer the id.
        #[arg(long, conflicts_with = "dev")]
        source: Option<String>,
    },
    /// Install the newest version from the source a plugin came from.
    Update { id: String },
    /// Plugin sources: registries besides the official one.
    Source {
        #[command(subcommand)]
        action: SourceCmd,
    },
    /// Start a plugin of your own: writes a folder with a working manifest.
    New {
        /// Id of the plugin: a reverse domain of yours, e.g.
        /// `dev.example.mything`.
        id: String,
        /// Folder to create; the last part of the id if omitted.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Also write a Rust project for code of its own (`plugin.wasm`).
        #[arg(long)]
        code: bool,
    },
    /// Zip a plugin folder for a registry and print its index entry.
    Pack {
        /// Folder with plugin.toml.
        path: PathBuf,
        /// Where to write the zip; `<id>-<version>.zip` here if omitted.
        #[arg(long)]
        out: Option<PathBuf>,
        /// URL for the entry, relative to the registry or https://;
        /// `plugins/<id>/<file name>` if omitted.
        #[arg(long)]
        url: Option<String>,
    },
    /// Stop a plugin's services and delete it.
    #[command(alias = "rm")]
    Remove {
        /// Plugin id, e.g. `dev.example.mailpit`.
        id: String,
        /// Also delete its services' data and its saved settings.
        #[arg(long)]
        purge: bool,
    },
    /// Check a plugin folder without installing it.
    Lint {
        /// Folder with plugin.toml; the current folder if omitted.
        path: Option<PathBuf>,
    },
    /// Show a module's settings.
    Settings {
        /// Module or plugin id.
        module: String,
    },
    /// Change module settings: `jve plugin set <id> port=2525 verbose=true`.
    /// A list setting takes JSON:
    /// `users='[{"name":"ann","password":"..."}]'`. Running services of the
    /// module restart.
    Set {
        module: String,
        /// `key=value` pairs.
        #[arg(required = true, value_parser = parse_key_value)]
        values: Vec<(String, String)>,
    },
}

#[derive(Debug, Subcommand)]
enum SourceCmd {
    /// List plugin sources.
    List,
    /// Add a source. Only plugins signed with its key are accepted from it.
    Add {
        /// Base URL holding index.json and index.json.sig.
        url: String,
        /// Hex Ed25519 public key of the source.
        #[arg(long)]
        key: String,
        /// Short name shown next to its plugins.
        #[arg(long)]
        name: Option<String>,
    },
    /// Remove a source (its plugins stay installed but get no updates).
    #[command(alias = "rm")]
    Remove {
        /// URL or name.
        source: String,
    },
}

fn parse_key_value(s: &str) -> Result<(String, String), String> {
    let (k, v) = s
        .split_once('=')
        .ok_or_else(|| format!("`{s}`: use key=value"))?;
    if k.trim().is_empty() {
        return Err(format!("`{s}`: the key is empty"));
    }
    Ok((k.trim().to_owned(), v.to_owned()))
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
    /// List the databases and their sizes.
    List,
    /// Write a database to a file, packed when the name ends with `.gz`.
    Export {
        database: String,
        /// `<database>.sql` in this folder when omitted.
        file: Option<PathBuf>,
        /// Write over a file that exists.
        #[arg(long)]
        replace: bool,
    },
    /// Run an SQL file (`.sql`, `.sql.gz`, or a `pg_dump -Fc` archive) in a
    /// database, which is created when it does not exist. Tables that the
    /// file also has are usually replaced.
    Import { database: String, file: PathBuf },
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
        /// Web server: nginx (default) or apache. Both serve on ports 80/443
        /// through the front proxy (Apache on 8080/8443 when it is off).
        #[arg(long, value_parser = ["nginx", "apache"])]
        server: Option<String>,
        /// App site: send every request to this port on 127.0.0.1 (a Node,
        /// Go or Python dev server) instead of serving a folder. Needs the
        /// front proxy.
        #[arg(long, conflicts_with_all = ["path", "php", "server"])]
        proxy: Option<u16>,
    },
    /// Make a new project from a template and serve it as `<name>.test`.
    New {
        /// Site name: a-z, 0-9 and `-`; its database gets the same one.
        name: String,
        /// `laravel`, `wordpress` or `php` (`jve site templates`).
        #[arg(long = "from", value_name = "TEMPLATE")]
        template: String,
        /// The project's new folder; `Sites/<name>` in your home folder if omitted.
        path: Option<PathBuf>,
        /// PHP version; the newest installed one if omitted.
        #[arg(long)]
        php: Option<String>,
        /// Web server: nginx (default) or apache.
        #[arg(long, value_parser = ["nginx", "apache"])]
        server: Option<String>,
    },
    /// What a new project can start from.
    Templates,
    /// Open a site's project folder in the file manager, a terminal or an editor.
    Open {
        name: String,
        /// folder, terminal, or an editor such as vscode or phpstorm.
        #[arg(long = "in", value_name = "PROGRAM", default_value = "folder")]
        program: String,
    },
    /// Show what a project folder holds and how to add it.
    Detect {
        /// The current folder if omitted.
        path: Option<PathBuf>,
    },
    /// Change a site; what you leave out stays as it is.
    #[command(group(clap::ArgGroup::new("change").required(true).multiple(true)
        .args(["path", "php", "no_php", "domain", "server", "proxy"])))]
    Set {
        name: String,
        /// Folder to serve.
        #[arg(long)]
        path: Option<PathBuf>,
        /// PHP version (`8.3`, `latest`).
        #[arg(long)]
        php: Option<String>,
        /// Serve static files only.
        #[arg(long, conflicts_with = "php")]
        no_php: bool,
        /// Host name ending in .test or .localhost.
        #[arg(long)]
        domain: Option<String>,
        /// Web server: nginx or apache.
        #[arg(long, value_parser = ["nginx", "apache"])]
        server: Option<String>,
        /// App site: its port on 127.0.0.1.
        #[arg(long)]
        proxy: Option<u16>,
    },
    /// Show or replace your own Nginx or Apache rules for a site.
    Config {
        name: String,
        /// Replace the rules with this file (`-` for standard input). The web
        /// server checks them first; an empty file removes them.
        #[arg(long, value_name = "FILE")]
        from: Option<PathBuf>,
        /// Show the whole file the web server uses.
        #[arg(long, conflicts_with = "from")]
        whole: bool,
    },
    /// Remove a site (its files are not touched).
    #[command(alias = "rm")]
    Remove { name: String },
    /// Path rules: send a path of a site to another local port, such as a
    /// WebSocket server (served by the front proxy).
    #[command(subcommand)]
    Route(RouteCmd),
}

#[derive(Debug, Subcommand)]
enum RouteCmd {
    /// Show a site's path rules.
    #[command(alias = "ls")]
    List { site: String },
    /// Send `path` and everything below it to `port` on 127.0.0.1 (adding
    /// a path again changes its port).
    Add {
        site: String,
        path: String,
        port: u16,
    },
    /// Remove the rule for `path`.
    #[command(alias = "rm")]
    Remove { site: String, path: String },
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
enum PathCmd {
    /// Put the commands in front of the other programs on your PATH.
    Add,
    /// Take the commands off your PATH.
    Remove,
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
            let command = resolve_command(&paths, &cwd, &tool)?;
            let (r, runner) = (command.target, command.runner);
            if cli.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "tool": r.tool,
                        "version": r.version,
                        "executable": r.executable,
                        "requested_by": r.requested_by,
                        "run_by": runner.map(|r| r.executable),
                    })
                );
            } else {
                println!("{}", r.executable.display());
                let why = r
                    .requested_by
                    .map(|p| format!("requested by {}", p.display()))
                    .unwrap_or_else(|| "highest installed version".into());
                eprintln!("{} {} ({why})", r.tool, r.version);
                if let Some(r) = runner {
                    eprintln!("run by {} {}", r.tool, r.version);
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Doctor => {
            let list = doctor::run(&paths, &endpoint).await?;
            if cli.json {
                println!("{}", serde_json::to_string(&list)?);
            } else {
                print!("{}", doctor::text(&list));
            }
            Ok(if list.iter().all(|c| c.ok) {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Cmd::Update { install } => {
            let mut c = client(&endpoint).await?;
            let refresh = serde_json::to_value(NewestParams { refresh: true })?;
            let mut r: NewestResult = c.call_as(method::APP_NEWEST, refresh).await?;
            // After an update an older daemon may still run.
            let mine = javal_env_core::VERSION;
            r.current = mine.to_owned();
            r.newer = r.release.as_ref().is_some_and(|n| n.is_newer_than(mine));
            match &r.release {
                Some(n) if r.newer && install => {
                    eprintln!(
                        "downloading Javal Env {}; this goes on if you leave the command",
                        n.version
                    );
                    let done = c.call(method::APP_UPDATE, Value::Null).await?;
                    if cli.json {
                        println!("{done}");
                    } else {
                        println!("its installer runs now and opens the app when it is done");
                        println!("what ran is started again then");
                    }
                }
                _ if cli.json => println!("{}", serde_json::to_string(&r)?),
                Some(n) if r.newer => {
                    println!("Javal Env {} is out, this is {mine}", n.version);
                    if r.can_install {
                        println!("install it with `jve update --install`");
                    } else {
                        println!("get it from {}", n.url);
                    }
                }
                Some(_) => println!("Javal Env {mine} is the newest version"),
                None => println!("the version list names no release yet, this is {mine}"),
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Daemon { action } => daemon(action, &paths, &endpoint, cli.json).await,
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
            if r.turned_on && !cli.json {
                println!("its module was off and is on now");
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
                    if m.enabled {
                        for w in &m.web {
                            match &w.problem {
                                None => println!("    web {}", w.url),
                                Some(p) => println!("    web 127.0.0.1:{} ({p})", w.port),
                            }
                        }
                    }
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
                for w in m.web.iter().filter(|w| w.problem.is_none()) {
                    println!("web page {} once `jve start {}` runs", w.url, w.service);
                }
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
            if m != method::SERVICES_STOP && stopped_again(&s) {
                eprintln!(
                    "error: {0} started and stopped again; `jve logs {0}` says why",
                    s.name
                );
                return Ok(ExitCode::FAILURE);
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Use { service, version } => {
            let mut c = client(&endpoint).await?;
            let s = match version {
                None => one_service(&mut c, &service).await?,
                Some(_) => {
                    let p = ServiceVersionParams { service, version };
                    c.call_as(method::SERVICES_SET_VERSION, serde_json::to_value(p)?)
                        .await?
                }
            };
            if cli.json {
                println!("{}", serde_json::to_string(&s)?);
            } else {
                print_service(&s);
                println!("{}", version_text(&s));
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Php {
            version,
            memory,
            upload,
            time,
            on,
            off,
        } => {
            let mut c = client(&endpoint).await?;
            let change = memory.or(upload).or(time).is_some() || !on.is_empty() || !off.is_empty();
            let shown: Vec<PhpInfo> = match version {
                Some(php) if change => {
                    if let Some(name) = on.iter().find(|n| off.contains(n)) {
                        anyhow::bail!("`{name}` is in both --on and --off");
                    }
                    let p = PhpSetParams {
                        php,
                        memory_mb: memory,
                        upload_mb: upload,
                        max_seconds: time,
                        extensions: on
                            .into_iter()
                            .map(|n| (n, true))
                            .chain(off.into_iter().map(|n| (n, false)))
                            .collect(),
                    };
                    vec![c.call_as(method::PHP_SET, serde_json::to_value(p)?).await?]
                }
                version => {
                    let r: PhpResult = c.call_as(method::PHP_LIST, Value::Null).await?;
                    let mut all = r.versions;
                    if let Some(v) = version {
                        all.retain(|p| p.php == v);
                        if all.is_empty() {
                            anyhow::bail!("PHP {v} is not installed; try `jve install php {v}`");
                        }
                    }
                    all
                }
            };
            if cli.json {
                println!("{}", serde_json::to_string(&shown)?);
            } else if shown.is_empty() {
                println!("No PHP is installed; try `jve install php`.");
            } else {
                for p in &shown {
                    println!("{}", php_text(p));
                }
            }
            Ok(if shown.iter().any(|p| p.message.is_some()) {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        Cmd::OnDemand {
            service,
            state,
            idle,
        } => {
            let mut c = client(&endpoint).await?;
            let s: ServiceInfo = match (state, idle) {
                (None, None) => one_service(&mut c, &service).await?,
                (state, idle) => {
                    c.call_as(
                        method::SERVICES_SET_ON_DEMAND,
                        serde_json::to_value(OnDemandParams {
                            service,
                            enabled: state.unwrap_or(true),
                            idle_minutes: idle,
                        })?,
                    )
                    .await?
                }
            };
            if cli.json {
                println!("{}", serde_json::to_string(&s)?);
            } else {
                print_service(&s);
                println!("{}", on_demand_text(&s));
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Db { service, action } => {
            let mut c = client(&endpoint).await?;
            let (m, p) = match action {
                Some(DbCmd::List) => {
                    let p = serde_json::to_value(ServiceParams { service })?;
                    let r: DbListResult = c.call_as(method::DB_LIST, p).await?;
                    if cli.json {
                        println!("{}", serde_json::to_string(&r)?);
                    } else if r.databases.is_empty() {
                        println!("no databases yet");
                    }
                    for d in r.databases.iter().filter(|_| !cli.json) {
                        println!("{:<30} {}", d.name, human_bytes(d.size_bytes));
                    }
                    return Ok(ExitCode::SUCCESS);
                }
                Some(DbCmd::Export {
                    database,
                    file,
                    replace,
                }) => {
                    let file = file.unwrap_or_else(|| format!("{database}.sql").into());
                    let p = DbExportParams {
                        service,
                        database,
                        file: std::path::absolute(file)?.display().to_string(),
                        replace,
                    };
                    let p = serde_json::to_value(p)?;
                    let r: DbExported = c.call_as(method::DB_EXPORT, p).await?;
                    if cli.json {
                        println!("{}", serde_json::to_string(&r)?);
                    } else {
                        println!("wrote {} ({})", r.file, human_bytes(r.bytes));
                    }
                    return Ok(ExitCode::SUCCESS);
                }
                Some(DbCmd::Import { database, file }) => {
                    let p = DbImportParams {
                        service,
                        database,
                        file: std::path::absolute(file)?.display().to_string(),
                    };
                    let p = serde_json::to_value(p)?;
                    let r: DbImported = c.call_as(method::DB_IMPORT, p).await?;
                    if cli.json {
                        println!("{}", serde_json::to_string(&r)?);
                    } else {
                        println!("{}", imported_text(&r));
                    }
                    return Ok(ExitCode::SUCCESS);
                }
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
                        require_new_user: false,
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
            search,
        } => {
            let mut c = client(&endpoint).await?;
            if !follow {
                let r: LogsResult = c
                    .call_as(
                        method::SERVICES_LOGS,
                        serde_json::to_value(LogsParams {
                            service,
                            lines: Some(lines),
                            search,
                        })?,
                    )
                    .await?;
                print_lines(&r.lines, cli.json)?;
                return Ok(ExitCode::SUCCESS);
            }
            // The daemon sends the last lines first, then new ones, with
            // no gap and no repeats between them.
            c.call(
                method::EVENTS_SUBSCRIBE,
                serde_json::to_value(TopicsParams {
                    topics: vec![format!("{}{service}", topic::LOGS_PREFIX)],
                    log_lines: Some(lines),
                })?,
            )
            .await?;
            loop {
                if let Event::Log { lines, .. } = c.next_event().await? {
                    print_lines(&lines, cli.json)?;
                }
            }
        }
        Cmd::Mcp { allow } => {
            // stdout belongs to the protocol: nothing else may print there.
            let daemon = launch::daemon_next_to_current_exe()
                .inspect_err(|e| {
                    eprintln!("javal-env mcp: cannot start the daemon when needed: {e}");
                })
                .ok();
            javal_env_mcp::serve_stdio(javal_env_mcp::Options {
                endpoint,
                daemon,
                level: allow,
                audit: paths.logs_dir().join("mcp-audit.log"),
            })
            .await?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Top => {
            let mut c = client(&endpoint).await?;
            c.call(
                method::EVENTS_SUBSCRIBE,
                serde_json::to_value(TopicsParams {
                    topics: vec![topic::METRICS.into()],
                    log_lines: None,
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
                    proxy,
                },
        } => {
            let root = if proxy.is_some() {
                String::new()
            } else {
                let folder = match path {
                    Some(p) => p,
                    None => std::env::current_dir()?,
                };
                // The daemon may run with another working folder.
                std::path::absolute(&folder)?.display().to_string()
            };
            let mut c = client(&endpoint).await?;
            let s: SiteInfo = c
                .call_as(
                    method::SITES_ADD,
                    serde_json::to_value(SiteAddParams {
                        name,
                        root,
                        domain,
                        php,
                        server,
                        proxy,
                        // Adding again replaces the site; the daemon keeps
                        // its path rules.
                        routes: None,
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
            action:
                SiteCmd::New {
                    name,
                    template,
                    path,
                    php,
                    server,
                },
        } => {
            // The daemon may run with another working folder.
            let folder = path
                .map(std::path::absolute)
                .transpose()?
                .map(|p| p.display().to_string());
            if !cli.json {
                eprintln!("creating {name}; downloading can take a few minutes...");
            }
            let mut c = client(&endpoint).await?;
            let s: SiteInfo = c
                .call_as(
                    method::SITES_CREATE,
                    serde_json::to_value(SiteCreateParams {
                        name,
                        template,
                        folder,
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
            action: SiteCmd::Templates,
        } => {
            let mut c = client(&endpoint).await?;
            let r: SiteTemplatesResult = c.call_as(method::SITES_TEMPLATES, Value::Null).await?;
            if cli.json {
                println!("{}", serde_json::to_string(&r)?);
                return Ok(ExitCode::SUCCESS);
            }
            for t in r.templates {
                println!("{:<10} {}: {}", t.id, t.name, t.description);
                if !t.missing.is_empty() {
                    println!("{:<10} install first: {}", "", t.missing.join(", "));
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Site {
            action: SiteCmd::Open { name, program },
        } => {
            let mut c = client(&endpoint).await?;
            let list: SitesResult = c.call_as(method::SITES_LIST, Value::Null).await?;
            let Some(site) = list.sites.into_iter().find(|s| s.name == name) else {
                anyhow::bail!("no site named `{name}`");
            };
            anyhow::ensure!(
                !site.folder.is_empty(),
                "`{name}` is an app and has no folder"
            );
            javal_env_core::desktop::open(&program, std::path::Path::new(&site.folder))?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Site {
            action: SiteCmd::Detect { path },
        } => {
            // The daemon may run with another working folder.
            let folder = std::path::absolute(path.unwrap_or_else(|| PathBuf::from(".")))?
                .display()
                .to_string();
            let mut c = client(&endpoint).await?;
            let d: SiteDetected = c
                .call_as(
                    method::SITES_DETECT,
                    serde_json::to_value(SiteDetectParams { folder })?,
                )
                .await?;
            if cli.json {
                println!("{}", serde_json::to_string(&d)?);
            } else {
                print!("{}", detected_text(&d));
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Site {
            action:
                SiteCmd::Set {
                    name,
                    path,
                    php,
                    no_php,
                    domain,
                    server,
                    proxy,
                },
        } => {
            // The daemon may run with another working folder.
            let root = path
                .map(std::path::absolute)
                .transpose()?
                .map(|p| p.display().to_string());
            let mut c = client(&endpoint).await?;
            let s: SiteInfo = c
                .call_as(
                    method::SITES_UPDATE,
                    serde_json::to_value(SiteUpdateParams {
                        name,
                        root,
                        domain,
                        php: if no_php { Some(String::new()) } else { php },
                        server,
                        proxy,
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
            action: SiteCmd::Route(action),
        } => {
            let mut c = client(&endpoint).await?;
            let site = match &action {
                RouteCmd::List { site }
                | RouteCmd::Add { site, .. }
                | RouteCmd::Remove { site, .. } => site.clone(),
            };
            let list: SitesResult = c
                .call_as(method::SITES_LIST, serde_json::Value::Null)
                .await?;
            let Some(current) = list.sites.into_iter().find(|s| s.name == site) else {
                anyhow::bail!("no site named `{site}`");
            };
            let routes = match action {
                RouteCmd::List { .. } => {
                    if cli.json {
                        println!("{}", serde_json::to_string(&current.routes)?);
                    } else if current.routes.is_empty() {
                        println!("{site} has no path rules");
                    } else {
                        for r in &current.routes {
                            println!("{:<24} -> 127.0.0.1:{}", r.path, r.port);
                        }
                    }
                    return Ok(ExitCode::SUCCESS);
                }
                RouteCmd::Add { path, port, .. } => edit_routes(current.routes, &path, Some(port)),
                RouteCmd::Remove { path, .. } => {
                    let before = current.routes.len();
                    let after = edit_routes(current.routes, &path, None);
                    if after.len() == before {
                        anyhow::bail!("{site} has no path rule for {path}");
                    }
                    after
                }
            };
            let s: SiteInfo = c
                .call_as(
                    method::SITES_SET_ROUTES,
                    serde_json::to_value(SiteRoutesParams { name: site, routes })?,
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
            action: SiteCmd::Config { name, from, whole },
        } => {
            let mut c = client(&endpoint).await?;
            let Some(from) = from else {
                let s: SiteConfig = c
                    .call_as(
                        method::SITES_CONFIG,
                        serde_json::to_value(SiteParams { name })?,
                    )
                    .await?;
                if cli.json {
                    println!("{}", serde_json::to_string(&s)?);
                } else if whole && s.file.is_empty() {
                    eprintln!("{} has not written it yet; start it once", s.server);
                } else if whole {
                    print!("{}", s.file);
                } else if s.rules.is_empty() {
                    eprintln!("no rules yet; they go in {}", s.path);
                } else {
                    print!("{}", s.rules);
                }
                return Ok(ExitCode::SUCCESS);
            };
            let rules = if from.as_os_str() == "-" {
                std::io::read_to_string(std::io::stdin()).context("reading standard input")?
            } else {
                std::fs::read_to_string(&from)
                    .with_context(|| format!("reading {}", from.display()))?
            };
            let s: SiteConfig = c
                .call_as(
                    method::SITES_SET_CONFIG,
                    serde_json::to_value(SiteRulesParams {
                        name,
                        rules,
                        server: None,
                        was: None,
                    })?,
                )
                .await?;
            if cli.json {
                println!("{}", serde_json::to_string(&s)?);
            } else {
                println!("saved {}", s.path);
                for w in &s.warnings {
                    println!("  warning: {w}");
                }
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
        Cmd::Plugin { action } => plugin_cmd(action, &endpoint, cli.json).await,
        Cmd::Action {
            module,
            action,
            inputs,
            yes,
        } => action_cmd(&endpoint, cli.json, module, action, inputs, yes).await,
        Cmd::Settings {
            keep_databases_running,
            front_proxy,
            start_with_windows,
        } => {
            let mut c = client(&endpoint).await?;
            let patch = SettingsPatch {
                keep_databases_running,
                front_proxy,
                start_with_windows,
            };
            let st: Settings = if patch != SettingsPatch::default() {
                c.call_as(method::SETTINGS_SET, serde_json::to_value(patch)?)
                    .await?
            } else {
                c.call_as(method::SETTINGS_GET, Value::Null).await?
            };
            if cli.json {
                println!("{}", serde_json::to_string(&st)?);
            } else {
                let on_off = |b: bool| if b { "on" } else { "off" };
                println!(
                    "keep-databases-running  {}",
                    on_off(st.keep_databases_running)
                );
                println!("front-proxy             {}", on_off(st.front_proxy));
                if let Some(on) = st.start_with_windows {
                    println!("start-with-windows      {}", on_off(on));
                }
                for w in &st.warnings {
                    eprintln!("warning: {w}");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Path { action } => {
            let add = matches!(action, PathCmd::Add);
            println!(
                "{}",
                match (user_path::change(&paths, add)?, add) {
                    (true, true) => "added to your PATH; open a new terminal to use the commands",
                    (true, false) => "removed from your PATH",
                    (false, true) => "already on your PATH",
                    (false, false) => "not on your PATH",
                }
            );
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Cleanup { data } => cleanup::run(&paths, &endpoint, data).await,
        Cmd::Proxy => {
            let mut c = client(&endpoint).await?;
            let st: ProxyStatus = c.call_as(method::PROXY_STATUS, Value::Null).await?;
            if cli.json {
                println!("{}", serde_json::to_string(&st)?);
            } else {
                print!("{}", proxy_text(&st));
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// `jve proxy` as text.
fn proxy_text(st: &ProxyStatus) -> String {
    let mut out = String::new();
    if !st.enabled {
        out.push_str(
            "front proxy is off: Nginx serves 80/443, Apache 8080/8443 \
             (turn on with `jve settings --front-proxy on`)\n",
        );
    } else if !st.running {
        out.push_str(
            "front proxy is on; it listens while Nginx, Apache or a service with a web page \
             runs, a site has a proxy port or path rules, or a service runs on demand\n",
        );
    } else {
        let port = |p: Option<u16>| p.map_or_else(|| "off".to_owned(), |p| p.to_string());
        out.push_str(&format!(
            "front proxy running  http {}  https {}\n",
            port(st.http_port),
            port(st.https_port)
        ));
        let width = st.routes.iter().map(|r| r.domain.len()).max().unwrap_or(0);
        for r in &st.routes {
            let target = match (r.kind.as_str(), r.port) {
                (_, Some(_)) if r.sleeping => {
                    format!("{} (asleep, starts on request)", r.server)
                }
                ("app", Some(p)) => format!("app (127.0.0.1:{p})"),
                (_, Some(p)) => format!("{} (127.0.0.1:{p})", r.server),
                (_, None) => format!("{} (not running)", r.server),
            };
            out.push_str(&format!("  {:width$}  -> {target}\n", r.domain));
            for p in &r.paths {
                out.push_str(&format!(
                    "  {:width$}     {} -> 127.0.0.1:{}\n",
                    "", p.path, p.port
                ));
            }
        }
    }
    for w in &st.warnings {
        out.push_str(&format!("warning: {w}\n"));
    }
    out
}

async fn plugin_cmd(
    action: PluginCmd,
    endpoint: &Endpoint,
    json: bool,
) -> anyhow::Result<ExitCode> {
    match action {
        PluginCmd::Lint { path } => {
            let dir = match path {
                Some(p) => p,
                None => std::env::current_dir()?,
            };
            // Publishers lint official plugins too, so the reserved id
            // prefix is allowed here; installs check it again.
            match javal_env_core::plugin::lint(&dir, true) {
                Ok(m) => {
                    if json {
                        println!("{}", serde_json::json!({ "ok": true, "id": m.id }));
                    } else {
                        println!(
                            "{} {} ({}) looks good",
                            m.name,
                            m.version.as_deref().unwrap_or("?"),
                            m.id
                        );
                    }
                    Ok(ExitCode::SUCCESS)
                }
                Err(e) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({ "ok": false, "error": e.to_string() })
                        );
                    } else {
                        eprintln!("{e}");
                    }
                    Ok(ExitCode::FAILURE)
                }
            }
        }
        PluginCmd::List => {
            let mut c = client(endpoint).await?;
            let r: PluginsResult = c.call_as(method::PLUGINS_LIST, Value::Null).await?;
            if json {
                println!("{}", serde_json::to_string(&r)?);
            } else if r.plugins.is_empty() {
                println!("no plugins installed");
            } else {
                for p in &r.plugins {
                    match &p.error {
                        Some(e) => println!("err {:<32} {e}", p.id),
                        None => println!(
                            "{} {:<32} {:<10} {:<8} {}",
                            if p.enabled { "on " } else { "off" },
                            p.id,
                            p.version.as_deref().unwrap_or("-"),
                            p.source,
                            p.name
                        ),
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        PluginCmd::Search { query } => {
            let mut c = client(endpoint).await?;
            let r: PluginsAvailableResult =
                c.call_as(method::PLUGINS_AVAILABLE, Value::Null).await?;
            let q = query.map(|q| q.to_lowercase());
            let hits: Vec<_> = r
                .plugins
                .iter()
                .filter(|p| {
                    q.as_deref().is_none_or(|q| {
                        p.id.to_lowercase().contains(q)
                            || p.name.to_lowercase().contains(q)
                            || p.description.to_lowercase().contains(q)
                    })
                })
                .collect();
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "plugins": hits, "problems": r.problems })
                );
            } else {
                for p in &r.problems {
                    eprintln!("warning: {p}");
                }
                if hits.is_empty() {
                    println!("no plugins found");
                }
                for p in hits {
                    let state = match (&p.installed_version, p.update) {
                        (Some(_), true) => "update",
                        (Some(_), false) => "installed",
                        (None, _) => "",
                    };
                    println!(
                        "{:<32} {:<10} {:<10} {:<9} {}",
                        p.id, p.version, p.source, state, p.name
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        PluginCmd::Install {
            target,
            dev: false,
            source,
        } => {
            let (id, version) = match target.split_once('@') {
                Some((id, v)) => (id.to_owned(), Some(v.to_owned())),
                None => (target.clone(), None),
            };
            if Path::new(&target).is_dir() || target.contains(['/', '\\']) {
                bail!(
                    "{target} looks like a folder; add --dev to install an unsigned plugin folder"
                );
            }
            let mut c = client(endpoint).await?;
            let p: PluginInfo = c
                .call_as(
                    method::PLUGINS_INSTALL,
                    serde_json::to_value(PluginInstallParams {
                        id,
                        version,
                        source,
                    })?,
                )
                .await?;
            print_installed(&p, json)?;
            Ok(ExitCode::SUCCESS)
        }
        PluginCmd::Update { id } => {
            let mut c = client(endpoint).await?;
            let p: PluginInfo = c
                .call_as(
                    method::PLUGINS_UPDATE,
                    serde_json::to_value(PluginIdParams { id })?,
                )
                .await?;
            print_installed(&p, json)?;
            Ok(ExitCode::SUCCESS)
        }
        PluginCmd::Source { action } => {
            let mut c = client(endpoint).await?;
            let r: PluginSourcesResult = match action {
                SourceCmd::List => c.call_as(method::PLUGINS_SOURCES_LIST, Value::Null).await?,
                SourceCmd::Add { url, key, name } => {
                    c.call_as(
                        method::PLUGINS_SOURCES_ADD,
                        serde_json::to_value(PluginSourceAddParams { url, key, name })?,
                    )
                    .await?
                }
                SourceCmd::Remove { source } => {
                    c.call_as(
                        method::PLUGINS_SOURCES_REMOVE,
                        serde_json::to_value(PluginSourceRemoveParams { source })?,
                    )
                    .await?
                }
            };
            if json {
                println!("{}", serde_json::to_string(&r)?);
            } else {
                for s in &r.sources {
                    println!(
                        "{:<12} {} {}",
                        s.name,
                        s.url,
                        if s.official {
                            "(built-in keys)"
                        } else {
                            &s.key
                        }
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        PluginCmd::New { id, dir, code } => {
            let dir = scaffold::create(&id, dir.as_deref(), code)?;
            if json {
                let plugin = if code {
                    dir.join("plugin")
                } else {
                    dir.clone()
                };
                println!(
                    "{}",
                    serde_json::json!({ "dir": dir.display().to_string(), "plugin": plugin.display().to_string() })
                );
            } else if code {
                println!("created {}", dir.display());
                println!("build its code as its README.md says, then install it");
            } else {
                println!("created {}", dir.display());
                println!(
                    "edit plugin.toml, then run `jve plugin lint` and \
                     `jve plugin install --dev .` there"
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        PluginCmd::Pack { path, out, url } => {
            let entry = pack::pack(&path, out.as_deref(), url.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&entry)?);
            Ok(ExitCode::SUCCESS)
        }
        PluginCmd::Install {
            target, dev: true, ..
        } => {
            let path = std::path::absolute(PathBuf::from(&target))?;
            let m = javal_env_core::plugin::lint(&path, false).map_err(|e| anyhow::anyhow!(e))?;
            if !json {
                println!(
                    "{} {} (unsigned, from {})",
                    m.name,
                    m.version.as_deref().unwrap_or("?"),
                    path.display()
                );
            }
            let mut c = client(endpoint).await?;
            // Ask the daemon what this folder will do with the settings saved
            // for it (a reinstall keeps them), and install exactly that.
            let seen: PluginInfo = c
                .call_as(
                    method::PLUGINS_INSPECT_LOCAL,
                    serde_json::to_value(PluginInstallLocalParams {
                        path: path.display().to_string(),
                        expected: None,
                    })?,
                )
                .await?;
            let p: PluginInfo = c
                .call_as(
                    method::PLUGINS_INSTALL_LOCAL,
                    serde_json::to_value(PluginInstallLocalParams {
                        path: path.display().to_string(),
                        expected: Some(javal_env_core::rpc::PluginExpected {
                            id: seen.id.clone(),
                            version: seen.version.clone(),
                            permissions: seen.permissions.clone(),
                        }),
                    })?,
                )
                .await?;
            print_installed(&p, json)?;
            Ok(ExitCode::SUCCESS)
        }
        PluginCmd::Remove { id, purge } => {
            let mut c = client(endpoint).await?;
            let p: PluginInfo = c
                .call_as(
                    method::PLUGINS_REMOVE,
                    serde_json::to_value(PluginRemoveParams { id, purge })?,
                )
                .await?;
            if json {
                println!("{}", serde_json::to_string(&p)?);
            } else if purge {
                println!("removed {} and its data", p.name);
            } else {
                println!("removed {}; its data and settings were kept", p.name);
            }
            Ok(ExitCode::SUCCESS)
        }
        PluginCmd::Settings { module } => {
            let mut c = client(endpoint).await?;
            let s: ModuleSettings = c
                .call_as(
                    method::MODULES_SETTINGS,
                    serde_json::to_value(ModuleParams { module })?,
                )
                .await?;
            print_module_settings(&s, json)?;
            Ok(ExitCode::SUCCESS)
        }
        PluginCmd::Set { module, values } => {
            let mut c = client(endpoint).await?;
            let current: ModuleSettings = c
                .call_as(
                    method::MODULES_SETTINGS,
                    serde_json::to_value(ModuleParams {
                        module: module.clone(),
                    })?,
                )
                .await?;
            let values = values
                .into_iter()
                .map(|(k, v)| {
                    let list = current
                        .settings
                        .iter()
                        .any(|s| s.key == k && s.kind == "list");
                    Ok((k.clone(), setting_arg(&k, v, list)?))
                })
                .collect::<anyhow::Result<_>>()?;
            let s: ModuleSettings = c
                .call_as(
                    method::MODULES_SET_SETTINGS,
                    serde_json::to_value(ModuleSettingsPatch { module, values })?,
                )
                .await?;
            print_module_settings(&s, json)?;
            if !json && !s.restarted.is_empty() {
                println!("restarted {}", s.restarted.join(", "));
            }
            if !json {
                for p in &s.problems {
                    eprintln!("warning: {p}");
                }
            }
            Ok(if s.problems.is_empty() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
    }
}

fn print_installed(p: &PluginInfo, json: bool) -> anyhow::Result<()> {
    if json {
        println!("{}", serde_json::to_string(p)?);
        return Ok(());
    }
    for w in &p.warnings {
        eprintln!("warning: {w}");
    }
    println!(
        "installed {} {} from {}; it is {}",
        p.name,
        p.version.as_deref().unwrap_or(""),
        p.source,
        if p.enabled { "on" } else { "off" }
    );
    println!("{}", permissions_text(&p.permissions));
    Ok(())
}

/// What a plugin will do, as printed around an install.
fn permissions_text(m: &javal_env_core::rpc::PluginPermissions) -> String {
    let ports = &m.ports;
    let mut out = Vec::new();
    if !ports.is_empty() {
        out.push(format!(
            "  listens on 127.0.0.1 ports {}",
            ports
                .iter()
                .map(u16::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !m.binaries.is_empty() {
        out.push(format!("  adds commands {}", m.binaries.join(", ")));
    }
    if m.keeps_running {
        out.push("  keeps running after Javal Env exits".to_owned());
    }
    let steps = m.setup_steps;
    if steps > 0 {
        out.push(format!(
            "  runs {steps} setup step(s) before its first start"
        ));
    }
    if !m.actions.is_empty() {
        out.push(format!(
            "  offers actions you run yourself: {}",
            m.actions.join(", ")
        ));
    }
    if !m.web.is_empty() {
        out.push(format!("  serves a web page at {}", m.web.join(", ")));
    }
    if !m.code.is_empty() {
        out.push(format!(
            "  runs its own code in a sandbox, with no files but its services' own: {}",
            m.code.join(", ")
        ));
    }
    if !m.code_programs.is_empty() {
        out.push(format!(
            "  its code may run the programs {}",
            m.code_programs.join(", ")
        ));
    }
    if m.code_connects {
        out.push("  its code may connect to its own ports".to_owned());
    }
    if out.is_empty() {
        out.push("  no services, commands or ports".to_owned());
    }
    out.join("\n")
}

async fn action_cmd(
    endpoint: &Endpoint,
    json: bool,
    module: String,
    action: Option<String>,
    inputs: Vec<(String, String)>,
    yes: bool,
) -> anyhow::Result<ExitCode> {
    let mut c = client(endpoint).await?;
    let Some(action) = action else {
        let list: ModuleActions = c
            .call_as(
                method::MODULES_ACTIONS,
                serde_json::to_value(ModuleParams { module })?,
            )
            .await?;
        if json {
            println!("{}", serde_json::to_string(&list)?);
        } else if list.actions.is_empty() {
            println!("{} has no actions", list.module);
        } else {
            for a in &list.actions {
                let ins: Vec<String> = a
                    .inputs
                    .iter()
                    .map(|i| format!("{}=<{}>", i.key, i.kind))
                    .collect();
                println!(
                    "{:<16} {}{}{}",
                    a.id,
                    a.label,
                    if ins.is_empty() {
                        String::new()
                    } else {
                        format!("  [{}]", ins.join(" "))
                    },
                    if a.confirm.is_some() {
                        "  (asks first)"
                    } else {
                        ""
                    }
                );
            }
        }
        return Ok(ExitCode::SUCCESS);
    };
    let params = RunActionParams {
        module,
        action,
        inputs: inputs
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect(),
        confirmed: yes,
    };
    let r: ActionResult = c
        .call_as(method::MODULES_RUN_ACTION, serde_json::to_value(params)?)
        .await?;
    if json {
        println!("{}", serde_json::to_string(&r)?);
    } else {
        print!("{}", r.output);
        if !r.output.is_empty() && !r.output.ends_with('\n') {
            println!();
        }
        if r.truncated {
            eprintln!("(output cut to the last 64 KiB)");
        }
        if !r.ok {
            eprintln!(
                "{} failed{}",
                r.action,
                r.exit_code
                    .map_or(String::new(), |c| format!(" with exit code {c}"))
            );
        }
    }
    Ok(if r.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// A `key=value` argument as JSON: a list setting is written as a JSON
/// array; anything else goes as text, which the daemon converts by type.
fn setting_arg(key: &str, v: String, list: bool) -> anyhow::Result<Value> {
    if list {
        serde_json::from_str(&v)
            .map_err(|e| anyhow::anyhow!("setting `{key}`: the list is not valid JSON: {e}"))
    } else {
        Ok(Value::String(v))
    }
}

fn print_module_settings(s: &ModuleSettings, json: bool) -> anyhow::Result<()> {
    if json {
        println!("{}", serde_json::to_string(s)?);
        return Ok(());
    }
    if s.settings.is_empty() {
        println!("{} has no settings", s.module);
    }
    for st in &s.settings {
        let show = |v: &Value| match v {
            Value::String(t) => t.clone(),
            Value::Array(items) => format!("{} items", items.len()),
            other => other.to_string(),
        };
        println!(
            "{:<20} {:<12} {:<8} {}{}",
            st.key,
            show(&st.value),
            st.kind,
            st.label,
            if st.value == st.default {
                String::new()
            } else {
                format!(" (default {})", show(&st.default))
            }
        );
        for item in st.value.as_array().into_iter().flatten() {
            let fields: Vec<String> = st
                .fields
                .iter()
                .map(|f| format!("{}={}", f.key, show(&item[&f.key])))
                .collect();
            println!("{:<20} - {}", "", fields.join(" "));
        }
    }
    Ok(())
}

fn parse_on_off(s: &str) -> Result<bool, String> {
    match s.to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" => Ok(true),
        "off" | "false" | "no" => Ok(false),
        other => Err(format!("`{other}`: use on or off")),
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

/// Path rules with the rule for `path` set to `port`, or removed when
/// `port` is `None`. Paths compare without a trailing `/`.
fn edit_routes(
    mut routes: Vec<javal_env_core::site::PathRoute>,
    path: &str,
    port: Option<u16>,
) -> Vec<javal_env_core::site::PathRoute> {
    let key = |p: &str| p.trim_end_matches('/').to_owned();
    routes.retain(|r| key(&r.path) != key(path));
    if let Some(port) = port {
        routes.push(javal_env_core::site::PathRoute {
            path: path.to_owned(),
            port,
        });
    }
    routes
}

/// What a folder holds, and the command that adds it.
fn detected_text(d: &SiteDetected) -> String {
    let name = d.name.as_deref().unwrap_or("<name>");
    let what = d.label.as_deref().unwrap_or("Not recognised");
    let add = match d.port {
        Some(port) => format!("jve site add {name} --proxy {port}"),
        None => format!(
            "jve site add {name} \"{}\"{}",
            d.root,
            if d.php { " --php latest" } else { "" }
        ),
    };
    format!("{what}\n  folder: {}\n  add it: {add}\n", d.folder)
}

fn print_site(s: &SiteInfo) {
    let php = match (&s.php_version, &s.php, s.proxy) {
        (_, _, Some(_)) => "app".to_owned(),
        (Some(v), _, _) => format!("php {v}"),
        (None, Some(r), _) => format!("php {r}?"),
        (None, None, None) => "static".to_owned(),
    };
    let target = match s.proxy {
        Some(port) => format!("-> 127.0.0.1:{port}"),
        None => s.root.clone(),
    };
    println!("{:<16} {:<32} {:<12} {target}", s.name, s.url, php);
    if !s.https_url.is_empty() {
        println!("{:<16} {}", "", s.https_url);
    }
    if let Some(m) = &s.module {
        println!("{:<16} built in, from module {m}", "");
    }
    for r in &s.routes {
        println!("{:<16} {} -> 127.0.0.1:{}", "", r.path, r.port);
    }
    for w in &s.warnings {
        println!("  warning: {w}");
    }
}

/// `1 minute`, `15 minutes`.
fn minutes(n: u16) -> String {
    if n == 1 {
        "1 minute".into()
    } else {
        format!("{n} minutes")
    }
}

async fn one_service(c: &mut launch::DaemonClient, name: &str) -> anyhow::Result<ServiceInfo> {
    let r: ServicesResult = c.call_as(method::SERVICES_LIST, Value::Null).await?;
    r.services
        .into_iter()
        .find(|s| s.name == name)
        .ok_or_else(|| anyhow::anyhow!("unknown service `{name}`"))
}

/// The version line of `jve use`.
fn version_text(s: &ServiceInfo) -> String {
    match &s.chosen_version {
        Some(v) => format!(
            "version: {v}, chosen; `jve use {} latest` goes back to the newest",
            s.name
        ),
        None => {
            "version: the newest installed (a database stays on the release of its data)".into()
        }
    }
}

/// The answer of `jve db <service> import`.
fn imported_text(r: &DbImported) -> String {
    let made = if r.created { " (new)" } else { "" };
    match r.tables {
        0 => format!(
            "imported, but {}{made} has no tables: the file may name another database",
            r.database
        ),
        1 => format!("imported: {}{made} has 1 table", r.database),
        n => format!("imported: {}{made} has {n} tables", r.database),
    }
}

/// One version of `jve php`.
fn php_text(p: &PhpInfo) -> String {
    let names = |on: bool| {
        let names: Vec<&str> = p
            .extensions
            .iter()
            .filter(|e| e.installed && e.on == on)
            .map(|e| e.name.as_str())
            .collect();
        if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(", ")
        }
    };
    let time = match p.max_seconds {
        0 => "no limit".to_owned(),
        s => format!("{s} s"),
    };
    let mut s = format!(
        "PHP {}\n  memory {} MB, uploads up to {} MB, time {time}\n  on:  {}\n  off: {}\n  \
         your own settings: {}",
        p.version,
        p.memory_mb,
        p.upload_mb,
        names(true),
        names(false),
        p.custom_ini
    );
    if let Some(m) = &p.message {
        s.push_str(&format!("\n  {m}"));
    }
    s
}

/// The on-demand line of `jve on-demand`.
fn on_demand_text(s: &ServiceInfo) -> String {
    match &s.on_demand {
        None => format!("{} starts and stops only when you say so", s.name),
        Some(d) if d.active => format!(
            "{} starts on its first request or connection and stops after {} without use",
            s.name,
            minutes(d.idle_minutes)
        ),
        Some(d) => format!(
            "{} is set to run on demand (stops after {} idle), but nothing can wake it \
             now: {}",
            s.name,
            minutes(d.idle_minutes),
            s.message.as_deref().unwrap_or(
                "its module must be on and a version installed; web servers also need the \
                 front proxy"
            )
        ),
    }
}

/// Whether a service that was just started is already down, or on its next
/// try. One that sleeps wakes up when it is needed.
fn stopped_again(s: &ServiceInfo) -> bool {
    !matches!(s.status.as_str(), "running" | "sleeping")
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
    let detail = match &s.on_demand {
        Some(d) if d.active => format!("{detail} (on demand, {} min)", d.idle_minutes)
            .trim_start()
            .to_owned(),
        _ => detail,
    };
    println!(
        "{:<10} {:<10} {:<10} ports {:<8} {detail}",
        s.name,
        s.status,
        s.version.as_deref().unwrap_or("-"),
        ports.join(","),
    );
}

/// Log lines as text, or as one `{"lines": [...]}` object per batch.
fn print_lines(lines: &[String], json: bool) -> anyhow::Result<()> {
    if json {
        println!(
            "{}",
            serde_json::to_string(&LogsResult {
                lines: lines.to_vec()
            })?
        );
    } else {
        for l in lines {
            println!("{l}");
        }
    }
    Ok(())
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
async fn client(endpoint: &Endpoint) -> anyhow::Result<launch::DaemonClient> {
    match connect(endpoint).await {
        Ok(c) => return Ok(c),
        Err(IpcError::NotRunning(_)) => {}
        Err(e) => return Err(e.into()),
    }
    let exe = launch::daemon_next_to_current_exe()?;
    launch::connect_or_start(endpoint, &exe)
        .await
        .map_err(|e| anyhow::anyhow!("daemon did not start: {e}"))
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

async fn daemon(
    action: DaemonCmd,
    paths: &Paths,
    endpoint: &Endpoint,
    json: bool,
) -> anyhow::Result<ExitCode> {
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
                let s: StatusResult = c.call_as(method::STATUS, Value::Null).await?;
                c.call(method::SHUTDOWN, Value::Null).await?;
                drop(c);
                let gone = launch::wait_stopped(paths, s.pid);
                tokio::pin!(gone);
                match tokio::time::timeout(Duration::from_secs(2), &mut gone).await {
                    Ok(r) => r?,
                    Err(_) => {
                        eprintln!("waiting until the services have stopped...");
                        gone.await?;
                    }
                }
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
    let exe = launch::daemon_next_to_current_exe()?;
    launch::spawn_daemon(&exe, endpoint).with_context(|| format!("starting {}", exe.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use javal_env_core::rpc::PhpExtension;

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
        let c = Cli::try_parse_from(["jve", "db", "mariadb", "export", "shop"]).expect("export");
        assert!(matches!(
            c.command,
            Cmd::Db {
                action: Some(DbCmd::Export {
                    file: None,
                    replace: false,
                    ..
                }),
                ..
            }
        ));
        let c = Cli::try_parse_from(["jve", "db", "mariadb", "import", "shop", "a.sql"]);
        assert!(matches!(
            c.expect("import").command,
            Cmd::Db { action: Some(DbCmd::Import { database, .. }), .. } if database == "shop"
        ));
        let done = |tables| DbImported {
            database: "shop".into(),
            created: true,
            tables,
        };
        assert_eq!(imported_text(&done(2)), "imported: shop (new) has 2 tables");
        assert!(imported_text(&done(0)).contains("another database"));
        // A password without a user has nobody to belong to.
        assert!(
            Cli::try_parse_from(["jve", "db", "mariadb", "create", "x", "--password", "p"])
                .is_err()
        );
        let c = Cli::try_parse_from(["jve", "restart", "nginx"]).expect("restart");
        assert!(matches!(c.command, Cmd::Restart { service } if service == "nginx"));
    }

    #[test]
    fn plugin_commands_parse() {
        let c = Cli::try_parse_from(["jve", "plugin", "set", "a.b.c", "port=2525", "mode=x=y"])
            .expect("set");
        match c.command {
            Cmd::Plugin {
                action: PluginCmd::Set { module, values },
            } => {
                assert_eq!(module, "a.b.c");
                assert_eq!(
                    values,
                    vec![
                        ("port".to_owned(), "2525".to_owned()),
                        ("mode".to_owned(), "x=y".to_owned())
                    ]
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(Cli::try_parse_from(["jve", "plugin", "set", "a.b.c"]).is_err());
        assert!(Cli::try_parse_from(["jve", "plugin", "set", "a.b.c", "port"]).is_err());
        assert!(Cli::try_parse_from(["jve", "plugin", "set", "a.b.c", "=1"]).is_err());
        let c = Cli::try_parse_from(["jve", "plugin", "install", "./p", "--dev"]).expect("dev");
        assert!(matches!(
            c.command,
            Cmd::Plugin {
                action: PluginCmd::Install { dev: true, .. }
            }
        ));
        let c = Cli::try_parse_from(["jve", "plugin", "install", "a.b.c@1.2"]).expect("id");
        assert!(matches!(
            c.command,
            Cmd::Plugin {
                action: PluginCmd::Install { dev: false, .. }
            }
        ));
        let c = Cli::try_parse_from([
            "jve",
            "plugin",
            "source",
            "add",
            "https://x/",
            "--key",
            "ab",
            "--name",
            "x",
        ])
        .expect("source add");
        assert!(matches!(
            c.command,
            Cmd::Plugin {
                action: PluginCmd::Source {
                    action: SourceCmd::Add { .. }
                }
            }
        ));
        assert!(Cli::try_parse_from(["jve", "plugin", "source", "add", "https://x/"]).is_err());
        assert!(
            Cli::try_parse_from(["jve", "plugin", "install", "./p", "--dev", "--source", "x"])
                .is_err()
        );
        let c = Cli::try_parse_from(["jve", "plugin", "rm", "a.b.c", "--purge"]).expect("rm");
        assert!(matches!(
            c.command,
            Cmd::Plugin {
                action: PluginCmd::Remove { purge: true, .. }
            }
        ));
    }

    #[test]
    fn proxy_text_lists_routes() {
        let mut st = ProxyStatus {
            enabled: true,
            ..ProxyStatus::default()
        };
        assert!(proxy_text(&st).contains("listens while Nginx, Apache"));
        st.running = true;
        st.http_port = Some(80);
        st.routes = vec![
            javal_env_core::rpc::ProxyRoute {
                domain: "shop.test".into(),
                kind: "site".into(),
                server: "nginx".into(),
                port: Some(18080),
                paths: vec![javal_env_core::site::PathRoute {
                    path: "/socket".into(),
                    port: 6001,
                }],
                sleeping: false,
            },
            javal_env_core::rpc::ProxyRoute {
                domain: "legacy.test".into(),
                kind: "site".into(),
                server: "apache".into(),
                port: None,
                paths: Vec::new(),
                sleeping: false,
            },
            javal_env_core::rpc::ProxyRoute {
                domain: "mail.test".into(),
                kind: "web".into(),
                server: "mailpit".into(),
                port: Some(8025),
                paths: Vec::new(),
                sleeping: true,
            },
            javal_env_core::rpc::ProxyRoute {
                domain: "api.test".into(),
                kind: "app".into(),
                server: "app".into(),
                port: Some(3000),
                paths: Vec::new(),
                sleeping: false,
            },
        ];
        let text = proxy_text(&st);
        assert!(text.contains("http 80  https off"), "{text}");
        assert!(
            text.contains("shop.test    -> nginx (127.0.0.1:18080)"),
            "{text}"
        );
        assert!(text.contains("apache (not running)"));
        assert!(text.contains("/socket -> 127.0.0.1:6001"), "{text}");
        assert!(text.contains("app (127.0.0.1:3000)"), "{text}");
        assert!(
            text.contains("mailpit (asleep, starts on request)"),
            "{text}"
        );
        st.enabled = false;
        assert!(proxy_text(&st).contains("front proxy is off"));
    }

    #[test]
    fn use_command_parses() {
        let c = Cli::try_parse_from(["jve", "use", "nginx", "1.28"]).expect("set");
        assert!(matches!(
            c.command,
            Cmd::Use { service, version: Some(v) } if service == "nginx" && v == "1.28"
        ));
        let c = Cli::try_parse_from(["jve", "use", "nginx"]).expect("show");
        assert!(matches!(c.command, Cmd::Use { version: None, .. }));
    }

    #[test]
    fn php_command_parses_and_prints() {
        let c = Cli::try_parse_from([
            "jve",
            "php",
            "8.4",
            "--memory",
            "1024",
            "--on",
            "xdebug,redis",
            "--off",
            "intl",
        ])
        .expect("set");
        assert!(matches!(
            c.command,
            Cmd::Php { version: Some(v), memory: Some(1024), on, off, .. }
                if v == "8.4" && on == ["xdebug", "redis"] && off == ["intl"]
        ));
        assert!(Cli::try_parse_from(["jve", "php"]).is_ok());
        assert!(Cli::try_parse_from(["jve", "php", "--memory", "512"]).is_err());

        let extension = |name: &str, on, installed| PhpExtension {
            name: name.into(),
            on,
            installed,
        };
        let text = php_text(&PhpInfo {
            php: "8.4".into(),
            version: "8.4.15".into(),
            memory_mb: 512,
            upload_mb: 128,
            max_seconds: 0,
            extensions: vec![
                extension("curl", true, true),
                extension("xdebug", false, false),
            ],
            custom_ini: "custom.ini".into(),
            message: Some("saved, but it did not start".into()),
        });
        assert!(text.contains("time no limit"), "{text}");
        assert!(text.contains("on:  curl"), "{text}");
        assert!(
            text.contains("off: none"),
            "not installed is not off: {text}"
        );
        assert!(text.contains("did not start"), "{text}");
    }

    #[test]
    fn on_demand_command_parses_and_prints() {
        let c =
            Cli::try_parse_from(["jve", "on-demand", "nginx", "on", "--idle", "5"]).expect("on");
        assert!(matches!(
            c.command,
            Cmd::OnDemand { service, state: Some(true), idle: Some(5) } if service == "nginx"
        ));
        let c = Cli::try_parse_from(["jve", "on-demand", "nginx"]).expect("show");
        assert!(matches!(
            c.command,
            Cmd::OnDemand {
                state: None,
                idle: None,
                ..
            }
        ));
        assert!(Cli::try_parse_from(["jve", "on-demand", "nginx", "maybe"]).is_err());

        let mut s = ServiceInfo {
            name: "nginx".into(),
            module: "ge.javal.env.nginx".into(),
            module_enabled: true,
            status: "sleeping".into(),
            pid: None,
            since: None,
            version: None,
            chosen_version: None,
            data_version: None,
            ports: vec![18080],
            message: None,
            log: String::new(),
            on_demand: None,
            on_demand_capable: true,
        };
        assert!(on_demand_text(&s).contains("only when you say so"));
        s.on_demand = Some(javal_env_core::rpc::OnDemandInfo {
            idle_minutes: 15,
            active: true,
        });
        assert!(on_demand_text(&s).contains("after 15 minutes without use"));
        s.on_demand = Some(javal_env_core::rpc::OnDemandInfo {
            idle_minutes: 15,
            active: false,
        });
        assert!(on_demand_text(&s).contains("nothing can wake it"));
        assert_eq!(minutes(1), "1 minute");
    }

    #[test]
    fn a_service_that_crashed_at_once_has_not_started() {
        let with = |status: &str| -> ServiceInfo {
            serde_json::from_value(serde_json::json!({
                "name": "garnet", "module": "m", "module_enabled": true,
                "status": status, "ports": [6379], "log": "",
            }))
            .expect("service")
        };
        for status in ["restarting", "failed", "stopped"] {
            assert!(stopped_again(&with(status)), "{status}");
        }
        for status in ["running", "sleeping"] {
            assert!(!stopped_again(&with(status)), "{status}");
        }
    }

    #[test]
    fn settings_command_parses() {
        let c = Cli::try_parse_from(["jve", "settings"]).expect("show");
        assert!(matches!(
            c.command,
            Cmd::Settings {
                keep_databases_running: None,
                front_proxy: None,
                start_with_windows: None
            }
        ));
        let c = Cli::try_parse_from(["jve", "settings", "--front-proxy", "off"]).expect("proxy");
        assert!(matches!(
            c.command,
            Cmd::Settings {
                front_proxy: Some(false),
                ..
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["jve", "proxy"])
                .expect("proxy")
                .command,
            Cmd::Proxy
        ));
        let c =
            Cli::try_parse_from(["jve", "settings", "--keep-databases-running", "on"]).expect("on");
        assert!(matches!(
            c.command,
            Cmd::Settings {
                keep_databases_running: Some(true),
                front_proxy: None,
                start_with_windows: None
            }
        ));
        assert!(
            Cli::try_parse_from(["jve", "settings", "--keep-databases-running", "maybe"]).is_err()
        );
    }

    #[test]
    fn mcp_command_parses() {
        let c = Cli::try_parse_from(["jve", "mcp", "--allow", "read"]).expect("mcp");
        assert!(matches!(
            c.command,
            Cmd::Mcp {
                allow: javal_env_mcp::Level::Read
            }
        ));
        let c = Cli::try_parse_from(["jve", "mcp", "--allow", "full"]).expect("mcp full");
        assert!(matches!(
            c.command,
            Cmd::Mcp {
                allow: javal_env_mcp::Level::Full
            }
        ));
        assert!(Cli::try_parse_from(["jve", "mcp", "--allow", "admin"]).is_err());
    }

    #[test]
    fn route_edits() {
        let r = |path: &str, port| javal_env_core::site::PathRoute {
            path: path.into(),
            port,
        };
        let routes = edit_routes(vec![r("/a", 1)], "/b", Some(2));
        assert_eq!(routes, vec![r("/a", 1), r("/b", 2)]);
        let routes = edit_routes(routes, "/a/", Some(3));
        assert_eq!(routes, vec![r("/b", 2), r("/a/", 3)], "same path, new port");
        assert_eq!(edit_routes(routes, "/a", None), vec![r("/b", 2)]);
    }

    #[test]
    fn site_commands_parse() {
        let c = Cli::try_parse_from(["jve", "site", "add", "shop", "C:/www/shop", "--php", "8.3"])
            .expect("add");
        assert!(matches!(
            c.command,
            Cmd::Site { action: SiteCmd::Add { name, php: Some(p), path: Some(_), domain: None, server: None, proxy: None } }
                if name == "shop" && p == "8.3"
        ));
        let c = Cli::try_parse_from(["jve", "site", "add", "api", "--proxy", "3000"]).expect("app");
        assert!(matches!(
            c.command,
            Cmd::Site {
                action: SiteCmd::Add {
                    proxy: Some(3000),
                    path: None,
                    ..
                }
            }
        ));
        assert!(
            Cli::try_parse_from(["jve", "site", "add", "api", "/www", "--proxy", "3000"]).is_err(),
            "a folder or a port, not both"
        );
        let c = Cli::try_parse_from(["jve", "site", "route", "add", "shop", "/socket", "6001"])
            .expect("route add");
        assert!(matches!(
            c.command,
            Cmd::Site {
                action: SiteCmd::Route(RouteCmd::Add { port: 6001, .. })
            }
        ));
        for ok in [
            &["jve", "site", "open", "shop"][..],
            &["jve", "site", "open", "shop", "--in", "vscode"],
            &["jve", "site", "detect"],
        ] {
            assert!(Cli::try_parse_from(ok).is_ok(), "{ok:?}");
        }
        assert!(Cli::try_parse_from(["jve", "site", "set", "shop", "--php", "8.4"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "jve", "site", "set", "shop", "--no-php", "--server", "apache"
            ])
            .is_ok()
        );
        for bad in [
            &["jve", "site", "set", "shop"][..],
            &["jve", "site", "set", "shop", "--php", "8.4", "--no-php"],
        ] {
            assert!(Cli::try_parse_from(bad).is_err(), "{bad:?}");
        }
        assert!(Cli::try_parse_from(["jve", "site", "route", "rm", "shop", "/socket"]).is_ok());
        assert!(Cli::try_parse_from(["jve", "site", "route", "ls", "shop"]).is_ok());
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

    #[test]
    fn detected_projects_say_how_to_add_them() {
        let mut d = SiteDetected {
            folder: "/www/shop".into(),
            root: "/www/shop/public".into(),
            kind: Some("laravel".into()),
            label: Some("Laravel".into()),
            php: true,
            port: None,
            name: Some("shop".into()),
        };
        let text = detected_text(&d);
        assert!(text.starts_with("Laravel\n"), "{text}");
        assert!(
            text.contains(r#"jve site add shop "/www/shop/public" --php latest"#),
            "{text}"
        );
        d.port = Some(3000);
        assert!(detected_text(&d).contains("jve site add shop --proxy 3000"));
    }

    #[test]
    fn list_settings_take_json() {
        assert_eq!(
            setting_arg("port", "2525".into(), false).expect("text"),
            Value::String("2525".into())
        );
        assert_eq!(
            setting_arg("motd", "[info] hi".into(), false).expect("text"),
            Value::String("[info] hi".into())
        );
        let v = setting_arg("users", r#"[{"name":"ann"}]"#.into(), true).expect("list");
        assert_eq!(v[0]["name"], "ann");
        assert!(setting_arg("users", "[{".into(), true).is_err());
    }
}
