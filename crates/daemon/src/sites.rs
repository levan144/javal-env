//! Sites and the PHP pools that serve them.
//!
//! Site files under `<config>/sites/` are the source of truth. From them the
//! daemon writes one Nginx `server` block per site and runs one php-cgi pool
//! per PHP minor version that some site uses. A pool is N plain php-cgi
//! processes (`php-8.3-w1` ... in the supervisor), each on its own port, with
//! Nginx balancing between them. Windows has no PHP-FPM and php-cgi cannot
//! fork workers there, so this is the same shape on every platform.

use std::fs;
use std::path::{Path, PathBuf};

use javal_env_core::config::Config;
use javal_env_core::framework;
use javal_env_core::paths::Paths;
use javal_env_core::resolve::find_executable;
use javal_env_core::rpc::{
    SiteAddParams, SiteConfig, SiteDetected, SiteInfo, SiteRulesParams, SiteUpdateParams,
};
use javal_env_core::site::{
    self, Layout, Listen, Rules, Site, SiteError, TlsFiles, apache_balancer, apache_vhost,
    nginx_server, nginx_upstream, pool_name, pool_port, slashes,
};
use javal_env_core::version::{Version, VersionRequest, best_match, installed_versions};

use crate::installer::InstallError;
use crate::modules;
use crate::php;
use crate::phpmyadmin;
use crate::services::{log_path, state_dir};
use crate::supervisor::ServiceSpec;
use crate::tls;

type Result<T> = std::result::Result<T, InstallError>;

/// Prefix of every PHP pool service name.
pub const POOL_PREFIX: &str = "php-";

/// Files in a web server's `sites/` folder that the daemon owns. Anything
/// else there is the user's and is left alone.
const SITE_FILE_PREFIX: &str = "site-";
const UPSTREAMS_FILE: &str = "_php-upstreams.conf";

fn site_err(e: SiteError) -> InstallError {
    match e {
        SiteError::Invalid(m) => InstallError::Invalid(m),
        other => InstallError::Failed(other.to_string()),
    }
}

/// The user's sites, from their files.
fn user_sites(paths: &Paths) -> Result<Vec<Site>> {
    site::load_all(&site::sites_dir(paths)).map_err(site_err)
}

/// Every site: the user's, plus built-in ones (phpMyAdmin) whose name and
/// domain no user site takes. Sorted by name.
pub fn load_sites(paths: &Paths) -> Result<Vec<Site>> {
    let mut all = user_sites(paths)?;
    if let Some(b) = phpmyadmin::site(paths)
        && !all
            .iter()
            .any(|s| s.name == b.name || s.domain() == b.domain())
    {
        all.push(b);
        all.sort_by(|a, b| a.name.cmp(&b.name));
    }
    Ok(all)
}

/// Whether the PHP module is on.
fn php_on(paths: &Paths) -> bool {
    Config::load(&paths.config_file())
        .map(|c| c.enabled_modules().iter().any(|m| m == "ge.javal.env.php"))
        .unwrap_or(false)
}

/// PHP versions that can serve sites: none while the PHP module is off, so
/// sites then get the "no PHP" config (503) instead of a dead pool (502).
fn installed_php(paths: &Paths) -> Result<Vec<String>> {
    if !php_on(paths) {
        return Ok(Vec::new());
    }
    all_installed_php(paths)
}

fn all_installed_php(paths: &Paths) -> Result<Vec<String>> {
    installed_versions(&paths.versions_dir(), "php")
        .map_err(|e| InstallError::Failed(format!("reading installed PHP versions: {e}")))
}

/// A php-cgi pool: one PHP minor version, its newest installed patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pool {
    /// `php-8.3`
    pub name: String,
    /// Exact version that runs, e.g. `8.3.14`.
    pub version: String,
    pub version_dir: PathBuf,
    pub ports: Vec<u16>,
}

impl Pool {
    /// Supervisor name of worker `i` (0-based).
    pub fn worker(&self, i: usize) -> String {
        worker_name(&self.name, i)
    }

    pub fn workers(&self) -> Vec<String> {
        (0..self.ports.len()).map(|i| self.worker(i)).collect()
    }
}

pub fn worker_name(pool: &str, i: usize) -> String {
    format!("{pool}-w{}", i + 1)
}

