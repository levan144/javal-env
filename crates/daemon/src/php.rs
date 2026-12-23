//! PHP settings and extensions, per minor version (`[php.versions."8.4"]` in
//! config.toml).
//!
//! From them the daemon writes one `php.ini` per installed minor version. The
//! pool of that version reads it, and so does `php` on the command line,
//! through the shim. The user's own `conf.d/custom.ini` loads after it.
//!
//! An extension comes with PHP (its `ext` folder) or is a tool of its own in
//! the registry, named `php-<minor>-<extension>`: `php-8.4-xdebug`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use javal_env_core::config::PhpSettings;
use javal_env_core::paths::Paths;
use javal_env_core::resolve::find_executable;
use javal_env_core::rpc::{PhpExtension, PhpInfo, PhpSetParams};
use javal_env_core::site::{PHP_DIR_ENV, slashes};
use javal_env_core::version::{Version, installed_versions};
use tracing::{info, warn};

use crate::installer::{self, InstallError};
use crate::services::state_dir;
use crate::sites::{self, POOL_PREFIX, Pool};

type Result<T> = std::result::Result<T, InstallError>;

const MEMORY_MB: u32 = 512;
const UPLOAD_MB: u32 = 128;
const MAX_SECONDS: u32 = 120;

/// Extensions that are on unless the user turns them off, when PHP ships them.
const ON_BY_DEFAULT: &[&str] = &[
    "curl",
    "exif",
    "fileinfo",
    "gd",
    "intl",
    "mbstring",
    "mysqli",
    "openssl",
    "pdo_mysql",
    "pdo_pgsql",
    "pdo_sqlite",
    "pgsql",
    "sodium",
    "sqlite3",
    "zip",
];
/// Loaded with `zend_extension`.
const ZEND: &[&str] = &["opcache", "xdebug"];
/// Files in the Windows `ext` folder that only test PHP itself.
const NOT_FOR_USERS: &[&str] = &["dl_test", "zend_test"];

const XDEBUG: &str = "xdebug";
/// Debugging starts only for requests that ask for it (the browser
/// extension's cookie, or `XDEBUG_TRIGGER`), so other pages stay fast.
const XDEBUG_SETTINGS: &str = "xdebug.mode = debug,develop\n\
     xdebug.start_with_request = trigger\n\
     xdebug.client_host = 127.0.0.1\n\
     xdebug.client_port = 9003\n";

/// How long PHP gets to say which extensions it cannot load.
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);

/// `8.4` of the pool `php-8.4`.
fn minor(pool: &Pool) -> &str {
    pool.name.strip_prefix(POOL_PREFIX).unwrap_or(&pool.name)
}

fn settings(paths: &Paths, minor: &str) -> Result<PhpSettings> {
    let mut config = crate::modules::load_config(paths)?;
    Ok(config.php.versions.remove(minor).unwrap_or_default())
}

/// The extension a library file holds: `php_curl.dll` or `curl.so`.
fn extension_of(file: &str) -> Option<&str> {
    let name = if cfg!(windows) {
        file.strip_prefix("php_")?.strip_suffix(".dll")?
    } else {
        file.strip_suffix(".so")?
    };
    (is_extension_name(name) && !NOT_FOR_USERS.contains(&name)).then_some(name)
}

/// Extensions published on their own have the build in the file name:
/// `php_xdebug-3.5.0-8.4-nts-vs17-x86_64.dll` is `php_xdebug.dll`.
fn without_version(file: &str) -> String {
    match (file.split_once('-'), file.rsplit_once('.')) {
        (Some((name, _)), Some((_, kind))) => format!("{name}.{kind}"),
        _ => file.to_owned(),
    }
}

fn is_extension_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Tool that holds an extension PHP does not ship.
fn extension_tool(minor: &str, extension: &str) -> String {
    format!("{POOL_PREFIX}{minor}-{extension}")
}

