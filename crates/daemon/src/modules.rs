//! Switching modules on and off, and keeping the shims folder in step.
//!
//! The list of enabled modules lives in `config.toml` (`[modules] enabled`),
//! which stays the source of truth; edits keep the user's comments and
//! formatting. The shims folder is derived state: one shim per binary of
//! every enabled module that has at least one installed version, plus
//! `shims.json` mapping each shim to its tool.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use javal_env_core::config::Config;
use javal_env_core::module::{
    Catalog, Manifest, ShimMap, ShimTarget, read_shim_map, shim_map_path,
};
use javal_env_core::paths::Paths;
use javal_env_core::rpc::ModuleInfo;
use javal_env_core::version::{Version, installed_versions};
use tracing::{info, warn};

use crate::installer::InstallError;

type Result<T> = std::result::Result<T, InstallError>;

fn io_err(what: impl std::fmt::Display) -> impl FnOnce(io::Error) -> InstallError {
    move |e| InstallError::Failed(format!("{what}: {e}"))
}

pub(crate) fn load_config(paths: &Paths) -> Result<Config> {
    Config::load(&paths.config_file()).map_err(|e| InstallError::Invalid(e.to_string()))
}

/// Built-in modules plus the installed plugins that load. Plugins that do
/// not load are left out here; `plugins.list` reports why.
pub fn catalog(paths: &Paths) -> Result<Catalog> {
    let config = load_config(paths)?;
    javal_env_core::plugin::catalog(paths, &config)
        .map(|(c, _)| c)
        .map_err(|e| InstallError::Failed(e.to_string()))
}

fn installed_sorted(paths: &Paths, tool: &str) -> Result<Vec<String>> {
    let mut versions: Vec<Version> = installed_versions(&paths.versions_dir(), tool)
        .map_err(io_err(format!(
            "reading {}",
            paths.versions_dir().join(tool).display()
        )))?
        .iter()
        .filter_map(|v| Version::parse(v))
        .collect();
    versions.sort();
    Ok(versions.into_iter().rev().map(|v| v.to_string()).collect())
}

fn info(
    paths: &Paths,
    m: &Manifest,
    enabled: &[String],
    pages: &[crate::web::Page],
) -> Result<ModuleInfo> {
    let category = serde_json::to_value(m.category)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    Ok(ModuleInfo {
        id: m.id.clone(),
        name: m.name.clone(),
        tool: m.tool.clone(),
        category,
        description: m.describe("en").to_owned(),
        plugin: m.is_plugin(),
        enabled: enabled.contains(&m.id),
        binaries: m.binaries.clone(),
        installed: installed_sorted(paths, &m.tool)?,
        // Pages of a module that is off are listed too, so the app can say
        // what turning it on brings.
        web: crate::web::pages_of(m)
            .iter()
            .map(|p| {
                pages
                    .iter()
                    .find(|q| q.module == p.module && q.domain == p.domain)
                    .unwrap_or(p)
                    .info()
            })
            .collect(),
    })
}

/// Every known module with its state.
pub fn list(paths: &Paths) -> Result<Vec<ModuleInfo>> {
    let enabled = load_config(paths)?.enabled_modules();
    // A broken site file must not hide the module list.
    let pages = crate::web::pages(paths).unwrap_or_default();
    catalog(paths)?
        .all()
        .iter()
        .map(|m| info(paths, m, &enabled, &pages))
        .collect()
}

/// Fail if `tool` belongs to a module that is off. Tools that no module
/// claims (node, composer, ...) are always allowed.
pub fn require_enabled(paths: &Paths, tool: &str) -> Result<()> {
    let catalog = catalog(paths)?;
    let Some(m) = catalog.for_tool(tool) else {
        return Ok(());
    };
    if load_config(paths)?.enabled_modules().contains(&m.id) {
        Ok(())
    } else {
        Err(InstallError::Disabled(format!(
            "module {} is off; turn it on with `jve enable {}`",
            m.name,
            m.short_name()
        )))
    }
}

/// The id of the module `tool` belongs to, when it is off.
pub fn off_module(paths: &Paths, tool: &str) -> Result<Option<String>> {
    let enabled = load_config(paths)?.enabled_modules();
    Ok(catalog(paths)?
        .for_tool(tool)
        .filter(|m| !enabled.contains(&m.id))
        .map(|m| m.id.clone()))
}