/// The pool a supervisor name belongs to (`php-8.3-w2` gives `php-8.3`).
pub fn pool_of_worker(name: &str) -> Option<&str> {
    let (pool, n) = name.rsplit_once("-w")?;
    (pool.starts_with(POOL_PREFIX) && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .then_some(pool)
}

/// Pool for an installed PHP version: the newest patch of its minor.
fn pool_for(paths: &Paths, v: &Version, installed: &[String], workers: u16) -> Option<Pool> {
    let name = pool_name(v);
    let minor = Version::parse(name.strip_prefix(POOL_PREFIX)?)?;
    let newest = best_match(
        &VersionRequest::Prefix(minor),
        installed.iter().map(String::as_str),
    )?;
    let version = installed
        .iter()
        .find(|s| Version::parse(s).as_ref() == Some(&newest))?
        .clone();
    let ports = (0..workers)
        .map(|w| pool_port(&newest, w))
        .collect::<Option<Vec<u16>>>()?;
    Some(Pool {
        name,
        version_dir: paths.versions_dir().join("php").join(&version),
        version,
        ports,
    })
}

fn workers(paths: &Paths) -> Result<u16> {
    Config::load(&paths.config_file())
        .map(|c| c.php_workers())
        .map_err(|e| InstallError::Invalid(e.to_string()))
}

/// The pool that would serve `site`, if its PHP version is installed.
fn site_pool(paths: &Paths, site: &Site, installed: &[String], n: u16) -> Option<Pool> {
    let request = site.php_request()?;
    let v = best_match(&request, installed.iter().map(String::as_str))?;
    pool_for(paths, &v, installed, n)
}

/// Every site server, for [`needed_pools`] when the caller does not care
/// which ones run.
pub fn all_servers() -> Vec<String> {
    site::SERVERS.iter().map(|s| (*s).to_owned()).collect()
}

/// Pools that the sites of the given web servers need, sorted by name.
pub fn needed_pools(paths: &Paths, servers: &[String]) -> Result<Vec<Pool>> {
    let installed = installed_php(paths)?;
    let n = workers(paths)?;
    let mut pools: Vec<Pool> = load_sites(paths)?
        .iter()
        .filter(|s| s.has_files() && servers.iter().any(|x| x == s.server()))
        .filter_map(|s| site_pool(paths, s, &installed, n))
        .collect();
    pools.sort_by(|a, b| a.name.cmp(&b.name));
    pools.dedup_by(|a, b| a.name == b.name);
    Ok(pools)
}

/// The pool of every installed PHP minor version, newest first.
pub fn all_pools(paths: &Paths) -> Result<Vec<Pool>> {
    let installed = all_installed_php(paths)?;
    let n = workers(paths)?;
    let mut minors: Vec<Version> = installed.iter().filter_map(|v| Version::parse(v)).collect();
    minors.sort_by(|a, b| b.cmp(a));
    minors.dedup_by_key(|v| pool_name(v));
    Ok(minors
        .iter()
        .filter_map(|v| pool_for(paths, v, &installed, n))
        .collect())
}

/// Pool by service name (`php-8.3`), whether or not a site needs it.
pub fn pool_by_name(paths: &Paths, name: &str) -> Result<Pool> {
    let not_found = || InstallError::NotFound(format!("unknown service `{name}`"));
    let minor = name
        .strip_prefix(POOL_PREFIX)
        .and_then(Version::parse)
        .filter(|v| v.parts().len() == 2)
        .ok_or_else(not_found)?;
    // The caller checks the module and says so if it is off.
    let installed = all_installed_php(paths)?;
    pool_for(paths, &minor, &installed, workers(paths)?).ok_or_else(|| {
        InstallError::NotFound(format!(
            "PHP {} is not installed; try `jve install php {}`",
            minor, minor
        ))
    })
}

fn info(site: &Site, installed: &[String], paths: &Paths, n: u16, layout: Layout) -> SiteInfo {
    let mut warnings = Vec::new();
    if let Some(root) = &site.root
        && !root.is_dir()
    {
        warnings.push(format!("folder {} does not exist", root.display()));
    }
    if layout == Layout::Direct && (site.is_app() || !site.routes.is_empty()) {
        warnings.push(
            "the front proxy is off, so this site's proxy port and path rules are not \
             served; turn it on with `jve settings --front-proxy on`"
                .to_owned(),
        );
    }
    let pool = site_pool(paths, site, installed, n);
    if let (Some(php), None) = (&site.php, &pool) {
        warnings.push(if php_on(paths) {
            format!(
                "PHP {php} is not installed, so .php files answer 503; try `jve install php {php}`"
            )
        } else {
            "the PHP module is off, so .php files answer 503; try `jve enable php`".to_owned()
        });
    }
    if site.has_files()
        && let Some(w) = server_missing(paths, site.server())
    {
        warnings.push(w);
    }
    let project = site.root.as_deref().map(framework::detect);
    SiteInfo {
        folder: project
            .as_ref()
            .map(|p| p.folder.display().to_string())
            .unwrap_or_default(),
        project: project.and_then(|p| p.framework()).map(str::to_owned),
        name: site.name.clone(),
        server: if site.is_app() {
            "app".to_owned()
        } else {
            site.server().to_owned()
        },
        url: site.url(layout),
        https_url: site.https_url(layout),
        domain: site.domain(),
        root: site
            .root
            .as_ref()
            .map(|r| r.display().to_string())
            .unwrap_or_default(),
        proxy: site.proxy,
        routes: site.routes.clone(),
        php: site.php.clone(),
        php_version: pool.as_ref().map(|p| p.version.clone()),
        pool: pool.map(|p| p.name),
        warnings,
        module: phpmyadmin::is_builtin(paths, site).then(|| phpmyadmin::MODULE.to_owned()),
    }
}

/// Why `server` cannot serve sites yet (module off or not installed), if so.
/// Nginx is on by default, so this mostly speaks about Apache.
fn server_missing(paths: &Paths, server: &str) -> Option<String> {
    let enabled = javal_env_core::config::Config::load(&paths.config_file())
        .map(|c| c.enabled_modules())
        .ok()?;
    if !enabled
        .iter()
        .any(|m| m == &format!("ge.javal.env.{server}"))
    {
        return Some(format!(
            "the {server} module is off, so this site is not served; try `jve enable {server}`"
        ));
    }
    match installed_versions(&paths.versions_dir(), server) {
        Ok(v) if v.is_empty() => Some(format!(
            "{server} is not installed, so this site is not served; try `jve install {server}`"
        )),
        _ => None,
    }
}

pub fn list(paths: &Paths) -> Result<Vec<SiteInfo>> {
    let installed = installed_php(paths)?;
    let n = workers(paths)?;
    let layout = crate::services::site_layout(paths)?;
    Ok(load_sites(paths)?
        .iter()
        .map(|s| info(s, &installed, paths, n, layout))
        .collect())
}

/// Validate and save a site (adding or replacing it). A replaced site keeps
/// its path rules unless `p.routes` is given.
pub fn add(paths: &Paths, p: SiteAddParams) -> Result<SiteInfo> {
    let name = p.name.trim().to_owned();
    let existing = user_sites(paths)?;
    let routes = match p.routes {
        Some(r) => r,
        None => existing
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.routes.clone())
            .unwrap_or_default(),
    };
    let site = Site {
        name,
        domain: p.domain.as_deref().and_then(domain_field),
        root: Some(p.root.trim())
            .filter(|r| !r.is_empty())
            .map(PathBuf::from),
        php: p.php.as_deref().and_then(php_field),
        server: p.server.as_deref().and_then(server_field),
        proxy: p.proxy,
        routes,
    };
    check_and_save(paths, &existing, None, &site)
}

/// The PHP pool a new site would use, or why it cannot be added. Unlike
/// [`add`] it never replaces a site.
pub fn check_new(paths: &Paths, p: &SiteAddParams) -> Result<Pool> {
    let site = Site {
        name: p.name.clone(),
        domain: None,
        root: Some(PathBuf::from(&p.root)),
        php: p.php.as_deref().and_then(php_field),
        server: p.server.as_deref().and_then(server_field),
        proxy: None,
        routes: Vec::new(),
    };
    refuse_taken(paths, &site.name)?;
    let installed = check(paths, &user_sites(paths)?, None, &site)?;
    site_pool(paths, &site, &installed, workers(paths)?)
        .ok_or_else(|| InstallError::Invalid("a new project needs PHP".into()))
}