/// Installed extensions of a pool's PHP, and what loads each: its name when
/// PHP ships it, otherwise the path of the file.
fn installed_extensions(paths: &Paths, pool: &Pool) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    let versions = paths.versions_dir();
    let prefix = extension_tool(minor(pool), "");
    for tool in file_names(&versions) {
        let Some(name) = tool.strip_prefix(&prefix) else {
            continue;
        };
        let newest = installed_versions(&versions, &tool)
            .unwrap_or_default()
            .iter()
            .filter_map(|v| Version::parse(v))
            .max();
        let Some(newest) = newest else { continue };
        let dir = versions.join(&tool).join(newest.to_string());
        if let Some(file) = file_names(&dir)
            .into_iter()
            .find(|f| extension_of(&without_version(f)) == Some(name))
        {
            found.insert(
                name.to_owned(),
                slashes(&dir.join(file).to_string_lossy()).to_string(),
            );
        }
    }
    for file in file_names(&pool.version_dir.join("ext")) {
        if let Some(name) = extension_of(&file) {
            found.insert(name.to_owned(), name.to_owned());
        }
    }
    found
}

/// Names in a folder; none when it cannot be read.
fn file_names(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect()
}

fn is_on(settings: &PhpSettings, extension: &str) -> bool {
    settings
        .extensions
        .get(extension)
        .copied()
        .unwrap_or_else(|| ON_BY_DEFAULT.contains(&extension))
}

fn managed_ini(paths: &Paths, pool: &Pool, settings: &PhpSettings) -> String {
    let upload = settings.upload_mb.unwrap_or(UPLOAD_MB);
    let mut s = format!(
        "; Written by Javal Env for PHP {version}; edits are lost.\n\
         ; Put your own settings in conf.d/custom.ini next to this file.\n\
         memory_limit = {memory}M\n\
         upload_max_filesize = {upload}M\n\
         ; A form with the largest file is a little larger than the file.\n\
         post_max_size = {post}M\n\
         max_execution_time = {seconds}\n\
         display_errors = On\n\
         display_startup_errors = On\n\
         error_reporting = E_ALL\n\
         log_errors = On\n\
         cgi.fix_pathinfo = 1\n",
        version = pool.version,
        memory = settings.memory_mb.unwrap_or(MEMORY_MB),
        post = upload + 8,
        seconds = settings.max_seconds.unwrap_or(MAX_SECONDS),
    );
    // Whoever starts PHP names its folder: the command line may run another
    // patch release than the pool, with its own files.
    if pool.version_dir.join("ext").is_dir() {
        s.push_str(&format!("extension_dir = \"${{{PHP_DIR_ENV}}}/ext\"\n"));
    }
    for (name, load) in installed_extensions(paths, pool) {
        if !is_on(settings, &name) {
            continue;
        }
        let key = if ZEND.contains(&name.as_str()) {
            "zend_extension"
        } else {
            "extension"
        };
        s.push_str(&format!("{key} = \"{load}\"\n"));
        if name == XDEBUG {
            s.push_str(XDEBUG_SETTINGS);
        }
    }
    s
}

fn write(path: &Path, text: &str) -> Result<()> {
    fs::write(path, text)
        .map_err(|e| InstallError::Failed(format!("writing {}: {e}", path.display())))
}

/// The user's own settings of a pool, which win over the managed ones.
fn custom_ini(paths: &Paths, pool: &Pool) -> PathBuf {
    conf_d(paths, pool).join("custom.ini")
}

pub(crate) fn conf_d(paths: &Paths, pool: &Pool) -> PathBuf {
    state_dir(paths, &pool.name).join("conf.d")
}

