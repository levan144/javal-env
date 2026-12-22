//! Services as clients see them: which ones exist (from module
//! manifests), which version runs, and the RPC operations on them.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use javal_env_core::config::Config;
use javal_env_core::module::{
    Catalog, Launcher, Manifest, Origin, ServiceTemplate, expand_arg, is_script_safe_arg,
};
use javal_env_core::paths::Paths;
use javal_env_core::resolve::{find_executable, find_program};
use javal_env_core::rpc::ServiceInfo;
use javal_env_core::site::{self, Layout};
use javal_env_core::version::{Version, installed_versions};

use crate::installer::InstallError;
use crate::sites::{self, POOL_PREFIX, Pool, pool_of_worker};
use crate::supervisor::{ServiceSpec, Status, SuperviseError, Supervisor, tail};

type Result<T> = std::result::Result<T, InstallError>;

const NGINX_TEMPLATE: &str = include_str!("../templates/nginx.conf");
/// Default HTTPS server, added to `nginx.conf` when Nginx serves 443.
const NGINX_HTTPS_DEFAULT: &str = "\
    # HTTPS for names without a site. Certificates come from the local CA;
    # trust it once with `jve tls trust`.
    server {
        listen       127.0.0.1:443 ssl default_server;
        server_name  localhost;
        root         \"{state}/html\";
        index        index.html;
        ssl_certificate      \"{cert}\";
        ssl_certificate_key  \"{key}\";
    }
";
const APACHE_TEMPLATE: &str = include_str!("../templates/httpd.conf");
/// Added to `httpd.conf` when Apache serves HTTPS.
const APACHE_HTTPS: &str = "\
# Behind the Javal Env front proxy this is an internal port with TLS too, so
# that rewrite rules and PHP know the browser used HTTPS.
Listen 127.0.0.1:{https_port}
<IfModule !ssl_module>
    LoadModule ssl_module modules/mod_ssl.so
</IfModule>
<IfModule !socache_shmcb_module>
    LoadModule socache_shmcb_module modules/mod_socache_shmcb.so
</IfModule>
SSLSessionCache \"shmcb:{state}/logs/ssl_scache(512000)\"
SSLProtocol all -SSLv3 -TLSv1 -TLSv1.1
# HTTPS for names without a site. Trust the local CA once with `jve tls trust`.
<VirtualHost 127.0.0.1:{https_port}>
    ServerName {https_name}
    DocumentRoot \"{state}/html\"
    SSLEngine on
    SSLCertificateFile \"{cert}\"
    SSLCertificateKeyFile \"{key}\"
</VirtualHost>
";
const MARIADB_TEMPLATE: &str = include_str!("../templates/my.ini");
const POSTGRES_TEMPLATE: &str = include_str!("../templates/postgresql.conf");
const WELCOME_PAGE: &str = "<!doctype html><meta charset=\"utf-8\"><title>Javal Env</title>\
<h1>Javal Env is running</h1><p>{server} is serving this page. Add a site to get started.</p>\n";

fn catalog(paths: &Paths) -> Result<Catalog> {
    crate::modules::catalog(paths)
}

pub(crate) fn enabled(paths: &Paths) -> Result<Vec<String>> {
    Config::load(&paths.config_file())
        .map(|c| c.enabled_modules())
        .map_err(|e| InstallError::Invalid(e.to_string()))
}

/// Folder for a service's generated config, pid files and temp files.
pub fn state_dir(paths: &Paths, service: &str) -> PathBuf {
    paths.data_dir().join("services").join(service)
}

/// Take over services an earlier daemon left running (databases), so a
/// daemon restart does not stop them or start a second copy. Returns the
/// names taken over.
pub async fn adopt_running(paths: &Paths, sup: &Supervisor) -> Vec<String> {
    let Ok(catalog) = catalog(paths) else {
        return Vec::new();
    };
    let mut adopted = Vec::new();
    for m in catalog.all() {
        for t in &m.services {
            if !t.outlive {
                continue;
            }
            let path = run_record_path(paths, m, &t.name);
            let Some(mut record) = crate::supervisor::live_record(&path) else {
                continue;
            };
            record.spec.after_stop =
                crate::plugin_code::after_stop(paths, m, t, record.spec.version_dir.as_deref());
            match sup.adopt(record).await {
                Ok(_) => adopted.push(t.name.clone()),
                Err(e) => tracing::warn!(service = %t.name, error = %e, "cannot take over"),
            }
        }
    }
    adopted
}

/// Where a service that outlives the daemon keeps its run record.
/// A plugin's code can write to the service's own folder, and a forged
/// record would make the daemon run anything.
pub fn run_record_path(paths: &Paths, m: &Manifest, service: &str) -> PathBuf {
    if m.is_plugin() {
        paths.records_dir().join(format!("{service}.json"))
    } else {
        state_dir(paths, service).join("run.json")
    }
}

pub fn log_path(paths: &Paths, service: &str) -> PathBuf {
    paths.logs_dir().join(format!("{service}.log"))
}

pub(crate) fn highest_version(paths: &Paths, tool: &str) -> Result<Option<String>> {
    let versions = installed_versions(&paths.versions_dir(), tool)
        .map_err(|e| InstallError::Failed(format!("reading versions of {tool}: {e}")))?;
    Ok(versions
        .iter()
        .filter_map(|v| Version::parse(v))
        .max()
        .map(|v| v.to_string()))
}

/// The major version recorded in an existing PostgreSQL data folder.
fn data_major(t: &ServiceTemplate, state: &Path) -> Option<String> {
    if t.config.as_deref() != Some("postgresql") {
        return None;
    }
    let text = fs::read_to_string(state.join("data").join("PG_VERSION")).ok()?;
    let major = text.trim();
    (!major.is_empty() && major.bytes().all(|b| b.is_ascii_digit())).then(|| major.to_owned())
}

/// Highest installed version of `tool` whose first part is `major`.
fn version_with_major(paths: &Paths, tool: &str, major: &str) -> Result<Option<String>> {
    let versions = installed_versions(&paths.versions_dir(), tool)
        .map_err(|e| InstallError::Failed(format!("reading versions of {tool}: {e}")))?;
    Ok(versions
        .iter()
        .filter_map(|v| Version::parse(v))
        .filter(|v| v.to_string().split('.').next() == Some(major))
        .max()
        .map(|v| v.to_string()))
}

fn lookup<'a>(catalog: &'a Catalog, name: &str) -> Result<(&'a Manifest, &'a ServiceTemplate)> {
    catalog
        .service(name)
        .ok_or_else(|| InstallError::NotFound(format!("unknown service `{name}`")))
}

async fn info(
    paths: &Paths,
    sup: &Supervisor,
    m: &Manifest,
    t: &ServiceTemplate,
    enabled: &[String],
    demand: &std::collections::HashMap<String, javal_env_core::rpc::OnDemandInfo>,
) -> Result<ServiceInfo> {
    let status = sup.status(&t.name).await;
    let on_demand = demand.get(&t.name).cloned();
    // Stopped, but the next request starts it.
    let label = match (&status, &on_demand) {
        (Status::Stopped, Some(d)) if d.active => "sleeping",
        _ => status.label(),
    };
    // Report the version that runs, not just the newest one installed.
    let active = sup.active_spec(&t.name).await;
    // Ports it really listens on (Nginx drops 443 when it is taken).
    let ports = active
        .as_ref()
        .map_or_else(|| t.ports.clone(), |s| s.ports.clone());
    let running = active
        .and_then(|s| s.version_dir)
        .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()));
    let (pid, since, message) = match &status {
        Status::Running { pid, since } => (Some(*pid), Some(*since), None),
        Status::Failed { message } => (None, None, Some(message.clone())),
        _ => (None, None, None),
    };
    Ok(ServiceInfo {
        name: t.name.clone(),
        module: m.id.clone(),
        module_enabled: enabled.contains(&m.id),
        status: label.to_owned(),
        pid,
        since,
        version: match running {
            Some(v) => Some(v),
            None => highest_version(paths, &m.tool)?,
        },
        ports,
        message,
        log: log_path(paths, &t.name).display().to_string(),
        on_demand,
        on_demand_capable: crate::ondemand::capable(t),
    })
}