fn refuse_taken(paths: &Paths, name: &str) -> Result<()> {
    if load_sites(paths)?.iter().any(|s| s.name == name) {
        return Err(InstallError::Invalid(format!(
            "there is already a site `{name}`; choose another name"
        )));
    }
    Ok(())
}

/// [`add`] for a site that must be new.
pub fn add_new(paths: &Paths, p: SiteAddParams) -> Result<SiteInfo> {
    refuse_taken(paths, p.name.trim())?;
    add(paths, p)
}

/// What `folder` holds and how to add it as a site.
pub fn detect(folder: &str) -> Result<SiteDetected> {
    let dir = Path::new(folder.trim());
    if !dir.is_absolute() || !dir.is_dir() {
        return Err(InstallError::Invalid(format!(
            "folder {} does not exist or is not a full path",
            dir.display()
        )));
    }
    let p = framework::detect(dir);
    Ok(SiteDetected {
        name: framework::site_name(&p.folder),
        folder: p.folder.display().to_string(),
        root: p.root.display().to_string(),
        kind: p.kind.map(str::to_owned),
        label: p.label.map(str::to_owned),
        php: p.php,
        port: p.port,
    })
}

/// Change the given fields of one of the user's sites.
pub fn update(paths: &Paths, p: SiteUpdateParams) -> Result<SiteInfo> {
    let existing = user_sites(paths)?;
    let old = user_site(paths, &existing, &p.name)?;
    if old.is_app() && (p.root.is_some() || p.php.is_some() || p.server.is_some()) {
        return Err(InstallError::Invalid(format!(
            "`{}` is an app on port {}; only its port and domain can change",
            old.name,
            old.proxy.unwrap_or_default()
        )));
    }
    if !old.is_app() && p.proxy.is_some() {
        return Err(InstallError::Invalid(format!(
            "`{}` serves a folder; add it again with a proxy port to make it an app site",
            old.name
        )));
    }
    let mut site = old.clone();
    if let Some(root) = &p.root {
        site.root = Some(PathBuf::from(root.trim()));
    }
    if let Some(domain) = &p.domain {
        site.domain = domain_field(domain);
    }
    if let Some(php) = &p.php {
        site.php = php_field(php);
    }
    if let Some(server) = &p.server {
        site.server = server_field(server);
    }
    if p.proxy.is_some() {
        site.proxy = p.proxy;
    }
    check_and_save(paths, &existing, Some(old), &site)
}

/// `domain` as stored; none for the default.
fn domain_field(s: &str) -> Option<String> {
    Some(s.trim().to_ascii_lowercase()).filter(|d| !d.is_empty())
}

/// `php` as stored; none serves static files only.
fn php_field(s: &str) -> Option<String> {
    Some(s.trim().to_owned()).filter(|s| !s.is_empty())
}

/// `server` as stored; none for the default one.
fn server_field(s: &str) -> Option<String> {
    Some(s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty() && s != site::SERVERS[0])
}

/// Save `site` if it can be served. What it has in common with `old` is not
/// held against it: a site whose PHP version was removed can still move to
/// another web server.
fn check_and_save(
    paths: &Paths,
    existing: &[Site],
    old: Option<&Site>,
    site: &Site,
) -> Result<SiteInfo> {
    let installed = check(paths, existing, old, site)?;
    save(&site::sites_dir(paths), site)?;
    let layout = crate::services::site_layout(paths)?;
    Ok(info(site, &installed, paths, workers(paths)?, layout))
}

/// Whether `site` may be saved; the installed PHP versions if so.
fn check(paths: &Paths, existing: &[Site], old: Option<&Site>, site: &Site) -> Result<Vec<String>> {
    site.validate().map_err(site_err)?;
    let new_root = old.is_none_or(|o| o.root != site.root);
    let new_server = old.is_none_or(|o| o.server() != site.server());
    if let Some(root) = &site.root {
        // Apache hands php-cgi the file path URL-encoded and the config
        // decodes it, so a literal `%` in the folder cannot survive. Checked
        // only on a change: a site saved before stays loadable.
        if (new_root || new_server)
            && site.server() == "apache"
            && root.to_string_lossy().contains('%')
        {
            return Err(InstallError::Invalid(format!(
                "folder {} contains `%`, which Apache sites cannot use; serve it with Nginx",
                root.display()
            )));
        }
        if new_root && !root.is_dir() {
            return Err(InstallError::Invalid(format!(
                "folder {} does not exist",
                root.display()
            )));
        }
    }
    // Built-in sites give way to the user's, so only theirs can clash.
    let domain = site.domain();
    if let Some(other) = existing
        .iter()
        .find(|s| s.name != site.name && s.domain() == domain)
    {
        return Err(InstallError::Invalid(format!(
            "site `{}` already uses {domain}",
            other.name
        )));
    }
    let installed = installed_php(paths)?;
    let n = workers(paths)?;
    if let Some(php) = &site.php
        && old.is_none_or(|o| o.php != site.php)
    {
        modules::require_enabled(paths, "php")?;
        if site_pool(paths, site, &installed, n).is_none() {
            return Err(InstallError::NotFound(format!(
                "PHP {php} is not installed; try `jve install php {php}`"
            )));
        }
    }
    Ok(installed)
}

/// The user's site `name` among `sites`.
fn user_site<'a>(paths: &Paths, sites: &'a [Site], name: &str) -> Result<&'a Site> {
    sites.iter().find(|s| s.name == name).ok_or_else(|| {
        let builtin = load_sites(paths)
            .map(|all| all.iter().any(|s| s.name == name))
            .unwrap_or(false);
        if builtin {
            InstallError::Invalid(format!(
                "`{name}` is built in and cannot be changed; add a site of your own instead"
            ))
        } else {
            InstallError::NotFound(format!("no site named `{name}`"))
        }
    })
}

/// Replace the path rules of one of the user's sites.
pub fn set_routes(paths: &Paths, name: &str, routes: Vec<site::PathRoute>) -> Result<SiteInfo> {
    let mut site = user_site(paths, &user_sites(paths)?, name)?.clone();
    site.routes = routes;
    site.validate().map_err(site_err)?;
    save(&site::sites_dir(paths), &site)?;
    let installed = installed_php(paths)?;
    let n = workers(paths)?;
    let layout = crate::services::site_layout(paths)?;
    Ok(info(&site, &installed, paths, n, layout))
}

