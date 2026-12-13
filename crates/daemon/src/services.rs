//! Services as clients see them: which ones exist (from module
//! manifests), which version runs, and the RPC operations on them.

use std::fs;
use std::path::{Path, PathBuf};

use javal_env_core::config::Config;
use javal_env_core::module::{Catalog, Manifest, ServiceTemplate, expand_arg};
use javal_env_core::paths::Paths;
use javal_env_core::resolve::find_executable;
use javal_env_core::rpc::ServiceInfo;
use javal_env_core::version::{Version, installed_versions};

use crate::installer::InstallError;
use crate::sites::{self, POOL_PREFIX, Pool, pool_of_worker};
use crate::supervisor::{ServiceSpec, Status, SuperviseError, Supervisor, tail};

type Result<T> = std::result::Result<T, InstallError>;

const NGINX_TEMPLATE: &str = include_str!("../templates/nginx.conf");
const WELCOME_PAGE: &str = "<!doctype html><meta charset=\"utf-8\"><title>Javal Env</title>\
<h1>Javal Env is running</h1><p>Nginx is serving this page. Add a site to get started.</p>\n";

fn catalog() -> Result<Catalog> {
    Catalog::builtin().map_err(|e| InstallError::Failed(e.to_string()))
}

fn enabled(paths: &Paths) -> Result<Vec<String>> {
    Config::load(&paths.config_file())
        .map(|c| c.enabled_modules())
        .map_err(|e| InstallError::Invalid(e.to_string()))
}

/// Folder for a service's generated config, pid files and temp files.
pub fn state_dir(paths: &Paths, service: &str) -> PathBuf {
    paths.data_dir().join("services").join(service)
}

pub fn log_path(paths: &Paths, service: &str) -> PathBuf {
    paths.logs_dir().join(format!("{service}.log"))
}

fn highest_version(paths: &Paths, tool: &str) -> Result<Option<String>> {
    let versions = installed_versions(&paths.versions_dir(), tool)
        .map_err(|e| InstallError::Failed(format!("reading versions of {tool}: {e}")))?;
    Ok(versions
        .iter()
        .filter_map(|v| Version::parse(v))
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
) -> Result<ServiceInfo> {
    let status = sup.status(&t.name).await;
    // Report the version that runs, not just the newest one installed.
    let running = sup
        .active_spec(&t.name)
        .await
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
        status: status.label().to_owned(),
        pid,
        since,
        version: match running {
            Some(v) => Some(v),
            None => highest_version(paths, &m.tool)?,
        },
        ports: t.ports.clone(),
        message,
        log: log_path(paths, &t.name).display().to_string(),
    })
}