/// Turn a module on or off, save `config.toml` and update the shims.
pub fn set_enabled(
    paths: &Paths,
    shim_exe: Option<&Path>,
    name: &str,
    on: bool,
) -> Result<ModuleInfo> {
    let catalog = catalog(paths)?;
    let m = catalog
        .get(name)
        .map_err(|e| InstallError::NotFound(e.to_string()))?;
    let mut enabled = load_config(paths)?.enabled_modules();
    let was = enabled.contains(&m.id);
    if on && !was {
        enabled.push(m.id.clone());
    } else if !on && was {
        enabled.retain(|id| id != &m.id);
    }
    enabled.sort();
    if on != was {
        write_enabled(&paths.config_file(), &enabled)?;
        info!(module = %m.id, on, "module switched");
    }
    // The switch is saved; a shim problem must not report it as failed.
    sync_shims_or_warn(paths, shim_exe);
    let pages = crate::web::pages(paths).unwrap_or_default();
    info(paths, m, &enabled, &pages)
}

/// Rewrite only `[modules] enabled` in `config.toml`, keeping the rest of
/// the file (comments included) as it is.
fn write_enabled(path: &Path, enabled: &[String]) -> Result<()> {
    let array: toml_edit::Array = enabled.iter().map(String::as_str).collect();
    crate::settings::write_value(path, "modules", "enabled", toml_edit::value(array))
}

/// Shim names (with the platform suffix) for the current state.
fn desired_shims(paths: &Paths) -> Result<ShimMap> {
    let enabled = load_config(paths)?.enabled_modules();
    let mut map = ShimMap::new();
    for m in catalog(paths)?.all() {
        if !enabled.contains(&m.id) || installed_sorted(paths, &m.tool)?.is_empty() {
            continue;
        }
        for b in &m.binaries {
            let target = ShimTarget {
                tool: m.tool.clone(),
                script: m.scripts.get(b).cloned(),
            };
            map.insert(b.to_ascii_lowercase(), target);
        }
    }
    Ok(map)
}

fn shim_file_name(binary: &str) -> String {
    format!("{binary}{}", std::env::consts::EXE_SUFFIX)
}

/// [`sync_shims`] after a change that already happened: log, do not fail.
pub fn sync_shims_or_warn(paths: &Paths, shim_exe: Option<&Path>) {
    if let Err(e) = sync_shims(paths, shim_exe) {
        warn!(error = %e, "could not update shims; they are retried at the next change or start");
    }
}

/// Make the shims folder match the enabled modules and installed versions.
/// Without `shim_exe` (tests, unusual installs) only `shims.json` is
/// written. Also writes the `php.ini` files the `php` shim points to.
pub fn sync_shims(paths: &Paths, shim_exe: Option<&Path>) -> Result<()> {
    crate::php::write_all(paths);
    let dir = paths.shims_dir();
    fs::create_dir_all(&dir).map_err(io_err(format!("creating {}", dir.display())))?;
    let desired = desired_shims(paths)?;
    let wanted: BTreeSet<String> = desired.keys().map(|b| shim_file_name(b)).collect();

    // Remove only shims this daemon made before (listed in the previous
    // map); files the user put in the folder are left alone.
    let previous = read_shim_map(&shim_map_path(paths));
    for binary in previous.keys().filter(|b| !desired.contains_key(*b)) {
        if !javal_env_core::registry::is_valid_name(binary) {
            continue;
        }
        let path = dir.join(shim_file_name(binary));
        if path.is_file() {
            retire(paths, &path)?;
        }
    }

    if let Some(src) = shim_exe {
        let shim = fs::read(src).map_err(io_err(format!("reading {}", src.display())))?;
        for name in &wanted {
            let target = dir.join(name);
            if fs::read(&target).is_ok_and(|b| b == shim) {
                continue;
            }
            put_shim(paths, &shim, &target)?;
        }
    }

    let text = serde_json::to_vec_pretty(&desired)
        .map_err(|e| InstallError::Failed(format!("encoding shim map: {e}")))?;
    crate::installer::write_atomic(&shim_map_path(paths), &text)
}