/// Every service of every module, sorted by name.
pub async fn list(paths: &Paths, sup: &Supervisor) -> Result<Vec<ServiceInfo>> {
    let catalog = catalog(paths)?;
    let enabled = enabled(paths)?;
    let demand = crate::ondemand::infos(paths);
    let mut out = Vec::new();
    for m in catalog.all() {
        for t in &m.services {
            out.push(info(paths, sup, m, t, &enabled, &demand).await?);
        }
    }
    for pool in visible_pools(paths, sup).await? {
        out.push(pool_info(paths, sup, &pool, &enabled).await);
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Pools that sites need plus any that run anyway (started by hand).
async fn visible_pools(paths: &Paths, sup: &Supervisor) -> Result<Vec<Pool>> {
    // A broken site file must not hide every other service.
    let mut pools = sites::needed_pools(paths, &sites::all_servers()).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "cannot read sites; listing running PHP pools only");
        Vec::new()
    });
    for name in sup.names().await {
        if let Some(pool) = pool_of_worker(&name)
            && !pools.iter().any(|p| p.name == pool)
            && let Some(spec) = sup.active_spec(&name).await
        {
            pools.push(running_pool(pool, &spec, sup).await);
        }
    }
    Ok(pools)
}

/// Rebuild a pool's description from the workers that run.
async fn running_pool(pool: &str, first: &ServiceSpec, sup: &Supervisor) -> Pool {
    let mut ports = Vec::new();
    for name in sup.names().await {
        if pool_of_worker(&name) == Some(pool)
            && let Some(spec) = sup.active_spec(&name).await
        {
            ports.extend(spec.ports);
        }
    }
    ports.sort_unstable();
    let version_dir = first.version_dir.clone().unwrap_or_default();
    Pool {
        name: pool.to_owned(),
        version: version_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        version_dir,
        ports,
    }
}

/// Worker names of `pool` that the supervisor knows (running or not).
pub async fn pool_workers(sup: &Supervisor, pool: &str) -> Vec<String> {
    let mut names: Vec<String> = sup
        .names()
        .await
        .into_iter()
        .filter(|n| pool_of_worker(n) == Some(pool))
        .collect();
    names.sort();
    names
}

/// One entry for a whole pool: running when every worker runs, failed when
/// any failed.
async fn pool_info(
    paths: &Paths,
    sup: &Supervisor,
    pool: &Pool,
    enabled: &[String],
) -> ServiceInfo {
    let mut statuses = Vec::new();
    for name in pool_workers(sup, &pool.name).await {
        statuses.push(sup.status(&name).await);
    }
    let failed = statuses.iter().find_map(|s| match s {
        Status::Failed { message } => Some(message.clone()),
        _ => None,
    });
    let running: Vec<(u32, u64)> = statuses
        .iter()
        .filter_map(|s| match s {
            Status::Running { pid, since } => Some((*pid, *since)),
            _ => None,
        })
        .collect();
    let status = if failed.is_some() {
        "failed"
    } else if statuses.is_empty() || statuses.iter().all(|s| matches!(s, Status::Stopped)) {
        "stopped"
    } else if running.len() >= pool.ports.len() {
        "running"
    } else if statuses.iter().any(|s| matches!(s, Status::Stopping)) {
        "stopping"
    } else {
        "restarting"
    };
    // Status of the PHP module itself decides `module_enabled`.
    let php_id = Catalog::builtin()
        .ok()
        .and_then(|c| c.for_tool("php").map(|m| m.id.clone()))
        .unwrap_or_default();
    ServiceInfo {
        name: pool.name.clone(),
        module_enabled: enabled.contains(&php_id),
        module: php_id,
        status: status.to_owned(),
        pid: running.first().map(|r| r.0),
        since: running.first().map(|r| r.1),
        version: Some(pool.version.clone()),
        ports: pool.ports.clone(),
        message: failed,
        log: log_path(paths, &pool.name).display().to_string(),
        on_demand: None,
        on_demand_capable: false,
    }
}

/// Whether `name` is a PHP pool rather than a manifest service.
pub fn is_pool(name: &str) -> bool {
    name.starts_with(POOL_PREFIX)
}

/// Current state of one service.
pub async fn get(paths: &Paths, sup: &Supervisor, name: &str) -> Result<ServiceInfo> {
    if is_pool(name) {
        let pool = match visible_pools(paths, sup)
            .await?
            .into_iter()
            .find(|p| p.name == name)
        {
            Some(p) => p,
            None => sites::pool_by_name(paths, name)?,
        };
        return Ok(pool_info(paths, sup, &pool, &enabled(paths)?).await);
    }
    let catalog = catalog(paths)?;
    let (m, t) = lookup(&catalog, name)?;
    info(
        paths,
        sup,
        m,
        t,
        &enabled(paths)?,
        &crate::ondemand::infos(paths),
    )
    .await
}

/// The version a service runs: the newest installed, or for a PostgreSQL
/// data folder the major that made it.
pub(crate) fn service_version(paths: &Paths, m: &Manifest, t: &ServiceTemplate) -> Result<String> {
    let state = state_dir(paths, &t.name);
    let version = match data_major(t, &state) {
        // A PostgreSQL data folder only works with the major that made it.
        Some(major) => version_with_major(paths, &m.tool, &major)?.ok_or_else(|| {
            InstallError::NotFound(format!(
                "the {} data folder {} was created by {} {major}, which is not installed; \
                 install it with `jve install {} {major}` (newer majors need a data upgrade)",
                m.name,
                state.join("data").display(),
                m.name,
                m.tool
            ))
        })?,
        None => highest_version(paths, &m.tool)?.ok_or_else(|| {
            InstallError::NotFound(format!(
                "no version of {} is installed; try `jve install {}`",
                m.name, m.tool
            ))
        })?,
    };
    Ok(version)
}

/// Build the spec for `name`: checks the module is on, a version is
/// installed and its binary exists, and writes the service's config.
pub fn prepare(paths: &Paths, name: &str) -> Result<ServiceSpec> {
    prepare_with_notes(paths, name).map(|(spec, _)| spec)
}

/// [`prepare`], plus problems that do not stop the service (Nginx without
/// HTTPS because port 443 is taken, for example).
/// Fail fast, without touching anything, when `name` cannot start: unknown,
/// module off, or the installed version lacks its program. Lets callers
/// check before they take shared resources such as ports 80/443.
pub fn check_startable(paths: &Paths, name: &str) -> Result<()> {
    let catalog = catalog(paths)?;
    let (m, t) = lookup(&catalog, name)?;
    if !enabled(paths)?.contains(&m.id) {
        return Err(InstallError::Disabled(format!(
            "module {} is off; turn it on with `jve enable {}`",
            m.name,
            m.short_name()
        )));
    }
    let version = service_version(paths, m, t)?;
    let version_dir = paths.versions_dir().join(&m.tool).join(&version);
    if find_program(&version_dir, &t.binary, t.launcher).is_none() {
        return Err(InstallError::NotFound(format!(
            "{} {version} has no `{}` {}",
            m.name,
            t.binary,
            launcher_noun(t.launcher)
        )));
    }
    Ok(())
}