/// The user's site `name`, which a web server serves, and its rules file.
fn site_rules(paths: &Paths, name: &str) -> Result<(Site, PathBuf)> {
    let site = user_site(paths, &user_sites(paths)?, name)?.clone();
    if !site.has_files() {
        return Err(InstallError::Invalid(format!(
            "`{name}` goes to an app of yours, so it has no web server config"
        )));
    }
    let path = site::rules_file(&site::sites_dir(paths), name, site.server());
    Ok((site, path))
}

fn read_if_there(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(InstallError::Failed(format!(
            "reading {}: {e}",
            path.display()
        ))),
    }
}

fn as_text(bytes: Option<Vec<u8>>) -> String {
    String::from_utf8_lossy(&bytes.unwrap_or_default()).into_owned()
}

/// The web server config of one of the user's sites.
pub fn config(paths: &Paths, name: &str) -> Result<SiteConfig> {
    let (site, path) = site_rules(paths, name)?;
    let text = |path: &Path| read_if_there(path).map(as_text);
    let whole = crate::services::state_dir(paths, site.server())
        .join("sites")
        .join(format!("{SITE_FILE_PREFIX}{name}.conf"));
    Ok(SiteConfig {
        name: site.name.clone(),
        server: site.server().to_owned(),
        rules: text(&path)?,
        path: path.display().to_string(),
        file: text(&whole)?,
        warnings: Vec::new(),
    })
}

/// Rules that [`write_rules`] replaced, to put back when the server refuses
/// the new ones.
#[derive(Debug)]
pub struct OldRules {
    pub server: String,
    path: PathBuf,
    bytes: Option<Vec<u8>>,
}

impl OldRules {
    pub fn put_back(&self) -> Result<()> {
        write_or_remove(&self.path, self.bytes.as_deref())
    }
}

/// Replace the user's own rules of a site; blank text removes them.
pub fn write_rules(paths: &Paths, p: &SiteRulesParams) -> Result<OldRules> {
    let name = &p.name;
    let (site, path) = site_rules(paths, name)?;
    let server = site.server();
    if let Some(s) = p.server.as_deref().filter(|s| *s != server) {
        return Err(InstallError::Invalid(format!(
            "`{name}` runs on {server} now, and these rules are for {s}"
        )));
    }
    let old = OldRules {
        server: server.to_owned(),
        bytes: read_if_there(&path)?,
        path,
    };
    if p.was
        .as_ref()
        .is_some_and(|w| *w != as_text(old.bytes.clone()))
    {
        return Err(InstallError::Invalid(format!(
            "the rules of `{name}` were changed elsewhere since you opened them"
        )));
    }
    // Windows PowerShell starts UTF-8 files with a mark that no server reads.
    let rules = p.rules.trim_start_matches('\u{feff}');
    let new = (!rules.trim().is_empty()).then(|| {
        let mut s = rules.trim_end().to_owned();
        s.push('\n');
        s
    });
    write_or_remove(&old.path, new.as_deref().map(str::as_bytes))?;
    Ok(old)
}

/// Write `bytes` to `path` atomically; none removes the file.
fn write_or_remove(path: &Path, bytes: Option<&[u8]>) -> Result<()> {
    let fail = |e: std::io::Error| InstallError::Failed(format!("{}: {e}", path.display()));
    match bytes {
        Some(b) => {
            let tmp = path.with_extension("conf.tmp");
            fs::write(&tmp, b).map_err(fail)?;
            fs::rename(&tmp, path).map_err(fail)
        }
        None => match fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(fail(e)),
            _ => Ok(()),
        },
    }
}

/// Write `site` (validated) atomically.
fn save(dir: &Path, site: &Site) -> Result<()> {
    site.validate().map_err(site_err)?;
    let fail = |path: &Path| {
        let path = path.display().to_string();
        move |e: std::io::Error| InstallError::Failed(format!("writing {path}: {e}"))
    };
    fs::create_dir_all(dir).map_err(fail(dir))?;
    let text = toml::to_string(site).map_err(|e| InstallError::Failed(e.to_string()))?;
    let path = site::site_file(dir, &site.name);
    let tmp = dir.join(format!(".{}.toml.tmp", site.name));
    fs::write(&tmp, text).map_err(fail(&tmp))?;
    fs::rename(&tmp, &path).map_err(fail(&path))
}

pub fn remove(paths: &Paths, name: &str) -> Result<()> {
    if !site::is_valid_name(name) {
        return Err(InstallError::NotFound(format!("no site named `{name}`")));
    }
    let dir = site::sites_dir(paths);
    let path = site::site_file(&dir, name);
    match fs::remove_file(&path) {
        Ok(()) => {
            // Its rules go too, or a new site with this name would get them.
            for server in site::SERVERS {
                let _ = fs::remove_file(site::rules_file(&dir, name, server));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if load_sites(paths)?
                .iter()
                .any(|s| phpmyadmin::is_builtin(paths, s) && s.name == name)
            {
                return Err(InstallError::Invalid(format!(
                    "`{name}` is built in; turn it off with `jve disable {name}`"
                )));
            }
            Err(InstallError::NotFound(format!("no site named `{name}`")))
        }
        Err(e) => Err(InstallError::Failed(format!(
            "removing {}: {e}",
            path.display()
        ))),
    }
}

/// What [`render_sites`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    /// Whether the sites listen on HTTPS (asked for, and certificates worked).
    pub https: bool,
    /// Problems worth showing; none of them took the sites down.
    pub warnings: Vec<String>,
}