/// Write a shim through a temp file in the same folder, then rename.
fn put_shim(paths: &Paths, bytes: &[u8], target: &Path) -> Result<()> {
    let dir = target.parent().unwrap_or(Path::new("."));
    let mut tmp = tempfile::Builder::new()
        .prefix(".shim-")
        .tempfile_in(dir)
        .map_err(io_err(format!("creating a file in {}", dir.display())))?;
    io::Write::write_all(&mut tmp, bytes)
        .map_err(io_err(format!("writing {}", target.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755)).map_err(io_err(
            format!("setting permissions on {}", target.display()),
        ))?;
    }
    // A rename replaces the old file atomically on Unix. Windows cannot
    // replace a running exe, so the old one is moved aside first.
    if cfg!(windows) && target.exists() {
        retire(paths, target)?;
    }
    #[cfg(not(windows))]
    let _ = paths;
    tmp.persist(target)
        .map_err(|e| InstallError::Failed(format!("writing {}: {}", target.display(), e.error)))?;
    Ok(())
}

/// Remove a shim. A running shim cannot be deleted on Windows but can be
/// renamed, so it is moved into `<data>/tmp` and swept later.
fn retire(paths: &Paths, path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => {}
    }
    let tmp = paths.data_dir().join("tmp");
    fs::create_dir_all(&tmp).map_err(io_err(format!("creating {}", tmp.display())))?;
    let aside: PathBuf = tmp.join(format!(
        "old-shim-{}-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default(),
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));
    fs::rename(path, &aside).map_err(io_err(format!("removing {}", path.display())))?;
    warn!(path = %path.display(), "shim in use; moved aside for later cleanup");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_install(paths: &Paths, tool: &str, version: &str) {
        fs::create_dir_all(paths.versions_dir().join(tool).join(version)).expect("mkdir");
    }

    #[test]
    fn write_enabled_keeps_comments_and_other_tables() {
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "# my settings\n[registry]\nurl = \"https://mirror.test/\" # mirror\n",
        )
        .expect("write");
        write_enabled(&path, &["ge.javal.env.php".into()]).expect("write");
        let text = fs::read_to_string(&path).expect("read");
        assert!(text.contains("# my settings"));
        assert!(text.contains("# mirror"));
        let c = Config::load(&path).expect("load");
        assert_eq!(c.enabled_modules(), vec!["ge.javal.env.php"]);
        assert_eq!(c.registry.url.as_deref(), Some("https://mirror.test/"));
    }

    #[test]
    fn shims_follow_modules_and_installs() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        let shim_exe = dir.path().join("shim-bin");
        fs::write(&shim_exe, b"SHIM v1").expect("write");
        let shim = |b: &str| paths.shims_dir().join(shim_file_name(b));

        // A shim the user made by hand is never touched.
        fs::create_dir_all(paths.shims_dir()).expect("mkdir");
        fs::write(shim("node"), b"user shim").expect("write");

        // Enabled by default but nothing installed: no shims.
        sync_shims(&paths, Some(&shim_exe)).expect("sync");
        assert!(!shim("php").exists());

        fake_install(&paths, "php", "8.3.14");
        fake_install(&paths, "mysql", "8.4.3");
        sync_shims(&paths, Some(&shim_exe)).expect("sync");
        assert_eq!(fs::read(shim("php")).expect("php"), b"SHIM v1");
        assert!(shim("php-cgi").exists());
        assert!(!shim("mysqld").exists(), "mysql is off by default");

        let info = set_enabled(&paths, Some(&shim_exe), "mysql", true).expect("enable");
        assert!(info.enabled);
        assert_eq!(info.installed, vec!["8.4.3"]);
        assert!(shim("mysqld").exists());
        let map = javal_env_core::module::read_shim_map(&shim_map_path(&paths));
        assert_eq!(map.get("mysqld").map(|t| t.tool.as_str()), Some("mysql"));

        // A new shim build replaces old copies.
        fs::write(&shim_exe, b"SHIM v2").expect("write");
        sync_shims(&paths, Some(&shim_exe)).expect("sync");
        assert_eq!(fs::read(shim("php")).expect("php"), b"SHIM v2");

        set_enabled(&paths, Some(&shim_exe), "ge.javal.env.php", false).expect("disable");
        assert!(!shim("php").exists());
        assert!(!shim("php-cgi").exists());
        assert!(shim("mysql").exists());
        assert!(
            paths.versions_dir().join("php").join("8.3.14").is_dir(),
            "disabling keeps versions"
        );
        assert_eq!(fs::read(shim("node")).expect("node"), b"user shim");
        assert!(matches!(
            require_enabled(&paths, "php"),
            Err(InstallError::Disabled(_))
        ));
        assert!(require_enabled(&paths, "mysql").is_ok());
        assert!(
            require_enabled(&paths, "node").is_ok(),
            "tools without a module"
        );
        assert!(set_enabled(&paths, None, "nope", true).is_err());
    }
}