pub fn prepare_with_notes(paths: &Paths, name: &str) -> Result<(ServiceSpec, Vec<String>)> {
    let catalog = catalog(paths)?;
    let (m, t) = lookup(&catalog, name)?;
    if !enabled(paths)?.contains(&m.id) {
        return Err(InstallError::Disabled(format!(
            "module {} is off; turn it on with `jve enable {}`",
            m.name,
            m.short_name()
        )));
    }
    let state = state_dir(paths, &t.name);
    let version = service_version(paths, m, t)?;
    let version_dir = paths.versions_dir().join(&m.tool).join(&version);
    let program = find_program(&version_dir, &t.binary, t.launcher).ok_or_else(|| {
        InstallError::NotFound(format!(
            "{} {version} has no `{}` {}",
            m.name,
            t.binary,
            launcher_noun(t.launcher)
        ))
    })?;
    // Resolved before any first-start setup, so a broken install fails fast.
    let stop_program = match &t.stop_binary {
        Some(b) => find_executable(&version_dir, b).ok_or_else(|| {
            InstallError::NotFound(format!("{} {version} has no `{b}` executable", m.name))
        })?,
        None => program.clone(),
    };
    let logs = paths.logs_dir();
    for dir in [state.join("logs"), state.join("temp"), logs.clone()] {
        fs::create_dir_all(&dir)
            .map_err(|e| InstallError::Failed(format!("creating {}: {e}", dir.display())))?;
    }
    let mut ports = t.ports.clone();
    let notes = match &t.config {
        Some(config) => render_config(paths, t, config, &version_dir, &state, &logs, &mut ports)?,
        None => Vec::new(),
    };
    render_files(paths, m, t, &version_dir, &state, &logs)?;
    let env = service_env(t, &version_dir, &state, &logs);
    run_init_steps(m, t, &version_dir, &state, &logs, &env)?;
    let expand = |args: &[String]| -> Vec<String> {
        args.iter()
            .map(|a| expand_arg(a, &version_dir, &state, &logs))
            .collect()
    };
    let args = expand(&t.args);
    check_script_args(&t.name, t.launcher, &args)?;
    let stop = t.stop_args.as_ref().map(|a| (stop_program, expand(a)));
    if t.stop_binary.is_none()
        && let Some((_, a)) = &stop
    {
        check_script_args(&t.name, t.launcher, a)?;
    }
    let after_stop = crate::plugin_code::after_stop(paths, m, t, Some(&version_dir));
    let spec = ServiceSpec {
        name: t.name.clone(),
        args,
        stop,
        program,
        env,
        cwd: state,
        idle_ports: t.range_ports.clone(),
        ports,
        log: log_path(paths, &t.name),
        version_dir: Some(version_dir),
        stop_event: t.stop_event.clone(),
        stop_timeout: t.stop_timeout_secs.map(std::time::Duration::from_secs),
        outlive: (t.outlive && crate::process::OUTLIVE_SUPPORTED)
            .then(|| run_record_path(paths, m, &t.name)),
        after_stop,
    };
    Ok((spec, notes))
}

/// Write a plugin's config files: the templates it ships
/// (`[[services.files]]`), with settings and path placeholders filled in, and
/// the ones its code makes. Destinations stay in the state folder: templates'
/// were checked when the manifest was loaded, the code's just now.
fn render_files(
    paths: &Paths,
    m: &Manifest,
    t: &ServiceTemplate,
    version_dir: &Path,
    state: &Path,
    logs: &Path,
) -> Result<()> {
    let Origin::Plugin { dir, .. } = &m.origin else {
        if t.files.is_empty() {
            return Ok(());
        }
        return Err(InstallError::Failed(format!(
            "{} lists template files but is not a plugin",
            m.name
        )));
    };
    let mut files = Vec::new();
    for f in &t.files {
        let src = dir.join(&f.template);
        let text = fs::read_to_string(&src)
            .map_err(|e| InstallError::Failed(format!("reading {}: {e}", src.display())))?;
        // Settings may have put anything into the text: check it again.
        let text = javal_env_core::plugin::check_rendered(&f.template, &text, m)?;
        files.push((f.dest.clone(), text));
    }
    let generated = crate::plugin_code::render(paths, dir, m, t, &log_path(paths, &t.name))?;
    let folder = StateFolder::open(state)?;
    remove_old_generated(
        &folder,
        &generated_record_path(paths, &t.name),
        t,
        &generated,
    )?;
    files.extend(generated.into_iter().map(|g| (g.dest, g.text)));
    for (dest, text) in files {
        let text = expand_arg(&text, version_dir, state, logs);
        folder
            .create(&dest)?
            .write_all(text.as_bytes())
            .map_err(|e| InstallError::Failed(format!("writing {dest}: {e}")))?;
    }
    Ok(())
}

/// Where the paths the plugin's code made last time are kept, one per line.
pub fn generated_record_path(paths: &Paths, service: &str) -> PathBuf {
    paths.records_dir().join(format!("{service}.files"))
}

/// A service's state folder as the daemon writes to it: nothing here follows
/// a link out of the folder. Plugin code can make links in it, at any moment,
/// and the daemon is not in the sandbox.
struct StateFolder {
    dir: cap_std::fs::Dir,
}

impl StateFolder {
    fn open(state: &Path) -> Result<Self> {
        let dir = cap_std::fs::Dir::open_ambient_dir(state, cap_std::ambient_authority())
            .map_err(|e| InstallError::Failed(format!("opening {}: {e}", state.display())))?;
        Ok(Self { dir })
    }

    /// Create or empty the file `{state}/a/b`, with the folders it is in.
    fn create(&self, dest: &str) -> Result<fs::File> {
        let path = state_path(Path::new(""), dest);
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
        parent
            .map_or(Ok(()), |p| self.dir.create_dir_all(p))
            .and_then(|()| self.dir.create(&path))
            .map(cap_std::fs::File::into_std)
            .map_err(|e| InstallError::Failed(format!("writing {dest}: {e}")))
    }

    /// Delete the file `{state}/a/b` if it is there, and the folders that
    /// held it if they are empty now, so that a file may take the name of
    /// one. The folder's own `logs` and `temp` stay.
    fn remove(&self, dest: &str) -> Result<()> {
        let path = state_path(Path::new(""), dest);
        match self.dir.remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(InstallError::Failed(format!(
                    "deleting the old {dest}: {e}"
                )));
            }
            _ => {}
        }
        let parents = path.ancestors().skip(1);
        for dir in parents.take_while(|d| !d.as_os_str().is_empty()) {
            let own = javal_env_core::plugin::STATE_FOLDERS
                .iter()
                .any(|f| state_path(Path::new(""), f) == dir);
            // Fails when something is left in it.
            if own || self.dir.remove_dir(dir).is_err() {
                break;
            }
        }
        Ok(())
    }
}

/// Delete files the plugin's code made for an earlier start and no longer
/// makes, so a config folder read with a wildcard holds no leftovers, and
/// record the ones it makes now.
fn remove_old_generated(
    folder: &StateFolder,
    record: &Path,
    t: &ServiceTemplate,
    now: &[crate::plugin_code::Generated],
) -> Result<()> {
    let old = match fs::read_to_string(record) {
        Ok(text) => text,
        Err(_) if now.is_empty() => return Ok(()),
        Err(_) => String::new(),
    };
    for path in old.lines() {
        // Checked again: only paths the code could have written, and never a
        // file that a template writes now.
        let gone = !now.iter().any(|g| g.dest.eq_ignore_ascii_case(path));
        if gone && javal_env_core::plugin::check_generated(t, path, "").is_ok() {
            folder.remove(path)?;
        }
    }
    let list: String = now.iter().map(|g| format!("{}\n", g.dest)).collect();
    if let Some(dir) = record.parent() {
        fs::create_dir_all(dir)
            .map_err(|e| InstallError::Failed(format!("creating {}: {e}", dir.display())))?;
    }
    fs::write(record, list)
        .map_err(|e| InstallError::Failed(format!("writing {}: {e}", record.display())))
}

/// `{state}/a/b` as a path under `state`.
fn state_path(state: &Path, p: &str) -> PathBuf {
    let rest = p.strip_prefix("{state}/").unwrap_or(p);
    rest.split('/')
        .fold(state.to_path_buf(), |acc, part| acc.join(part))
}