/// Every service of every module, sorted by name.
pub async fn list(paths: &Paths, sup: &Supervisor) -> Result<Vec<ServiceInfo>> {
    let catalog = catalog()?;
    let enabled = enabled(paths)?;
    let mut out = Vec::new();
    for m in catalog.all() {
        for t in &m.services {
            out.push(info(paths, sup, m, t, &enabled).await?);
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
    let mut pools = sites::needed_pools(paths).unwrap_or_else(|e| {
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
    let php_id = catalog()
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
    let catalog = catalog()?;
    let (m, t) = lookup(&catalog, name)?;
    info(paths, sup, m, t, &enabled(paths)?).await
}

/// Build the spec for `name`: checks the module is on, a version is
/// installed and its binary exists, and writes the service's config.
pub fn prepare(paths: &Paths, name: &str) -> Result<ServiceSpec> {
    let catalog = catalog()?;
    let (m, t) = lookup(&catalog, name)?;
    if !enabled(paths)?.contains(&m.id) {
        return Err(InstallError::Disabled(format!(
            "module {} is off; turn it on with `jve enable {}`",
            m.name,
            m.short_name()
        )));
    }
    let version = highest_version(paths, &m.tool)?.ok_or_else(|| {
        InstallError::NotFound(format!(
            "no version of {} is installed; try `jve install {}`",
            m.name, m.tool
        ))
    })?;
    let version_dir = paths.versions_dir().join(&m.tool).join(&version);
    let program = find_executable(&version_dir, &t.binary).ok_or_else(|| {
        InstallError::NotFound(format!(
            "{} {version} has no `{}` executable",
            m.name, t.binary
        ))
    })?;
    let state = state_dir(paths, &t.name);
    let logs = paths.logs_dir();
    for dir in [state.join("logs"), state.join("temp"), logs.clone()] {
        fs::create_dir_all(&dir)
            .map_err(|e| InstallError::Failed(format!("creating {}: {e}", dir.display())))?;
    }
    if let Some(config) = &t.config {
        render_config(paths, config, &version_dir, &state, &logs)?;
    }
    let expand = |args: &[String]| -> Vec<String> {
        args.iter()
            .map(|a| expand_arg(a, &version_dir, &state, &logs))
            .collect()
    };
    Ok(ServiceSpec {
        name: t.name.clone(),
        args: expand(&t.args),
        stop: t.stop_args.as_ref().map(|a| (program.clone(), expand(a))),
        program,
        env: Vec::new(),
        cwd: state,
        ports: t.ports.clone(),
        log: log_path(paths, &t.name),
        version_dir: Some(version_dir),
    })
}

/// Write the built-in config `name` for a service.
fn render_config(
    paths: &Paths,
    name: &str,
    version_dir: &Path,
    state: &Path,
    logs: &Path,
) -> Result<()> {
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
            sites::render_nginx(paths, state, version_dir)?;
            rotate(&logs.join("nginx-access.log"));
            let text = expand_arg(NGINX_TEMPLATE, version_dir, state, logs);
            write(state.join("conf").join("nginx.conf"), text)?;
            let index = state.join("html").join("index.html");
            if !index.exists() {
                write(index, WELCOME_PAGE.to_owned())?;
            }
            Ok(())
        }
        other => Err(InstallError::Failed(format!(
            "no built-in config named `{other}`"
        ))),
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
pub async fn reload(spec: &ServiceSpec, paths: &Paths) -> Result<()> {
    let catalog = catalog()?;
    let (_, t) = lookup(&catalog, &spec.name)?;
    let (Some(args), Some(version_dir)) = (&t.reload_args, &spec.version_dir) else {
        return Ok(());
    };
    let state = state_dir(paths, &spec.name);
    let args: Vec<String> = args
        .iter()
        .map(|a| expand_arg(a, version_dir, &state, &paths.logs_dir()))
        .collect();
    let mut cmd = tokio::process::Command::new(&spec.program);
    cmd.args(&args)
        .current_dir(&spec.cwd)
        .stdin(std::process::Stdio::null());
    crate::process::prepare(&mut cmd);
    let out = tokio::time::timeout(std::time::Duration::from_secs(15), cmd.output())
        .await
        .map_err(|_| InstallError::Failed(format!("{} reload timed out", spec.name)))?
        .map_err(|e| InstallError::Failed(format!("running {} reload: {e}", spec.name)))?;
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
    if is_pool(name) {
        if !name
            .strip_prefix(POOL_PREFIX)
            .and_then(Version::parse)
            .is_some_and(|v| v.parts().len() == 2)
        {
            return Err(InstallError::NotFound(format!("unknown service `{name}`")));
        }
    } else {
        let catalog = catalog()?;
        lookup(&catalog, name)?;
    }
    let path = log_path(paths, name);
    tail(&path, lines.min(5000))
        .map_err(|e| InstallError::Failed(format!("reading {}: {e}", path.display())))
}

/// Services that belong to module `id`.
pub fn of_module(id: &str) -> Vec<String> {
    Catalog::builtin()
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
        let spec = prepare(&paths, "nginx").expect("spec");
        assert_eq!(spec.ports, vec![80]);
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
        assert!(!conf.contains("{state}") && !conf.contains("{version}"));
        assert!(!conf.contains('\\'), "paths use forward slashes");
        assert!(state_dir(&paths, "nginx").join("html/index.html").is_file());
        assert!(matches!(
            prepare(&paths, "nope"),
            Err(InstallError::NotFound(_))
        ));
    }
}