/// Write the pool's `php.ini`, and `conf.d/custom.ini` when there is none.
/// Returns the path of the first.
pub(crate) fn write_ini(paths: &Paths, pool: &Pool) -> Result<PathBuf> {
    let conf_d = conf_d(paths, pool);
    fs::create_dir_all(&conf_d)
        .map_err(|e| InstallError::Failed(format!("creating {}: {e}", conf_d.display())))?;
    let ini = state_dir(paths, &pool.name).join("php.ini");
    write(
        &ini,
        &managed_ini(paths, pool, &settings(paths, minor(pool))?),
    )?;
    let custom = custom_ini(paths, pool);
    if !custom.exists() {
        write(
            &custom,
            "; Your PHP settings for this version. Javal Env never overwrites this file.\n\
             ; Example: date.timezone = Europe/Berlin\n",
        )?;
    }
    Ok(ini)
}

/// Bring the `php.ini` of every installed PHP up to date, for `php` on the
/// command line. Problems are logged: the change that led here happened.
pub(crate) fn write_all(paths: &Paths) {
    let r = sites::all_pools(paths)
        .and_then(|pools| pools.iter().try_for_each(|p| write_ini(paths, p).map(drop)));
    if let Err(e) = r {
        warn!(error = %e, "could not write php.ini");
    }
}

/// `php.list`: every installed minor version.
pub(crate) fn list(paths: &Paths) -> Result<Vec<PhpInfo>> {
    sites::all_pools(paths)?
        .iter()
        .map(|p| info(paths, p))
        .collect()
}

pub(crate) fn info(paths: &Paths, pool: &Pool) -> Result<PhpInfo> {
    let settings = settings(paths, minor(pool))?;
    let installed = installed_extensions(paths, pool);
    let mut names: BTreeSet<&str> = installed.keys().map(String::as_str).collect();
    // Shown before it is installed, because most people look for it.
    names.insert(XDEBUG);
    Ok(PhpInfo {
        php: minor(pool).to_owned(),
        version: pool.version.clone(),
        memory_mb: settings.memory_mb.unwrap_or(MEMORY_MB),
        upload_mb: settings.upload_mb.unwrap_or(UPLOAD_MB),
        max_seconds: settings.max_seconds.unwrap_or(MAX_SECONDS),
        extensions: names
            .into_iter()
            .map(|name| PhpExtension {
                name: name.to_owned(),
                installed: installed.contains_key(name),
                on: installed.contains_key(name) && is_on(&settings, name),
            })
            .collect(),
        custom_ini: custom_ini(paths, pool).display().to_string(),
        message: None,
    })
}

fn check_range(what: &str, value: Option<u32>, min: u32, max: u32) -> Result<()> {
    match value {
        Some(v) if !(min..=max).contains(&v) => Err(InstallError::Invalid(format!(
            "{what} must be from {min} to {max}, not {v}"
        ))),
        _ => Ok(()),
    }
}

/// A change of `php.set`, checked but not saved.
pub(crate) struct Change {
    pub pool: Pool,
    settings: PhpSettings,
    /// Extensions this turns on.
    new: Vec<String>,
}

/// Check the params of `php.set`, and install the extensions it needs that
/// PHP does not ship.
pub(crate) fn plan(paths: &Paths, p: &PhpSetParams) -> Result<Change> {
    check_range("memory_mb", p.memory_mb, 16, 65_536)?;
    check_range("upload_mb", p.upload_mb, 1, 16_384)?;
    check_range("max_seconds", p.max_seconds, 0, 86_400)?;
    let pool = sites::pool_by_name(paths, &format!("{POOL_PREFIX}{}", p.php))?;
    let mut settings = settings(paths, minor(&pool))?;
    settings.memory_mb = p.memory_mb.or(settings.memory_mb);
    settings.upload_mb = p.upload_mb.or(settings.upload_mb);
    settings.max_seconds = p.max_seconds.or(settings.max_seconds);
    let installed = installed_extensions(paths, &pool);
    let mut new = Vec::new();
    for (name, on) in &p.extensions {
        if !is_extension_name(name) {
            return Err(InstallError::Invalid(format!(
                "`{name}` is not the name of a PHP extension"
            )));
        }
        if *on && !installed.contains_key(name) {
            let tool = extension_tool(minor(&pool), name);
            installer::install(paths, &tool, None).map_err(|e| match e {
                InstallError::NotFound(_) => InstallError::NotFound(format!(
                    "PHP {} has no extension `{name}`, and the registry has none to install",
                    pool.version
                )),
                e => e,
            })?;
        }
        if *on && !(installed.contains_key(name) && is_on(&settings, name)) {
            new.push(name.clone());
        }
        settings.extensions.insert(name.clone(), *on);
    }
    Ok(Change {
        pool,
        settings,
        new,
    })
}