fn launcher_noun(l: Launcher) -> &'static str {
    match l {
        Launcher::Exe => "executable",
        Launcher::Script => "script",
    }
}

/// The manifest's `env`, with path placeholders filled in.
pub(crate) fn service_env(
    t: &ServiceTemplate,
    version_dir: &Path,
    state: &Path,
    logs: &Path,
) -> Vec<(String, String)> {
    t.env
        .iter()
        .map(|(k, v)| (k.clone(), expand_arg(v, version_dir, state, logs)))
        .collect()
}

/// Refuse arguments that a script launcher cannot pass on safely once paths
/// are filled in (a data folder under a user name with `&` in it, say).
pub(crate) fn check_script_args(name: &str, launcher: Launcher, args: &[String]) -> Result<()> {
    if launcher != Launcher::Script {
        return Ok(());
    }
    match args.iter().find(|a| !is_script_safe_arg(a)) {
        Some(a) => Err(InstallError::Failed(format!(
            "{name}: argument `{a}` holds characters that cannot be passed to a script \
             safely (% ! \" ^ & | < > ( ) or control characters); move the data folder \
             to a plainer path"
        ))),
        None => Ok(()),
    }
}

/// Run the setup steps (`[[services.init]]`) whose `creates` path is still
/// missing. Each step's output goes to `<state>/logs/init.log`.
fn run_init_steps(
    m: &Manifest,
    t: &ServiceTemplate,
    version_dir: &Path,
    state: &Path,
    logs: &Path,
    env: &[(String, String)],
) -> Result<()> {
    for (i, step) in t.init.iter().enumerate() {
        let creates = state_path(state, &step.creates);
        if creates.exists() {
            continue;
        }
        let program = find_program(version_dir, &step.binary, step.launcher).ok_or_else(|| {
            InstallError::NotFound(format!(
                "{} has no `{}` {} for its setup",
                version_dir.display(),
                step.binary,
                launcher_noun(step.launcher)
            ))
        })?;
        let args: Vec<String> = step
            .args
            .iter()
            .map(|a| expand_arg(a, version_dir, state, logs))
            .collect();
        check_script_args(&t.name, step.launcher, &args)?;
        let secs = step
            .timeout_secs
            .unwrap_or(javal_env_core::module::INIT_DEFAULT_TIMEOUT_SECS);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
        let log = state.join("logs").join("init.log");
        let folder = StateFolder::open(state)?;
        let out = folder.create("{state}/logs/init.log")?;
        run_bounded_for(
            &program,
            &args,
            env,
            state,
            (&log, out),
            None,
            deadline,
            secs,
        )
        .map_err(|e| {
            InstallError::Failed(format!(
                "{} setup step {} failed: {} (see {})",
                m.name,
                i + 1,
                e.0,
                log.display()
            ))
        })?;
        if !creates.exists() {
            folder.create(&step.creates)?;
        }
    }
    Ok(())
}

/// Port Nginx serves HTTPS on; optional, unlike 80.
pub const HTTPS_PORT: u16 = 443;

/// Added to `nginx.conf` behind the front proxy. Requests that reached the
/// proxy over HTTPS arrive on the second internal port; PHP learns HTTPS
/// and the port from that, and redirects keep the browser's host.
const NGINX_PROXIED: &str = "\
    # Behind the Javal Env front proxy, which ends TLS on 80/443. Requests
    # that came over HTTPS arrive on port {https_backend}.
    absolute_redirect off;
    map $server_port $javal_env_https {
        {https_backend}  on;
        default  \"\";
    }
    map $server_port $javal_env_port {
        {https_backend}  443;
        default  80;
    }
    map $server_port $javal_env_scheme {
        {https_backend}  https;
        default  http;
    }
    server {
        listen       127.0.0.1:{https_backend} default_server;
        server_name  localhost;
        root         \"{state}/html\";
        index        index.html;
    }
";
/// How sites are served now (the `front_proxy` setting).
pub fn site_layout(paths: &Paths) -> Result<Layout> {
    Config::load(&paths.config_file())
        .map(|c| c.site_layout())
        .map_err(|e| InstallError::Invalid(e.to_string()))
}

/// False only when another program holds the port; other bind errors
/// (no permission for low ports on Unix) are left to the supervisor's check.
fn port_free(port: u16) -> bool {
    !matches!(
        std::net::TcpListener::bind(("127.0.0.1", port)),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse
    )
}