/// Write the config of every site that `server` (`nginx` or `apache`)
/// serves into `<server state>/sites/`, replacing the files written before.
/// With `https`, sites also listen on the HTTPS port with certificates from
/// the local CA. Behind the front proxy (`Layout::Proxied`) sites listen on
/// the server's internal ports, and `https` only matters to a server that
/// speaks TLS there too (`site::backend_tls`). A TLS failure never takes HTTP down: the sites are written
/// HTTP-only and the problem is returned.
pub fn render_sites(
    paths: &Paths,
    server: &str,
    server_state: &Path,
    server_version: &Path,
    layout: Layout,
    https: bool,
) -> Result<Rendered> {
    let https = https && (layout == Layout::Direct || site::backend_tls(server));
    let dir = server_state.join("sites");
    let io = |what: &Path| {
        let what = what.display().to_string();
        move |e: std::io::Error| InstallError::Failed(format!("{what}: {e}"))
    };
    let all = load_sites(paths)?;
    let mut warnings = Vec::new();
    let https = https && {
        // Certificates for every name, so switching server needs no new one.
        match tls::ensure(paths, &crate::web::local_names(paths)?) {
            Ok(notes) => {
                warnings.extend(notes);
                true
            }
            Err(e) => {
                warnings.push(format!("HTTPS is off: {e}"));
                // Behind the proxy the running server keeps its HTTPS port,
                // and the shared certificate made earlier still does there.
                let (crt, key) = tls::default_cert_files(paths);
                layout == Layout::Proxied && crt.is_file() && key.is_file()
            }
        }
    };
    fs::create_dir_all(&dir).map_err(io(&dir))?;
    for entry in fs::read_dir(&dir).map_err(io(&dir))? {
        let path = entry.map_err(io(&dir))?.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name == UPSTREAMS_FILE || (name.starts_with(SITE_FILE_PREFIX) && name.ends_with(".conf"))
        {
            fs::remove_file(&path).map_err(io(&path))?;
        }
    }
    let installed = installed_php(paths)?;
    let n = workers(paths)?;
    let fastcgi_params = slashes(
        &server_version
            .join("conf")
            .join("fastcgi_params")
            .to_string_lossy(),
    );
    let mut upstreams = String::from("# Written by Javal Env; edits are lost.\n");
    let mut seen = Vec::new();
    for s in all.iter().filter(|s| s.has_files() && s.server() == server) {
        let pool = site_pool(paths, s, &installed, n);
        if let Some(p) = &pool
            && !seen.contains(&p.name)
        {
            upstreams.push_str(&match server {
                "apache" => apache_balancer(&p.name, &p.ports),
                _ => nginx_upstream(&p.name, &p.ports),
            });
            seen.push(p.name.clone());
        }
        let cert = https.then(|| {
            let (crt, key) = match layout {
                Layout::Direct => tls::cert_files(paths, &s.name),
                // Browsers get the site's own from the proxy, which does
                // not name the site when it connects here: one for all.
                Layout::Proxied => tls::default_cert_files(paths),
            };
            TlsFiles {
                cert: slashes(&crt.to_string_lossy()),
                key: slashes(&key.to_string_lossy()),
            }
        });
        if phpmyadmin::is_builtin(paths, s)
            && let Some(root) = &s.root
            && let Err(e) = phpmyadmin::write_config(paths, root)
        {
            warnings.push(format!("phpMyAdmin config not written: {}", e));
        }
        let pool = pool.as_ref().map(|p| p.name.as_str());
        let listen = match layout {
            Layout::Direct => Listen::Direct(cert.as_ref()),
            Layout::Proxied => Listen::Proxied(cert.as_ref()),
        };
        let rules = site::rules_file(&site::sites_dir(paths), &s.name, server);
        let rules = read_if_there(&rules)?.map(|text| Rules {
            path: slashes(&rules.to_string_lossy()),
            text: as_text(Some(text)),
        });
        let rules = rules.as_ref();
        let mut text = match server {
            "apache" => apache_vhost(s, pool, listen, rules),
            _ => nginx_server(s, pool, &fastcgi_params, listen, rules),
        };
        if phpmyadmin::is_builtin(paths, s) {
            text = text.replacen(
                &format!("from sites/{}.toml", s.name),
                &format!("for module {}", phpmyadmin::MODULE),
                1,
            );
        }
        let path = dir.join(format!("{SITE_FILE_PREFIX}{}.conf", s.name));
        fs::write(&path, text).map_err(io(&path))?;
    }
    let path = dir.join(UPSTREAMS_FILE);
    fs::write(&path, upstreams).map_err(io(&path))?;
    Ok(Rendered { https, warnings })
}