/// Let PHP load the extensions the change turns on. One that does not load
/// would only be a warning in every page.
pub(crate) async fn check(paths: &Paths, change: &Change) -> Result<()> {
    if change.new.is_empty() {
        return Ok(());
    }
    let pool = &change.pool;
    let program = find_executable(&pool.version_dir, "php-cgi").ok_or_else(|| {
        InstallError::NotFound(format!("PHP {} has no php-cgi executable", pool.version))
    })?;
    let failed = |e: std::io::Error| InstallError::Failed(format!("trying the extensions: {e}"));
    let dir = tempfile::tempdir().map_err(failed)?;
    let ini = dir.path().join("php.ini");
    write(&ini, &managed_ini(paths, pool, &change.settings))?;
    let mut cmd = tokio::process::Command::new(program);
    cmd.arg("-c")
        .arg(&ini)
        .args(["-d", "html_errors=0", "-m"])
        .env("PHP_INI_SCAN_DIR", conf_d(paths, pool))
        .env(PHP_DIR_ENV, &pool.version_dir)
        .current_dir(dir.path())
        .stdin(std::process::Stdio::null());
    crate::process::prepare(&mut cmd);
    let out = tokio::time::timeout(CHECK_TIMEOUT, cmd.output())
        .await
        .map_err(|_| InstallError::Failed("PHP did not answer with the new extensions".into()))?
        .map_err(failed)?;
    let said = [out.stdout, out.stderr].concat();
    let said = String::from_utf8_lossy(&said);
    match change.new.iter().find(|name| !is_loaded(&said, name)) {
        None => Ok(()),
        Some(name) => Err(InstallError::Failed(format!(
            "nothing changed: PHP {} does not load {name}: {}",
            pool.version,
            complaint(&said, name)
        ))),
    }
}

/// Whether `php -m` lists the extension.
fn is_loaded(said: &str, extension: &str) -> bool {
    let module = match extension {
        "opcache" => "Zend OPcache",
        // One file per version of the program it talks to: `oci8_19`.
        e => e
            .rsplit_once('_')
            .filter(|(_, n)| n.bytes().all(|b| b.is_ascii_digit()))
            .map_or(e, |(module, _)| module),
    };
    said.lines()
        .map(str::trim)
        .any(|l| l.eq_ignore_ascii_case(module))
}

/// What PHP says about an extension that it does not load.
fn complaint<'a>(said: &'a str, extension: &str) -> &'a str {
    let warnings = || {
        said.lines().map(str::trim).filter(|l| {
            l.contains("Warning") || l.contains("Failed loading") || l.contains("Error")
        })
    };
    warnings()
        .find(|l| l.contains(extension))
        .or_else(|| warnings().next())
        .unwrap_or("it gives no reason")
}