/// Write the built-in config `name` for a service. May drop optional
/// `ports` it cannot serve; returns problems that do not stop the service.
fn render_config(
    paths: &Paths,
    t: &ServiceTemplate,
    name: &str,
    version_dir: &Path,
    state: &Path,
    logs: &Path,
    ports: &mut Vec<u16>,
) -> Result<Vec<String>> {
    let write = |path: PathBuf, text: String| -> Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)
                .map_err(|e| InstallError::Failed(format!("creating {}: {e}", dir.display())))?;
        }
        fs::write(&path, text)
            .map_err(|e| InstallError::Failed(format!("writing {}: {e}", path.display())))
    };
    match name {
        "nginx" => {
            for sub in ["client_body", "proxy", "fastcgi", "uwsgi", "scgi"] {
                let d = state.join("temp").join(sub);
                fs::create_dir_all(&d)
                    .map_err(|e| InstallError::Failed(format!("creating {}: {e}", d.display())))?;
            }
            let layout = site_layout(paths)?;
            let http_port = match layout {
                Layout::Direct => site::server_ports("nginx").0,
                // Behind the front proxy: plain HTTP on the internal port.
                Layout::Proxied => {
                    let (http, https) = site::backend_ports("nginx");
                    *ports = vec![http, https];
                    http
                }
            };
            // Something else on 443 (IIS, another stack) costs HTTPS only.
            let mut notes = Vec::new();
            let mut https = ports.contains(&HTTPS_PORT);
            if https && !port_free(HTTPS_PORT) {
                notes.push(format!(
                    "port {HTTPS_PORT} is in use by another program, so sites are served over \
                     HTTP only"
                ));
                https = false;
            }
            // render_sites turns HTTPS off when certificates fail.
            let rendered = sites::render_sites(paths, "nginx", state, version_dir, layout, https)?;
            https = rendered.https;
            notes.extend(rendered.warnings);
            if !https {
                ports.retain(|p| *p != HTTPS_PORT);
            }
            rotate(&logs.join("nginx-access.log"));
            let default_https = if https {
                let (crt, key) = crate::tls::default_cert_files(paths);
                let slash = |p: &Path| javal_env_core::site::slashes(&p.to_string_lossy());
                NGINX_HTTPS_DEFAULT
                    .replace("{cert}", &slash(&crt))
                    .replace("{key}", &slash(&key))
            } else {
                String::new()
            };
            let proxied = if layout == Layout::Proxied {
                NGINX_PROXIED.replace(
                    "{https_backend}",
                    &site::backend_ports("nginx").1.to_string(),
                )
            } else {
                String::new()
            };
            let text = expand_arg(
                &NGINX_TEMPLATE
                    .replace("{https_default}", &default_https)
                    .replace("{proxied}", &proxied),
                version_dir,
                state,
                logs,
            )
            .replace("{http_port}", &http_port.to_string());
            write(state.join("conf").join("nginx.conf"), text)?;
            let index = state.join("html").join("index.html");
            if !index.exists() {
                write(index, WELCOME_PAGE.replace("{server}", "Nginx"))?;
            }
            Ok(notes)
        }
        "apache" => {
            let layout = site_layout(paths)?;
            let ((http_port, https_port), https_name) = match layout {
                Layout::Direct => (site::server_ports("apache"), "localhost"),
                Layout::Proxied => {
                    let (http, https) = site::backend_ports("apache");
                    *ports = vec![http, https];
                    ((http, https), "https://localhost:443")
                }
            };
            let mut notes = Vec::new();
            let mut https = ports.contains(&https_port);
            if https && layout == Layout::Direct && !port_free(https_port) {
                notes.push(format!(
                    "port {https_port} is in use by another program, so Apache sites are served \
                     over HTTP only"
                ));
                https = false;
            }
            let rendered = sites::render_sites(paths, "apache", state, version_dir, layout, https)?;
            https = rendered.https;
            notes.extend(rendered.warnings);
            if !https {
                ports.retain(|p| *p != https_port);
            }
            for log in ["apache-access.log", "apache-error.log"] {
                rotate(&logs.join(log));
            }
            let https_block = if https {
                let (crt, key) = crate::tls::default_cert_files(paths);
                let slash = |p: &Path| javal_env_core::site::slashes(&p.to_string_lossy());
                APACHE_HTTPS
                    .replace("{cert}", &slash(&crt))
                    .replace("{key}", &slash(&key))
                    .replace("{https_name}", https_name)
            } else {
                String::new()
            };
            // Run as root (containers, CI), Apache hands requests to
            // workers under `User`; give it one that exists.
            let user = if crate::process::is_root() {
                "User #65534\nGroup #65534\n"
            } else {
                ""
            };
            let text = expand_arg(
                &APACHE_TEMPLATE
                    .replace("{https}", &https_block)
                    .replace("{user}", user),
                version_dir,
                state,
                logs,
            )
            .replace("{http_port}", &http_port.to_string())
            .replace("{https_port}", &https_port.to_string());
            write(state.join("conf").join("httpd.conf"), text)?;
            let index = state.join("html").join("index.html");
            if !index.exists() {
                write(index, WELCOME_PAGE.replace("{server}", "Apache"))?;
            }
            Ok(notes)
        }
        "mariadb" => {
            let port = t.ports.first().copied().unwrap_or(3307);
            let text = expand_arg(MARIADB_TEMPLATE, version_dir, state, logs)
                .replace("{port}", &port.to_string())
                .replace("{platform}", &db_platform::my_ini_lines(state));
            write(state.join("my.ini"), text)?;
            let custom = state.join("conf.d").join("custom.cnf");
            if !custom.exists() {
                write(
                    custom,
                    "# Your MariaDB settings. Javal Env never overwrites this file.\n\
                     [mysqld]\n# max_connections = 300\n"
                        .to_owned(),
                )?;
            }
            if !state.join("data").is_dir() {
                init_mariadb(version_dir, state, logs, port)?;
            }
            Ok(Vec::new())
        }
        "postgresql" => {
            let text = expand_arg(POSTGRES_TEMPLATE, version_dir, state, logs);
            write(state.join("postgresql.conf"), text)?;
            let custom = state.join("conf.d").join("custom.conf");
            if !custom.exists() {
                write(
                    custom,
                    "# Your PostgreSQL settings. Javal Env never overwrites this file.\n\
                     # max_connections = 200\n"
                        .to_owned(),
                )?;
            }
            let data = state.join("data");
            if !data.exists() {
                init_postgres(version_dir, state, logs)?;
            } else if !data.join("PG_VERSION").exists() {
                // Never delete or re-create a folder that may hold someone's data.
                return Err(InstallError::Failed(format!(
                    "{} is not a PostgreSQL data folder (it has no PG_VERSION); move it \
                     away to let Javal Env create a new one",
                    data.display()
                )));
            }
            Ok(Vec::new())
        }
        other => Err(InstallError::Failed(format!(
            "no built-in config named `{other}`"
        ))),
    }
}

/// Longest a first-start database setup (`mariadb-install-db`, `initdb`)
/// may run.
const INIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// Create the MariaDB data folder with `mariadb-install-db`, then give
/// `root` its password (chosen beforehand or generated, saved by
/// [`crate::dbauth`]) by running
/// `mariadbd --bootstrap` on the new folder. The server only listens on
/// 127.0.0.1.
fn init_mariadb(version_dir: &Path, state: &Path, logs: &Path, port: u16) -> Result<()> {
    let tool = ["mariadb-install-db", "mysql_install_db"]
        .iter()
        .find_map(|name| {
            find_executable(version_dir, name)
                .or_else(|| find_executable(&version_dir.join("scripts"), name))
        })
        .ok_or_else(|| {
            InstallError::NotFound(format!(
                "{} has no mariadb-install-db, so the data folder cannot be created",
                version_dir.display()
            ))
        })?;
    let server = ["mariadbd", "mysqld"]
        .iter()
        .find_map(|name| {
            find_executable(version_dir, name)
                .or_else(|| find_executable(&version_dir.join("sbin"), name))
        })
        .ok_or_else(|| {
            InstallError::NotFound(format!(
                "{} has no mariadbd, so the root password cannot be set",
                version_dir.display()
            ))
        })?;
    let tmp = state.join("data.tmp");
    let args = db_platform::install_args(version_dir, &tmp, port);
    let log = logs.join("mariadb-install.log");
    let boot_log = logs.join("mariadb-bootstrap.log");
    crate::dbauth::forget(state);
    init_data(&tool, &args, state, &log, "MariaDB", |tmp, deadline| {
        let password = crate::dbauth::for_new_data(state)?;
        let args = db_platform::bootstrap_args(version_dir, tmp);
        let sql = crate::dbauth::mariadb_bootstrap_sql(&password);
        run_bounded(
            &server,
            &args,
            state,
            &boot_log,
            Some(sql.as_bytes()),
            deadline,
        )
        .map_err(|reason| {
            InstallError::Failed(format!(
                "setting the MariaDB root password failed ({reason}); see {}",
                boot_log.display()
            ))
        })?;
        crate::dbauth::store(state, &password)?;
        crate::dbauth::clear_pending(state, &password);
        Ok(())
    })
}

/// Create the PostgreSQL data folder with `initdb`: superuser `postgres`
/// with its password (chosen beforehand or generated, saved by
/// [`crate::dbauth`]) and
/// `scram-sha-256` authentication, UTF-8, and the C locale so the result
/// does not depend on the machine's language.
fn init_postgres(version_dir: &Path, state: &Path, logs: &Path) -> Result<()> {
    let tool = find_executable(version_dir, "initdb").ok_or_else(|| {
        InstallError::NotFound(format!(
            "{} has no initdb, so the data folder cannot be created",
            version_dir.display()
        ))
    })?;
    let tmp = state.join("data.tmp");
    // initdb reads the password from a file, never from the command line.
    crate::dbauth::forget(state);
    let password = crate::dbauth::for_new_data(state)?;
    let pwfile = state.join(".initdb-password");
    crate::tls::write_atomic(&pwfile, format!("{password}\n").as_bytes(), true)?;
    let args = vec![
        "-D".to_owned(),
        tmp.to_string_lossy().into_owned(),
        "-U".to_owned(),
        "postgres".to_owned(),
        format!("--pwfile={}", pwfile.display()),
        "--auth=scram-sha-256".to_owned(),
        "--encoding=UTF8".to_owned(),
        "--no-locale".to_owned(),
    ];
    let r = init_data(
        &tool,
        &args,
        state,
        &logs.join("postgresql-init.log"),
        "PostgreSQL",
        |_, _| {
            crate::dbauth::store(state, &password)?;
            crate::dbauth::clear_pending(state, &password);
            Ok(())
        },
    );
    let _ = fs::remove_file(&pwfile);
    r
}