/// Specs for every worker of `pool`. Writes its `php.ini`, so a start always
/// has the current settings.
pub fn pool_specs(paths: &Paths, pool: &Pool) -> Result<Vec<ServiceSpec>> {
    let program = find_executable(&pool.version_dir, "php-cgi").ok_or_else(|| {
        InstallError::NotFound(format!("PHP {} has no php-cgi executable", pool.version))
    })?;
    let logs = paths.logs_dir();
    fs::create_dir_all(&logs)
        .map_err(|e| InstallError::Failed(format!("creating {}: {e}", logs.display())))?;
    let ini = php::write_ini(paths, pool)?;
    let conf_d = php::conf_d(paths, pool);
    let ini_arg = ini.to_string_lossy().into_owned();
    Ok(pool
        .ports
        .iter()
        .enumerate()
        .map(|(i, port)| ServiceSpec {
            idle_ports: Vec::new(),
            name: pool.worker(i),
            program: program.clone(),
            args: vec![
                "-b".into(),
                format!("127.0.0.1:{port}"),
                "-c".into(),
                ini_arg.clone(),
            ],
            env: vec![
                // Never exit after N requests; the supervisor would count
                // that as a crash.
                ("PHP_FCGI_MAX_REQUESTS".into(), "0".into()),
                // One process per port; the pool is the processes.
                ("PHP_FCGI_CHILDREN".into(), "0".into()),
                (
                    site::PHP_DIR_ENV.into(),
                    pool.version_dir.to_string_lossy().into_owned(),
                ),
                (
                    "PHP_INI_SCAN_DIR".into(),
                    conf_d.to_string_lossy().into_owned(),
                ),
            ],
            cwd: state_dir(paths, &pool.name),
            stop: None,
            ports: vec![*port],
            log: log_path(paths, &pool.name),
            version_dir: Some(pool.version_dir.clone()),
            stop_event: None,
            stop_timeout: None,
            outlive: None,
            after_stop: None,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn install_php(paths: &Paths, version: &str, exts: &[&str]) {
        let dir = paths.versions_dir().join("php").join(version);
        fs::create_dir_all(dir.join("ext")).expect("mkdir");
        fs::write(
            dir.join(format!("php-cgi{}", std::env::consts::EXE_SUFFIX)),
            b"",
        )
        .expect("exe");
        for e in exts {
            let file = if cfg!(windows) {
                format!("php_{e}.dll")
            } else {
                format!("{e}.so")
            };
            fs::write(dir.join("ext").join(file), b"").expect("ext");
        }
    }

    fn params(name: &str, root: &Path, php: Option<&str>) -> SiteAddParams {
        SiteAddParams {
            name: name.into(),
            root: root.display().to_string(),
            domain: None,
            php: php.map(str::to_owned),
            server: None,
            ..SiteAddParams::default()
        }
    }

    #[test]
    fn set_routes_saves_checked_rules() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        let www = dir.path().join("www");
        fs::create_dir_all(&www).expect("www");
        add(&paths, params("shop", &www, None)).expect("site");
        let rule = |path: &str, port| site::PathRoute {
            path: path.into(),
            port,
        };
        let info = set_routes(&paths, "shop", vec![rule("/socket", 6001)]).expect("set");
        assert_eq!(info.routes, vec![rule("/socket", 6001)]);
        let saved =
            fs::read_to_string(site::site_file(&site::sites_dir(&paths), "shop")).expect("file");
        assert!(
            saved.contains("[[routes]]") && saved.contains("6001"),
            "{saved}"
        );
        assert!(set_routes(&paths, "shop", vec![rule("/a b", 1)]).is_err());
        assert!(matches!(
            set_routes(&paths, "nope", Vec::new()),
            Err(InstallError::NotFound(_))
        ));
        // Re-adding keeps the rules; an explicit list replaces them.
        let again = add(&paths, params("shop", &www, None)).expect("again");
        assert_eq!(again.routes.len(), 1);
        let mut p = params("shop", &www, None);
        p.routes = Some(Vec::new());
        assert!(add(&paths, p).expect("clear").routes.is_empty());
    }

    #[test]
    fn update_changes_only_what_is_given() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        install_php(&paths, "8.3.14", &[]);
        install_php(&paths, "8.4.2", &[]);
        let (www, other) = (dir.path().join("www"), dir.path().join("50% off"));
        fs::create_dir_all(&www).expect("www");
        fs::create_dir_all(&other).expect("other");
        let mut p = params("shop", &www, Some("8.3"));
        p.domain = Some("store.test".into());
        p.routes = Some(vec![site::PathRoute {
            path: "/socket".into(),
            port: 6001,
        }]);
        add(&paths, p).expect("site");
        let change = |f: &dyn Fn(&mut SiteUpdateParams)| {
            let mut p = SiteUpdateParams {
                name: "shop".into(),
                ..SiteUpdateParams::default()
            };
            f(&mut p);
            update(&paths, p)
        };

        let s = change(&|p| p.php = Some("8.4".into())).expect("php");
        assert_eq!(s.php_version.as_deref(), Some("8.4.2"));
        assert_eq!((s.domain.as_str(), s.routes.len()), ("store.test", 1));
        assert_eq!(s.root, www.display().to_string());

        let s = change(&|p| p.server = Some("Apache".into())).expect("server");
        assert_eq!(
            (s.server.as_str(), s.php.as_deref()),
            ("apache", Some("8.4"))
        );
        // Apache cannot serve this folder, Nginx can.
        assert!(change(&|p| p.root = Some(other.display().to_string())).is_err());
        let s = change(&|p| {
            p.root = Some(other.display().to_string());
            p.server = Some("nginx".into());
        })
        .expect("both");
        assert_eq!(s.root, other.display().to_string());
        assert!(change(&|p| p.server = Some("apache".into())).is_err());

        let s = change(&|p| {
            p.domain = Some(String::new());
            p.php = Some(String::new());
        })
        .expect("reset");
        assert_eq!((s.domain.as_str(), s.php), ("shop.test", None));

        assert!(change(&|p| p.root = Some(www.join("gone").display().to_string())).is_err());
        assert!(change(&|p| p.root = Some(String::new())).is_err());
        assert!(change(&|p| p.php = Some("5.6".into())).is_err());
        assert!(change(&|p| p.server = Some("iis".into())).is_err());
        assert!(change(&|p| p.proxy = Some(3000)).is_err());
        assert_eq!(list(&paths).expect("list").len(), 1);
    }

    #[test]
    fn update_forgives_what_was_wrong_before() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        install_php(&paths, "8.3.14", &[]);
        let www = dir.path().join("www");
        fs::create_dir_all(&www).expect("www");
        add(&paths, params("shop", &www, Some("8.3"))).expect("site");
        add(&paths, params("blog", &www, None)).expect("site");
        fs::remove_dir_all(paths.versions_dir().join("php")).expect("uninstall");
        fs::remove_dir_all(&www).expect("folder gone");
        let p = SiteUpdateParams {
            name: "shop".into(),
            server: Some("apache".into()),
            ..SiteUpdateParams::default()
        };
        let s = update(&paths, p.clone()).expect("moves to Apache");
        assert_eq!(s.server, "apache");
        assert!(s.warnings.len() >= 2, "{:?}", s.warnings);
        let taken = SiteUpdateParams {
            domain: Some("blog.test".into()),
            ..p
        };
        let e = update(&paths, taken).expect_err("domain taken").to_string();
        assert!(e.contains("blog"), "{e}");
    }

    #[test]
    fn update_keeps_app_sites_apps() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        let app = SiteAddParams {
            name: "api".into(),
            proxy: Some(3000),
            ..SiteAddParams::default()
        };
        add(&paths, app).expect("app");
        let p = SiteUpdateParams {
            name: "api".into(),
            proxy: Some(4000),
            ..SiteUpdateParams::default()
        };
        assert_eq!(update(&paths, p.clone()).expect("port").proxy, Some(4000));
        let php = SiteUpdateParams {
            php: Some("8.3".into()),
            ..p.clone()
        };
        assert!(update(&paths, php).is_err());
        let reserved = SiteUpdateParams {
            proxy: Some(80),
            ..p.clone()
        };
        assert!(update(&paths, reserved).is_err());
        let gone = SiteUpdateParams {
            name: "nope".into(),
            ..p
        };
        assert!(matches!(
            update(&paths, gone),
            Err(InstallError::NotFound(_))
        ));
    }

    #[test]
    fn phpmyadmin_is_a_builtin_site() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        install_php(&paths, "8.3.14", &[]);
        fs::create_dir_all(paths.config_file().parent().expect("parent")).expect("mkdir");
        fs::write(
            paths.config_file(),
            "[modules]\nenabled = [\"ge.javal.env.nginx\", \"ge.javal.env.php\", \"ge.javal.env.phpmyadmin\"]\n",
        )
        .expect("config");
        fs::create_dir_all(paths.versions_dir().join("nginx/1.27.3")).expect("nginx");
        let pma = paths.versions_dir().join("phpmyadmin").join("5.2.2");
        fs::create_dir_all(&pma).expect("mkdir");

        let found = list(&paths).expect("list");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "phpmyadmin");
        assert_eq!(found[0].domain, "phpmyadmin.test");
        assert_eq!(found[0].pool.as_deref(), Some("php-8.3"));
        assert_eq!(found[0].module.as_deref(), Some("ge.javal.env.phpmyadmin"));
        assert!(found[0].warnings.is_empty(), "{:?}", found[0].warnings);
        assert_eq!(
            needed_pools(&paths, &all_servers())
                .expect("pools")
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>(),
            ["php-8.3"]
        );

        // Written like any site, with phpMyAdmin's config beside it.
        let state = dir.path().join("nginx-state");
        render_sites(&paths, "nginx", &state, dir.path(), Layout::Direct, false).expect("render");
        let conf = fs::read_to_string(state.join("sites/site-phpmyadmin.conf")).expect("conf");
        assert!(conf.contains("phpmyadmin.test"));
        assert!(pma.join("config.inc.php").is_file());

        // A phpMyAdmin problem is a warning, and does not cost HTTPS.
        fs::remove_file(pma.join("config.inc.php")).expect("rm");
        fs::create_dir(pma.join("config.inc.php")).expect("dir in the way");
        let r = render_sites(&paths, "nginx", &state, dir.path(), Layout::Direct, true)
            .expect("render");
        assert!(r.https);
        assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
        assert!(r.warnings[0].contains("phpMyAdmin config"));
        fs::remove_dir(pma.join("config.inc.php")).expect("rmdir");

        // It cannot be removed as a site.
        let err = remove(&paths, "phpmyadmin").expect_err("built in");
        assert!(err.to_string().contains("jve disable phpmyadmin"), "{err}");

        // A user site may take its domain, and then wins.
        let www = dir.path().join("www");
        fs::create_dir_all(&www).expect("www");
        let mut p = params("tools", &www, None);
        p.domain = Some("phpmyadmin.test".into());
        add(&paths, p).expect("user site wins");
        let found = list(&paths).expect("list");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "tools");
        assert_eq!(found[0].module, None);
        remove(&paths, "tools").expect("remove");

        // Apache cannot serve a folder with `%`; Nginx can.
        let pct = dir.path().join("50% off");
        fs::create_dir_all(&pct).expect("pct");
        let mut p = params("pct", &pct, None);
        p.server = Some("apache".into());
        let err = add(&paths, p).expect_err("apache refuses %");
        assert!(err.to_string().contains("Nginx"), "{err}");
        add(&paths, params("pct", &pct, None)).expect("nginx takes %");
        remove(&paths, "pct").expect("remove");

        // Or its name.
        add(&paths, params("phpmyadmin", &www, None)).expect("own phpmyadmin");
        let found = list(&paths).expect("list");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].root, www.display().to_string());
        assert_eq!(found[0].module, None);
        remove(&paths, "phpmyadmin").expect("remove own");
        assert_eq!(
            list(&paths).expect("list")[0].module.as_deref(),
            Some("ge.javal.env.phpmyadmin")
        );
    }

    #[test]
    fn worker_names() {
        assert_eq!(worker_name("php-8.3", 0), "php-8.3-w1");
        assert_eq!(pool_of_worker("php-8.3-w12"), Some("php-8.3"));
        assert_eq!(pool_of_worker("php-8.3"), None);
        assert_eq!(pool_of_worker("nginx-w1"), None);
    }

    #[test]
    fn add_list_render_remove() {
        let tmp = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(tmp.path().join("home"));
        let root = tmp.path().join("www");
        fs::create_dir_all(&root).expect("root");

        // PHP not installed yet.
        assert!(matches!(
            add(&paths, params("shop", &root, Some("8.3"))),
            Err(InstallError::NotFound(_))
        ));
        // Missing folder.
        assert!(matches!(
            add(&paths, params("x", &tmp.path().join("nope"), None)),
            Err(InstallError::Invalid(_))
        ));

        install_php(&paths, "8.3.9", &[]);
        install_php(&paths, "8.3.14", &["mbstring", "openssl"]);
        let info = add(&paths, params("shop", &root, Some("8.3"))).expect("add");
        assert_eq!(info.php_version.as_deref(), Some("8.3.14"));
        assert_eq!(info.pool.as_deref(), Some("php-8.3"));
        assert_eq!(info.url, "http://shop.test/");
        add(&paths, params("docs", &root, None)).expect("static site");

        // Same domain twice is refused.
        let mut dup = params("other", &root, None);
        dup.domain = Some("shop.test".into());
        assert!(matches!(add(&paths, dup), Err(InstallError::Invalid(_))));

        let names: Vec<_> = list(&paths)
            .expect("list")
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, ["docs", "shop"]);

        let pools = needed_pools(&paths, &all_servers()).expect("pools");
        assert_eq!(pools.len(), 1);
        assert_eq!(pools[0].ports, vec![20830, 20831, 20832, 20833]);

        // Render, with a user file that must survive.
        let state = tmp.path().join("nginx-state");
        fs::create_dir_all(state.join("sites")).expect("mkdir");
        fs::write(state.join("sites/mine.conf"), "# mine").expect("user file");
        render_sites(
            &paths,
            "nginx",
            &state,
            Path::new("/opt/nginx"),
            Layout::Direct,
            true,
        )
        .expect("render");
        let shop = fs::read_to_string(state.join("sites/site-shop.conf")).expect("shop");
        assert!(shop.contains("fastcgi_pass javal_env_php_8_3;"));
        assert!(shop.contains("listen       127.0.0.1:443 ssl;"));
        let (crt, key) = tls::cert_files(&paths, "shop");
        assert!(crt.is_file() && key.is_file(), "site certificate issued");
        assert!(shop.contains(&slashes(&crt.to_string_lossy())));
        let up = fs::read_to_string(state.join("sites").join(UPSTREAMS_FILE)).expect("up");
        assert!(up.contains("server 127.0.0.1:20833"));

        // An Apache site: rendered for Apache only, with a balancer.
        let mut a = params("legacy", &root, Some("8.3"));
        a.server = Some("apache".into());
        let info = add(&paths, a).expect("apache site");
        assert_eq!(info.server, "apache");
        // The front proxy is on by default: every site gets a plain URL.
        assert_eq!(info.url, "http://legacy.test/");
        assert_eq!(info.https_url, "https://legacy.test/");
        let mut bad = params("odd", &root, None);
        bad.server = Some("iis".into());
        assert!(matches!(add(&paths, bad), Err(InstallError::Invalid(_))));
        render_sites(
            &paths,
            "nginx",
            &state,
            Path::new("/opt/nginx"),
            Layout::Direct,
            true,
        )
        .expect("render");
        assert!(!state.join("sites/site-legacy.conf").exists());
        let astate = tmp.path().join("apache-state");
        render_sites(
            &paths,
            "apache",
            &astate,
            Path::new("/opt/apache"),
            Layout::Direct,
            false,
        )
        .expect("apache");
        let legacy = fs::read_to_string(astate.join("sites/site-legacy.conf")).expect("legacy");
        assert!(legacy.contains("<VirtualHost 127.0.0.1:8080>"));
        assert!(!legacy.contains("8443"), "HTTPS off");
        assert!(!astate.join("sites/site-shop.conf").exists());
        let up = fs::read_to_string(astate.join("sites").join(UPSTREAMS_FILE)).expect("up");
        assert!(up.contains("BalancerMember \"fcgi://127.0.0.1:20830\""));
        // Behind the front proxy: internal ports, with TLS for rewrite rules.
        let r = render_sites(
            &paths,
            "apache",
            &astate,
            Path::new("/opt/apache"),
            Layout::Proxied,
            true,
        )
        .expect("proxied");
        assert!(r.https, "{:?}", r.warnings);
        let legacy = fs::read_to_string(astate.join("sites/site-legacy.conf")).expect("legacy");
        assert!(legacy.contains("<VirtualHost 127.0.0.1:18081>"), "{legacy}");
        assert!(legacy.contains("/tls/sites/default.crt\"") || legacy.contains("default.crt\""));
        assert!(legacy.contains("<VirtualHost 127.0.0.1:18444>"), "{legacy}");
        // A site certificate that cannot be made now does not matter there.
        let (crt, _) = tls::cert_files(&paths, "legacy");
        fs::remove_file(&crt).expect("remove certificate");
        fs::create_dir(&crt).expect("block it");
        let r = render_sites(
            &paths,
            "apache",
            &astate,
            Path::new("/opt/apache"),
            Layout::Proxied,
            true,
        )
        .expect("proxied");
        assert!(r.https && !r.warnings.is_empty(), "{r:?}");
        let legacy = fs::read_to_string(astate.join("sites/site-legacy.conf")).expect("legacy");
        assert!(legacy.contains("<VirtualHost 127.0.0.1:18444>"), "{legacy}");
        fs::remove_dir(&crt).expect("unblock");
        render_sites(
            &paths,
            "nginx",
            &state,
            Path::new("/opt/nginx"),
            Layout::Proxied,
            true,
        )
        .expect("proxied nginx");
        let shop = fs::read_to_string(state.join("sites/site-shop.conf")).expect("shop");
        assert!(shop.contains("listen       127.0.0.1:18080;"), "{shop}");
        assert!(shop.contains("listen       127.0.0.1:18443;"), "{shop}");
        assert!(!shop.contains(":443") && !shop.contains("ssl"));
        // Pools follow the servers that run.
        assert_eq!(
            needed_pools(&paths, &["apache".into()])
                .expect("pools")
                .len(),
            1
        );
        remove(&paths, "legacy").expect("remove legacy");
        assert!(
            needed_pools(&paths, &["apache".into()])
                .expect("pools")
                .is_empty()
        );

        remove(&paths, "shop").expect("remove");
        assert!(matches!(
            remove(&paths, "shop"),
            Err(InstallError::NotFound(_))
        ));
        render_sites(
            &paths,
            "nginx",
            &state,
            Path::new("/opt/nginx"),
            Layout::Direct,
            true,
        )
        .expect("render");
        assert!(!state.join("sites/site-shop.conf").exists());
        assert!(!crt.exists(), "certificate of a removed site is deleted");
        assert!(state.join("sites/site-docs.conf").exists());
        assert!(state.join("sites/mine.conf").exists());
        assert!(
            needed_pools(&paths, &all_servers())
                .expect("pools")
                .is_empty()
        );
    }

    #[test]
    fn pool_specs_and_ini() {
        let tmp = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(tmp.path());
        install_php(&paths, "8.2.20", &["mbstring"]);
        fs::create_dir_all(paths.config_dir()).expect("config dir");
        fs::write(paths.config_file(), "[php]\nworkers = 2\n").expect("config");
        let pool = pool_by_name(&paths, "php-8.2").expect("pool");
        assert!(matches!(
            pool_by_name(&paths, "php-8.3"),
            Err(InstallError::NotFound(_))
        ));
        assert!(pool_by_name(&paths, "php-8").is_err());
        let specs = pool_specs(&paths, &pool).expect("specs");
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[1].name, "php-8.2-w2");
        assert!(specs[1].args.contains(&"127.0.0.1:20821".to_owned()));
        let ini = fs::read_to_string(state_dir(&paths, "php-8.2").join("php.ini")).expect("ini");
        assert!(ini.contains("extension = \"mbstring\""));
        assert!(!ini.contains("openssl"));
        let custom = state_dir(&paths, "php-8.2").join("conf.d/custom.ini");
        fs::write(&custom, "memory_limit = 1G\n").expect("edit");
        pool_specs(&paths, &pool).expect("again");
        assert_eq!(
            fs::read_to_string(&custom).expect("custom"),
            "memory_limit = 1G\n"
        );
    }
}