/// Save a change and write the `php.ini` from it.
pub(crate) fn save(paths: &Paths, change: &Change) -> Result<()> {
    let (minor, s) = (minor(&change.pool), &change.settings);
    crate::settings::edit(&paths.config_file(), |doc| {
        let bad =
            |what: &str| InstallError::Invalid(format!("`{what}` in config.toml must be a table"));
        let mut table = doc.as_table_mut() as &mut dyn toml_edit::TableLike;
        for key in ["php", "versions", minor] {
            table = table
                .entry(key)
                .or_insert_with(|| {
                    let mut t = toml_edit::Table::new();
                    t.set_implicit(key != minor);
                    toml_edit::Item::Table(t)
                })
                .as_table_like_mut()
                .ok_or_else(|| bad(key))?;
        }
        for (key, value) in [
            ("memory_mb", s.memory_mb),
            ("upload_mb", s.upload_mb),
            ("max_seconds", s.max_seconds),
        ] {
            if let Some(v) = value {
                table.insert(key, toml_edit::value(i64::from(v)));
            }
        }
        if !s.extensions.is_empty() {
            let mut all = toml_edit::InlineTable::new();
            for (name, on) in &s.extensions {
                all.insert(name, (*on).into());
            }
            table.insert("extensions", toml_edit::value(all));
        }
        Ok(())
    })?;
    write_ini(paths, &change.pool)?;
    info!(php = minor, "PHP settings");
    Ok(())
}