/// Run a database's setup tool into `<state>/data.tmp`, then `finish` on
/// that folder, and rename it to `data` only when both succeed, so a failed
/// first start never leaves a half-made database behind. The tool's output
/// goes to `log`. Both steps share one [`INIT_TIMEOUT`]; `finish` gets the
/// deadline.
fn init_data(
    tool: &Path,
    args: &[String],
    state: &Path,
    log: &Path,
    what: &str,
    finish: impl FnOnce(&Path, std::time::Instant) -> Result<()>,
) -> Result<()> {
    let tmp = state.join("data.tmp");
    let _ = fs::remove_dir_all(&tmp);
    let deadline = std::time::Instant::now() + INIT_TIMEOUT;
    if let Err(reason) = run_bounded(tool, args, state, log, None, deadline) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(InstallError::Failed(format!(
            "creating the {what} data folder failed ({reason}); see {}",
            log.display()
        )));
    }
    if let Err(e) = finish(&tmp, deadline) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, state.join("data"))
        .map_err(|e| InstallError::Failed(format!("moving {} into place: {e}", tmp.display())))
}

/// Why a [`run_bounded`] step failed: the deadline, or the log's last lines.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct StepFailed(String);

/// Run `tool` with output to `log` (replaced), `stdin` fed from `input`,
/// until `deadline` at most.
fn run_bounded(
    tool: &Path,
    args: &[String],
    cwd: &Path,
    log: &Path,
    input: Option<&[u8]>,
    deadline: std::time::Instant,
) -> std::result::Result<(), StepFailed> {
    let out = fs::File::create(log)
        .map_err(|e| StepFailed(format!("creating {}: {e}", log.display())))?;
    run_bounded_for(
        tool,
        args,
        &[],
        cwd,
        (log, out),
        input,
        deadline,
        INIT_TIMEOUT.as_secs(),
    )
}

/// [`run_bounded`] with the limit named in its timeout message.
#[allow(clippy::too_many_arguments)]
fn run_bounded_for(
    tool: &Path,
    args: &[String],
    env: &[(String, String)],
    cwd: &Path,
    (log, out): (&Path, fs::File),
    input: Option<&[u8]>,
    deadline: std::time::Instant,
    limit_secs: u64,
) -> std::result::Result<(), StepFailed> {
    let err = out
        .try_clone()
        .map_err(|e| StepFailed(format!("opening {}: {e}", log.display())))?;
    let mut cmd = std::process::Command::new(tool);
    cmd.args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .current_dir(cwd)
        .stdin(if input.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(out)
        .stderr(err);
    db_platform::hide_window(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| StepFailed(format!("running {}: {e}", tool.display())))?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        // Small input; closing stdin tells the tool it has everything.
        let _ = stdin.write_all(input);
    }
    // Bounded wait: this runs while the daemon holds its change lock.
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    match status {
        Some(s) if s.success() => Ok(()),
        None => Err(StepFailed(format!(
            "setup did not finish within {limit_secs} s"
        ))),
        Some(_) => {
            let text = fs::read_to_string(log).unwrap_or_default();
            let last: Vec<&str> = text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .rev()
                .take(2)
                .collect();
            Err(StepFailed(
                last.into_iter().rev().collect::<Vec<_>>().join(" / "),
            ))
        }
    }
}

/// Platform parts of running MariaDB.
#[cfg(windows)]
mod db_platform {
    use std::path::Path;

    /// `mariadb-install-db.exe` takes the data folder and port; the root
    /// password is set afterwards by `--bootstrap`.
    pub fn install_args(_version_dir: &Path, data: &Path, port: u16) -> Vec<String> {
        vec![
            format!("--datadir={}", data.display()),
            format!("--port={port}"),
        ]
    }

    /// `mariadbd --bootstrap` on a fresh data folder; SQL comes on stdin.
    pub fn bootstrap_args(_version_dir: &Path, data: &Path) -> Vec<String> {
        vec![
            "--no-defaults".to_owned(),
            "--bootstrap".to_owned(),
            format!("--datadir={}", data.display()),
        ]
    }

    pub fn hide_window(cmd: &mut std::process::Command) {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    pub fn my_ini_lines(_state: &Path) -> String {
        String::new()
    }
}

#[cfg(unix)]
mod db_platform {
    use std::path::Path;

    use crate::process::is_root;

    pub fn install_args(version_dir: &Path, data: &Path, _port: u16) -> Vec<String> {
        let mut args = vec![
            "--no-defaults".to_owned(),
            format!("--basedir={}", version_dir.display()),
            format!("--datadir={}", data.display()),
            "--auth-root-authentication-method=normal".to_owned(),
            "--skip-test-db".to_owned(),
        ];
        if is_root() {
            args.push("--user=root".to_owned());
        }
        args
    }

    /// `mariadbd --bootstrap` on a fresh data folder; SQL comes on stdin.
    pub fn bootstrap_args(version_dir: &Path, data: &Path) -> Vec<String> {
        let mut args = vec![
            "--no-defaults".to_owned(),
            "--bootstrap".to_owned(),
            format!("--basedir={}", version_dir.display()),
            format!("--datadir={}", data.display()),
        ];
        if is_root() {
            args.push("--user=root".to_owned());
        }
        args
    }

    pub fn hide_window(_cmd: &mut std::process::Command) {}

    pub fn my_ini_lines(state: &Path) -> String {
        let mut s = format!("socket=\"{}\"\n", state.join("mysqld.sock").display());
        // mariadbd refuses to run as root unless told to (containers, CI).
        if is_root() {
            s.push_str("user=root\n");
        }
        s
    }
}

/// Move a log over 10 MiB to `<name>.1` (services keep their own logs open,
/// so this runs only before a start).
fn rotate(path: &Path) {
    if fs::metadata(path).is_ok_and(|m| m.len() > 10 * 1024 * 1024) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        let _ = fs::rename(path, PathBuf::from(old));
    }
}

/// Ask a running service to reload its config (`reload_args`). Services
/// without reload support are left alone.
/// `pid` is the running main process, for a `reload_event`.
pub async fn reload(spec: &ServiceSpec, paths: &Paths, pid: Option<u32>) -> Result<()> {
    let catalog = catalog(paths)?;
    let (_, t) = lookup(&catalog, &spec.name)?;
    if let Some(check) = &t.check_args {
        run_tool(spec, paths, t.launcher, check, "config check").await?;
    }
    if cfg!(windows)
        && let Some(event) = &t.reload_event
    {
        let pid = pid.ok_or_else(|| {
            InstallError::Failed(format!("{} is not running, so it cannot reload", spec.name))
        })?;
        let name = event.replace("{pid}", &pid.to_string());
        return crate::process::set_named_event(&name).map_err(|e| {
            InstallError::Failed(format!(
                "asking {} to reload (event {name}): {e}",
                spec.name
            ))
        });
    }
    match &t.reload_args {
        Some(args) => run_tool(spec, paths, t.launcher, args, "reload").await,
        None => Ok(()),
    }
}

/// How Nginx tests its config. Not `check_args` in the manifest, which run
/// before every reload: this also binds the ports for a moment.
const NGINX_CHECK: &[&str] = &[
    "-p",
    "{state}/",
    "-c",
    "conf/nginx.conf",
    "-e",
    "logs/error.log",
    "-t",
];

/// Test the config files of a web server, running or not, as far as a start
/// would get with them.
pub async fn check_config(spec: &ServiceSpec, paths: &Paths) -> Result<()> {
    let catalog = catalog(paths)?;
    let (_, t) = lookup(&catalog, &spec.name)?;
    if spec.name == "nginx" {
        let args: Vec<String> = NGINX_CHECK.iter().map(|a| (*a).to_owned()).collect();
        let Err(e) = run_tool(spec, paths, t.launcher, &args, "config check").await else {
            return Ok(());
        };
        let message = e.to_string();
        if only_ports_busy(&message, &spec.ports) {
            return Ok(());
        }
        // Around the error Nginx says that the syntax is ok and the test failed.
        const REFUSED: &str = "nginx refused the new config: ";
        let errors: Vec<_> = message
            .lines()
            .filter(|l| l.contains("[emerg]"))
            .map(|l| l.trim_start_matches(REFUSED))
            .collect();
        return Err(if errors.is_empty() {
            e
        } else {
            InstallError::Failed(format!("{REFUSED}{}", errors.join("\n")))
        });
    }
    match &t.check_args {
        Some(args) => run_tool(spec, paths, t.launcher, args, "config check").await,
        None => Ok(()),
    }
}

/// Whether `nginx -t` failed only because `ports` are taken, by the running
/// Nginx itself for example. It opens log files first, so those were fine.
fn only_ports_busy(message: &str, ports: &[u16]) -> bool {
    let mut busy = false;
    for line in message.lines().filter(|l| l.contains("[emerg]")) {
        let ours = |p: &u16| line.contains(&format!("bind() to 127.0.0.1:{p} failed"));
        if !ports.iter().any(ours) && !line.contains("still could not bind()") {
            return false;
        }
        busy = true;
    }
    busy
}

/// Run the service's binary with manifest `args` and wait (15 s at most);
/// a non-zero exit is an error carrying its stderr.
async fn run_tool(
    spec: &ServiceSpec,
    paths: &Paths,
    launcher: Launcher,
    args: &[String],
    what: &str,
) -> Result<()> {
    let Some(version_dir) = &spec.version_dir else {
        return Ok(());
    };
    let state = state_dir(paths, &spec.name);
    let args: Vec<String> = args
        .iter()
        .map(|a| expand_arg(a, version_dir, &state, &paths.logs_dir()))
        .collect();
    check_script_args(&spec.name, launcher, &args)?;
    let mut cmd = tokio::process::Command::new(&spec.program);
    cmd.args(&args)
        .envs(spec.env.iter().map(|(k, v)| (k, v)))
        .current_dir(&spec.cwd)
        .stdin(std::process::Stdio::null());
    crate::process::prepare(&mut cmd);
    let out = tokio::time::timeout(std::time::Duration::from_secs(15), cmd.output())
        .await
        .map_err(|_| InstallError::Failed(format!("{} {what} timed out", spec.name)))?
        .map_err(|e| InstallError::Failed(format!("running {} {what}: {e}", spec.name)))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(InstallError::Failed(format!(
            "{} refused the new config: {}",
            spec.name,
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

pub fn map_supervise(e: SuperviseError) -> InstallError {
    match e {
        SuperviseError::PortInUse { .. } => InstallError::PortInUse(e.to_string()),
        SuperviseError::PortDenied { .. } | SuperviseError::Spawn { .. } => {
            InstallError::Failed(e.to_string())
        }
    }
}

/// Last lines of a service's log.
pub fn logs(paths: &Paths, name: &str, lines: usize) -> Result<Vec<String>> {
    check_log_name(paths, name)?;
    let path = log_path(paths, name);
    tail(&path, lines.min(5000))
        .map_err(|e| InstallError::Failed(format!("reading {}: {e}", path.display())))
}

/// Whether `name` is a service (or PHP pool) that has a log.
pub fn check_log_name(paths: &Paths, name: &str) -> Result<()> {
    if is_pool(name) {
        if !name
            .strip_prefix(POOL_PREFIX)
            .and_then(Version::parse)
            .is_some_and(|v| v.parts().len() == 2)
        {
            return Err(InstallError::NotFound(format!("unknown service `{name}`")));
        }
    } else {
        let catalog = catalog(paths)?;
        lookup(&catalog, name)?;
    }
    Ok(())
}

/// Services that belong to module `id`.
pub fn of_module(paths: &Paths, id: &str) -> Vec<String> {
    catalog(paths)
        .ok()
        .and_then(|c| {
            c.all()
                .iter()
                .find(|m| m.id == id)
                .map(|m| m.services.iter().map(|s| s.name.clone()).collect())
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_busy_port_is_no_config_problem() {
        let ok = "nginx refused the new config: nginx: the configuration file x syntax is ok\n";
        let bind = "nginx: [emerg] bind() to 127.0.0.1:18080 failed (98: Address in use)\n";
        let still = "nginx: [emerg] still could not bind()\n";
        let ports = [18080, 18443];
        assert!(only_ports_busy(&format!("{ok}{bind}{still}"), &ports));
        assert!(!only_ports_busy(&format!("{ok}{bind}"), &[80]));
        let open = "nginx: [emerg] open() \"/no/a.log\" failed (2: No such file)\n";
        assert!(!only_ports_busy(&format!("{ok}{open}"), &ports));
        assert!(!only_ports_busy("nginx config check timed out", &ports));
    }

    #[cfg(unix)]
    #[test]
    fn nothing_is_written_through_links() {
        let tmp = tempfile::tempdir().expect("tmp");
        let state = tmp.path().join("state");
        let precious = tmp.path().join("precious");
        fs::create_dir_all(state.join("conf")).expect("mkdir");
        fs::write(&precious, "keep").expect("write");
        std::os::unix::fs::symlink("../..", state.join("conf/up")).expect("link");
        std::os::unix::fs::symlink(&precious, state.join("a")).expect("link");
        let folder = StateFolder::open(&state).expect("open");
        folder.create("{state}/new/a.conf").expect("a plain path");
        folder.create("{state}/top").expect("without a folder");
        for bad in [
            "{state}/conf/up/precious",
            "{state}/conf/up/new/x",
            "{state}/a",
        ] {
            folder.create(bad).expect_err(bad);
        }
        folder
            .remove("{state}/conf/up/precious")
            .expect_err("outside");
        assert_eq!(fs::read_to_string(&precious).expect("still there"), "keep");
        assert!(!tmp.path().join("new").exists());
        folder.remove("{state}/new/a.conf").expect("remove");
        assert!(!state.join("new").exists());
    }

    #[test]
    fn mariadb_spec_and_config() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        let v = paths.versions_dir().join("mariadb").join("11.4.4");
        fs::create_dir_all(v.join("bin")).expect("mkdir");
        fs::write(
            v.join("bin")
                .join(format!("mariadbd{}", std::env::consts::EXE_SUFFIX)),
            b"",
        )
        .expect("exe");
        // No data folder and no install tool: a clear error, nothing half made.
        assert!(matches!(
            prepare(&paths, "mariadb"),
            Err(InstallError::NotFound(_))
        ));
        let state = state_dir(&paths, "mariadb");
        assert!(!state.join("data").exists() && !state.join("data.tmp").exists());

        // With a data folder the tool is not needed.
        fs::create_dir_all(state.join("data")).expect("data");
        let spec = prepare(&paths, "mariadb").expect("spec");
        assert_eq!(spec.ports, vec![3307]);
        assert_eq!(spec.stop_event.as_deref(), Some("MySQLShutdown{pid}"));
        assert!(spec.args[0].starts_with("--defaults-file="));
        let ini = fs::read_to_string(state.join("my.ini")).expect("my.ini");
        assert!(ini.contains("port=3307"));
        assert!(ini.contains("bind-address=127.0.0.1"));
        assert!(!ini.contains('{'), "{ini}");
        let custom = state.join("conf.d/custom.cnf");
        fs::write(&custom, "[mysqld]\nmax_connections=5\n").expect("edit");
        prepare(&paths, "mariadb").expect("again");
        assert!(
            fs::read_to_string(&custom)
                .expect("custom")
                .contains("max_connections=5")
        );
    }

    #[test]
    fn postgresql_spec_and_config() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        fs::create_dir_all(paths.config_dir()).expect("config dir");
        fs::write(
            paths.config_file(),
            "[modules]\nenabled = [\"ge.javal.env.postgresql\"]\n",
        )
        .expect("config");
        let bin = paths.versions_dir().join("postgresql/16.4/bin");
        fs::create_dir_all(&bin).expect("mkdir");
        let touch = |name: &str| {
            fs::write(
                bin.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)),
                b"",
            )
            .expect("exe")
        };
        touch("postgres");
        let state = state_dir(&paths, "postgresql");

        // No pg_ctl: refused before any first-start setup runs.
        assert!(matches!(
            prepare(&paths, "postgresql"),
            Err(InstallError::NotFound(m)) if m.contains("pg_ctl")
        ));
        assert!(!state.join("data").exists() && !state.join("data.tmp").exists());

        // An existing cluster: no initdb needed.
        touch("pg_ctl");
        fs::create_dir_all(state.join("data")).expect("data");
        fs::write(state.join("data/PG_VERSION"), "16\n").expect("PG_VERSION");
        let spec = prepare(&paths, "postgresql").expect("spec");
        assert_eq!(spec.ports, vec![5432]);
        let (stop, stop_args) = spec.stop.expect("stop");
        assert!(
            stop.file_stem().is_some_and(|s| s == "pg_ctl"),
            "{}",
            stop.display()
        );
        assert_eq!(stop_args[0], "stop");
        // The command line pins port and address; it must match `ports`.
        for want in [
            "port=5432",
            "listen_addresses=127.0.0.1",
            "unix_socket_directories=",
        ] {
            assert!(
                spec.args.iter().any(|a| a == want),
                "{want}: {:?}",
                spec.args
            );
        }
        let conf = fs::read_to_string(state.join("postgresql.conf")).expect("conf");
        assert!(conf.contains("include_if_exists = 'data/postgresql.conf'"));
        assert!(!conf.contains('{'), "{conf}");
        let custom = state.join("conf.d/custom.conf");
        fs::write(&custom, "max_connections = 5\n").expect("edit");
        prepare(&paths, "postgresql").expect("again");
        assert_eq!(
            fs::read_to_string(&custom).expect("custom"),
            "max_connections = 5\n"
        );

        // A major whose data folder came from another major is refused.
        fs::write(state.join("data/PG_VERSION"), "15\n").expect("PG_VERSION");
        assert!(matches!(
            prepare(&paths, "postgresql"),
            Err(InstallError::NotFound(m)) if m.contains("postgresql 15")
        ));
    }

    #[test]
    fn apache_spec_and_config() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        fs::create_dir_all(paths.config_dir()).expect("config dir");
        fs::write(
            paths.config_file(),
            "[modules]\nenabled = [\"ge.javal.env.apache\"]\n",
        )
        .expect("config");
        let bin = paths.versions_dir().join("apache/2.4.62/bin");
        fs::create_dir_all(&bin).expect("mkdir");
        fs::write(
            bin.join(format!("httpd{}", std::env::consts::EXE_SUFFIX)),
            b"",
        )
        .expect("exe");
        // Behind the front proxy (the default): the internal ports, the
        // second with TLS so that rewrite rules see HTTPS.
        let spec = prepare(&paths, "apache").expect("spec");
        assert_eq!(spec.ports, vec![18081, 18444]);
        let state = state_dir(&paths, "apache");
        let conf = fs::read_to_string(state.join("conf/httpd.conf")).expect("conf");
        assert!(conf.contains("Listen 127.0.0.1:18081\n"), "{conf}");
        assert!(conf.contains("Listen 127.0.0.1:18444\n"), "{conf}");
        assert!(conf.contains("ServerName https://localhost:443"), "{conf}");
        assert!(conf.contains("SSLEngine on"), "{conf}");
        assert!(!conf.contains('{'), "{conf}");
        // Without it, Apache's own public ports.
        fs::write(
            paths.config_file(),
            "[modules]\nenabled = [\"ge.javal.env.apache\"]\n[services]\nfront_proxy = false\n",
        )
        .expect("config");
        let spec = prepare(&paths, "apache").expect("spec");
        // Sites print URLs from `server_ports`; they must match the manifest.
        let (http, https) = javal_env_core::site::server_ports("apache");
        assert_eq!(spec.ports[0], http);
        assert!(spec.ports.len() == 1 || spec.ports[1] == https);
        assert!(spec.args.iter().any(|a| a == "-DFOREGROUND"));
        let state = state_dir(&paths, "apache");
        let conf = fs::read_to_string(state.join("conf/httpd.conf")).expect("conf");
        assert!(
            conf.contains(&format!("Listen 127.0.0.1:{http}\n")),
            "{conf}"
        );
        assert!(conf.contains("/sites/*.conf\""), "{conf}");
        assert!(!conf.contains('{'), "{conf}");
        if spec.ports.len() == 2 {
            assert!(conf.contains(&format!("Listen 127.0.0.1:{https}\n")));
            assert!(conf.contains("SSLEngine on"));
        } else {
            assert!(!conf.contains("SSLEngine"));
        }
        assert!(
            fs::read_to_string(state.join("html/index.html"))
                .expect("welcome")
                .contains("Apache is serving")
        );
        // Every module line is skipped when the build has it built in.
        let loads = conf.matches("LoadModule ").count();
        assert!(loads > 10);
        assert_eq!(conf.matches("<IfModule !").count(), loads, "{conf}");
    }

    #[test]
    fn nginx_spec_and_config() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        // Not installed yet.
        assert!(matches!(
            prepare(&paths, "nginx"),
            Err(InstallError::NotFound(_))
        ));
        let v = paths.versions_dir().join("nginx").join("1.27.3");
        fs::create_dir_all(&v).expect("mkdir");
        fs::write(
            v.join(format!("nginx{}", std::env::consts::EXE_SUFFIX)),
            b"",
        )
        .expect("exe");
        // Behind the front proxy (the default): internal port, no TLS, and
        // the maps that turn the proxy's header into HTTPS for PHP.
        let spec = prepare(&paths, "nginx").expect("spec");
        assert_eq!(spec.ports, vec![18080, 18443]);
        let conf =
            fs::read_to_string(state_dir(&paths, "nginx").join("conf/nginx.conf")).expect("conf");
        assert!(
            conf.contains("listen       127.0.0.1:18080 default_server"),
            "{conf}"
        );
        assert!(conf.contains("map $server_port $javal_env_https"), "{conf}");
        assert!(conf.contains("listen       127.0.0.1:18443 default_server"));
        assert!(!conf.contains("x_forwarded"), "no header is trusted");
        assert!(conf.contains("absolute_redirect off;"));
        assert!(!conf.contains(":443") && !conf.contains("ssl"), "{conf}");
        assert!(
            !conf.contains("{state}") && !conf.contains("{proxied}"),
            "{conf}"
        );
        // Without it, Nginx owns 80 (and 443 when free).
        fs::create_dir_all(paths.config_dir()).expect("config dir");
        fs::write(paths.config_file(), "[services]\nfront_proxy = false\n").expect("config");
        let spec = prepare(&paths, "nginx").expect("spec");
        assert_eq!(spec.ports[0], 80);
        assert!(spec.args.contains(&"daemon off;".to_owned()));
        assert!(
            spec.stop
                .as_ref()
                .expect("stop")
                .1
                .contains(&"quit".to_owned())
        );
        let conf =
            fs::read_to_string(state_dir(&paths, "nginx").join("conf/nginx.conf")).expect("conf");
        assert!(conf.contains("listen       127.0.0.1:80"), "{conf}");
        assert!(!conf.contains("{https_default}") && !conf.contains("{proxied}"));
        assert!(
            !conf.contains("javal_env_https"),
            "direct: header not trusted"
        );
        // 443 is optional: served when free, dropped when another program has it.
        let https = spec.ports.contains(&HTTPS_PORT);
        assert_eq!(
            conf.contains("listen       127.0.0.1:443 ssl default_server"),
            https
        );
        if https {
            assert!(crate::tls::default_cert_files(&paths).0.is_file());
        }
        assert!(!conf.contains("{state}") && !conf.contains("{version}"));
        assert!(!conf.contains('\\'), "paths use forward slashes");
        assert!(state_dir(&paths, "nginx").join("html/index.html").is_file());
        assert!(matches!(
            prepare(&paths, "nope"),
            Err(InstallError::NotFound(_))
        ));
    }
}