/// Why a version of `tool` cannot be removed: PHP loads its extension.
pub(crate) fn extension_in_use(paths: &Paths, tool: &str, version: &str) -> Option<String> {
    let (minor, name) = tool.strip_prefix(POOL_PREFIX)?.split_once('-')?;
    let pool = sites::pool_by_name(paths, &format!("{POOL_PREFIX}{minor}")).ok()?;
    let dir = paths.versions_dir().join(tool).join(version);
    let loads = installed_extensions(paths, &pool)
        .get(name)
        .is_some_and(|file| Path::new(file).starts_with(slashes(&dir.to_string_lossy())));
    let on = loads && settings(paths, minor).is_ok_and(|s| is_on(&s, name));
    on.then(|| {
        format!("PHP {minor} uses {name}; turn it off first with `jve php {minor} --off {name}`")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library(name: &str) -> String {
        if cfg!(windows) {
            format!("php_{name}.dll")
        } else {
            format!("{name}.so")
        }
    }

    /// PHP 8.4.2 that ships curl, intl and opcache, and Xdebug as a tool.
    fn home() -> (tempfile::TempDir, Paths, Pool) {
        let tmp = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(tmp.path());
        fs::create_dir_all(paths.config_dir()).expect("config");
        let ext = paths.versions_dir().join("php/8.4.2/ext");
        fs::create_dir_all(&ext).expect("ext");
        for name in ["curl", "intl", "opcache", "zend_test"] {
            fs::write(ext.join(library(name)), "").expect("extension");
        }
        for version in ["3.9.0", "3.10.1"] {
            let dir = paths.versions_dir().join("php-8.4-xdebug").join(version);
            fs::create_dir_all(&dir).expect("xdebug");
            // Named like the files the project publishes.
            let file = library(&format!("xdebug-{version}-8.4-nts-vs17-x86_64"));
            fs::write(dir.join(file), "").expect("xdebug");
        }
        let pool = sites::pool_by_name(&paths, "php-8.4").expect("pool");
        (tmp, paths, pool)
    }

    fn set(extensions: &[(&str, bool)]) -> PhpSetParams {
        PhpSetParams {
            php: "8.4".into(),
            extensions: extensions
                .iter()
                .map(|(n, on)| ((*n).to_owned(), *on))
                .collect(),
            ..PhpSetParams::default()
        }
    }

    #[test]
    fn settings_reach_the_ini() {
        let (_tmp, paths, pool) = home();
        write_all(&paths);
        let ini = state_dir(&paths, "php-8.4").join("php.ini");
        let text = fs::read_to_string(&ini).expect("ini");
        assert!(text.contains("memory_limit = 512M"), "{text}");
        assert!(text.contains("extension = \"curl\""), "{text}");
        assert!(!text.contains("opcache"), "off by default: {text}");
        assert!(!text.contains("xdebug"), "off by default: {text}");

        let p = PhpSetParams {
            memory_mb: Some(1024),
            upload_mb: Some(300),
            max_seconds: Some(0),
            ..set(&[("intl", false), ("xdebug", true)])
        };
        let change = plan(&paths, &p).expect("plan");
        assert_eq!(change.new, ["xdebug"]);
        save(&paths, &change).expect("save");
        let text = fs::read_to_string(&ini).expect("ini");
        assert!(text.contains("memory_limit = 1024M"), "{text}");
        assert!(text.contains("upload_max_filesize = 300M"), "{text}");
        assert!(text.contains("post_max_size = 308M"), "{text}");
        assert!(text.contains("max_execution_time = 0"), "{text}");
        assert!(!text.contains("intl"), "{text}");
        let load = text
            .lines()
            .find(|l| l.starts_with("zend_extension"))
            .expect("xdebug");
        assert!(load.contains("/3.10.1/"), "the newest one: {load}");
        assert!(text.contains("xdebug.start_with_request = trigger"));

        // Only what is named changes, and the file stays easy to read.
        save(
            &paths,
            &plan(&paths, &set(&[("curl", false)])).expect("plan"),
        )
        .expect("save");
        let config = fs::read_to_string(paths.config_file()).expect("config");
        assert_eq!(
            config.trim(),
            "[php.versions.\"8.4\"]\nmemory_mb = 1024\nupload_mb = 300\nmax_seconds = 0\n\
             extensions = { curl = false, intl = false, xdebug = true }"
        );
        let info = info(&paths, &pool).expect("info");
        assert_eq!((info.memory_mb, info.max_seconds), (1024, 0));
        let on: Vec<_> = info
            .extensions
            .iter()
            .map(|e| (e.name.as_str(), e.on, e.installed))
            .collect();
        assert_eq!(
            on,
            [
                ("curl", false, true),
                ("intl", false, true),
                ("opcache", false, true),
                ("xdebug", true, true)
            ]
        );
        assert!(text.contains("extension_dir = \"${JAVAL_ENV_PHP_DIR}/ext\""));
        assert!(extension_in_use(&paths, "php-8.4-xdebug", "3.10.1").is_some());
        assert!(extension_in_use(&paths, "php-8.4-xdebug", "3.9.0").is_none());
        assert!(extension_in_use(&paths, "php", "8.4.2").is_none());
        // Its PHP is gone, so nothing uses it.
        fs::remove_dir_all(&pool.version_dir).expect("remove");
        assert!(extension_in_use(&paths, "php-8.4-xdebug", "3.10.1").is_none());
    }

    #[test]
    fn bad_values_are_refused() {
        let (_tmp, paths, _) = home();
        let bad = |p: PhpSetParams| plan(&paths, &p).err().expect("refused").to_string();
        let limit = PhpSetParams {
            memory_mb: Some(1),
            ..set(&[])
        };
        assert!(bad(limit).contains("memory_mb must be from 16"));
        assert!(bad(set(&[("../x", true)])).contains("not the name"));
        assert!(bad(set(&[("x\"\nfoo", true)])).contains("not the name"));
        let other = PhpSetParams {
            php: "8.1".into(),
            ..set(&[])
        };
        assert!(bad(other).contains("8.1 is not installed"));
        assert!(!paths.config_file().exists(), "nothing saved");
    }

    #[test]
    fn finds_what_php_does_not_load() {
        let said = "Warning: PHP Startup: Unable to load dynamic library 'pdo_pgsql' (tried: a)\n\
             Warning: PHP Startup: redis: Unable to initialize module\n\
             [PHP Modules]\npgsql\nPDO_Firebird\noci8\n\n[Zend Modules]\nXdebug\nZend OPcache\n";
        // Another extension's trouble does not stop this one.
        for on in ["pgsql", "pdo_firebird", "oci8_19", "xdebug", "opcache"] {
            assert!(is_loaded(said, on), "{on}");
        }
        assert!(!is_loaded(said, "pdo_pgsql"));
        assert!(!is_loaded(said, "redis"));
        assert!(complaint(said, "redis").contains("redis: Unable to initialize"));
        assert_eq!(complaint("[PHP Modules]\n", "redis"), "it gives no reason");
    }
}
