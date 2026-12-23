//! Sites: one TOML file per site under `<config>/sites/<name>.toml`, and the
//! pure parts of serving them (validation, PHP pool ports, Nginx and Apache
//! snippets).
//!
//! The files are the source of truth; the daemon renders web server config
//! from them on every start and after every change.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::paths::Paths;
use crate::version::{Version, VersionRequest};

/// Top-level domains a site may use. Both only ever point at this machine.
pub const LOCAL_TLDS: &[&str] = &[".test", ".localhost"];

/// Web servers a site can use. The first is the default.
pub const SERVERS: &[&str] = &["nginx", "apache"];

/// HTTP and HTTPS ports of a site server without the front proxy. They
/// match the manifests' `ports`: Nginx owns 80/443 and Apache runs next to
/// it on 8080/8443.
pub fn server_ports(server: &str) -> (u16, u16) {
    match server {
        "apache" => (8080, 8443),
        _ => (80, 443),
    }
}

/// Ports the front proxy listens on.
pub const PROXY_HTTP_PORT: u16 = 80;
pub const PROXY_HTTPS_PORT: u16 = 443;

/// Internal ports of a site server behind the front proxy: one for
/// requests that reached the proxy over HTTP, one for those that came over
/// HTTPS. The port tells the server which scheme the browser used, so it
/// never has to trust a header. Only the proxy talks to them; 8080/8443 stay
/// free for the user's own apps. See [`backend_tls`] for what they speak.
pub fn backend_ports(server: &str) -> (u16, u16) {
    match server {
        "apache" => (18081, 18444),
        _ => (18080, 18443),
    }
}

/// Whether the second of [`backend_ports`] speaks TLS rather than plain HTTP.
/// Apache rewrite rules (`RewriteCond %{HTTPS} off` in `.htaccess`) look at
/// the connection itself, and nothing else can tell them it was HTTPS: over
/// plain HTTP a site that forces HTTPS would redirect forever.
pub fn backend_tls(server: &str) -> bool {
    server == "apache"
}

/// The first of [`backend_ports`]; a running server listens on it only when
/// it is behind the proxy.
pub fn backend_port(server: &str) -> u16 {
    backend_ports(server).0
}

/// How browsers reach the site servers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Each server listens on its own public ports (Nginx 80/443, Apache
    /// 8080/8443).
    Direct,
    /// The front proxy owns 80/443 and forwards to the servers' internal
    /// ports, so every site has a plain `http://name.test/` URL.
    Proxied,
}

/// How a running server that listens on `ports` serves its sites, and
/// whether it has the second port of that layout, the one for HTTPS.
pub fn running_layout(server: &str, ports: &[u16]) -> (Layout, bool) {
    let (http, https) = backend_ports(server);
    if ports.contains(&http) {
        (Layout::Proxied, ports.contains(&https))
    } else {
        (Layout::Direct, ports.contains(&server_ports(server).1))
    }
}

/// Where one server block listens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Listen<'a> {
    /// Public ports; HTTPS too when certificate files are given.
    Direct(Option<&'a TlsFiles>),
    /// The internal ports ([`backend_ports`]) behind the front proxy, which
    /// shows browsers the site's certificate. The certificate files here are
    /// for a server that speaks TLS on its second port ([`backend_tls`]);
    /// without them such a server has no second port.
    Proxied(Option<&'a TlsFiles>),
}

/// Most path rules one site may have.
pub const MAX_ROUTES: usize = 32;

/// Ports a proxy target may not use: the front proxy's own and the site
/// servers' internal ones, which would loop back into the proxy.
pub fn is_reserved_port(port: u16) -> bool {
    port == 0
        || port == PROXY_HTTP_PORT
        || port == PROXY_HTTPS_PORT
        || SERVERS.iter().any(|s| {
            let (a, b) = backend_ports(s);
            port == a || port == b
        })
}

/// A path rule (`[[routes]]`): requests whose path is `path` or below it
/// go to a local port instead of the site's server, such as a WebSocket
/// server next to a PHP app. The path is sent on unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathRoute {
    /// Starts with `/`, such as `/socket` or `/api/`.
    pub path: String,
    /// Port on `127.0.0.1`.
    pub port: u16,
}

impl PathRoute {
    /// Whether `request_path` (no query) falls under this rule: the same
    /// path, or below it at a `/` boundary (`/socket` takes `/socket/x`,
    /// not `/sockets`).
    pub fn matches(&self, request_path: &str) -> bool {
        let p = self.path.trim_end_matches('/');
        if p.is_empty() {
            return true;
        }
        request_path == p
            || request_path
                .strip_prefix(p)
                .is_some_and(|rest| rest.starts_with('/'))
    }

    pub fn validate(&self) -> Result<(), SiteError> {
        let p = &self.path;
        let ok = p.starts_with('/')
            && p.len() <= 200
            && !p.contains("//")
            && !p.split('/').any(|seg| seg == ".." || seg == ".")
            && p.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~')
            });
        if !ok {
            return Err(SiteError::Invalid(format!(
                "route path `{p}` must start with `/` and hold only letters, digits and - _ . ~ /"
            )));
        }
        if is_reserved_port(self.port) {
            return Err(SiteError::Invalid(format!(
                "route {p}: port {} is used by the front proxy or a web server",
                self.port
            )));
        }
        Ok(())
    }
}

/// Order rules so the longest path is tried first, and refuse duplicates
/// and too many rules.
pub fn check_routes(routes: &[PathRoute]) -> Result<(), SiteError> {
    if routes.len() > MAX_ROUTES {
        return Err(SiteError::Invalid(format!(
            "a site may have at most {MAX_ROUTES} path rules"
        )));
    }
    let mut seen = std::collections::BTreeSet::new();
    for r in routes {
        r.validate()?;
        let key = r.path.trim_end_matches('/').to_owned();
        if !seen.insert(key) {
            return Err(SiteError::Invalid(format!(
                "route path `{}` is listed twice",
                r.path
            )));
        }
    }
    Ok(())
}

/// The rule for `request_path`, longest match first.
pub fn route_for<'a>(routes: &'a [PathRoute], request_path: &str) -> Option<&'a PathRoute> {
    routes
        .iter()
        .filter(|r| r.matches(request_path))
        .max_by_key(|r| r.path.trim_end_matches('/').len())
}

/// Most PHP workers per version.
pub const MAX_PHP_WORKERS: u16 = 8;

#[derive(Debug, thiserror::Error)]
pub enum SiteError {
    #[error("invalid site: {0}")]
    Invalid(String),
    #[error("reading {path}: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("parsing {path}: {source}")]
    Parse {
        path: String,
        source: Box<toml::de::Error>,
    },
}

/// One site as stored on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Site {
    pub name: String,
    /// Host name; defaults to `<name>.test`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// Folder served as the document root. Missing for an app site
    /// (`proxy`), which has no files of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<PathBuf>,
    /// PHP version request (`8.3`, `8`, `latest`); none serves static files only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub php: Option<String>,
    /// Web server that serves it: `nginx` (default) or `apache`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// App site: every request goes to this port on `127.0.0.1` (a Node,
    /// Go or Python dev server) through the front proxy. Takes the place of
    /// `root`, `php` and `server`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<u16>,
    /// Path rules, served by the front proxy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<PathRoute>,
}

impl Site {
    pub fn server(&self) -> &str {
        self.server.as_deref().unwrap_or(SERVERS[0])
    }

    /// `http://<domain>/`, with the port when it is not 80.
    pub fn url(&self, layout: Layout) -> String {
        // Only the front proxy serves app sites.
        let layout = if self.is_app() {
            Layout::Proxied
        } else {
            layout
        };
        let http = match layout {
            Layout::Direct => server_ports(self.server()).0,
            Layout::Proxied => PROXY_HTTP_PORT,
        };
        match http {
            80 => format!("http://{}/", self.domain()),
            p => format!("http://{}:{p}/", self.domain()),
        }
    }

    /// `https://<domain>/`, with the port when it is not 443.
    pub fn https_url(&self, layout: Layout) -> String {
        let layout = if self.is_app() {
            Layout::Proxied
        } else {
            layout
        };
        let https = match layout {
            Layout::Direct => server_ports(self.server()).1,
            Layout::Proxied => PROXY_HTTPS_PORT,
        };
        match https {
            443 => format!("https://{}/", self.domain()),
            p => format!("https://{}:{p}/", self.domain()),
        }
    }

    /// Whether the site is an app site: a proxy port instead of files.
    pub fn is_app(&self) -> bool {
        self.proxy.is_some()
    }

    /// Whether a web server (Nginx or Apache) serves it.
    pub fn has_files(&self) -> bool {
        self.root.is_some()
    }

    pub fn domain(&self) -> String {
        self.domain
            .clone()
            .unwrap_or_else(|| format!("{}.test", self.name))
    }

    pub fn php_request(&self) -> Option<VersionRequest> {
        self.php.as_deref().and_then(VersionRequest::parse)
    }

    /// Check every field. Values end up inside web server config, so
    /// anything that could break out of a quoted string is refused.
    pub fn validate(&self) -> Result<(), SiteError> {
        if !is_valid_name(&self.name) {
            return Err(SiteError::Invalid(format!(
                "name `{}` must be 1-63 characters of a-z, 0-9 and `-`, starting with a letter or digit",
                self.name
            )));
        }
        let domain = self.domain();
        if !is_valid_domain(&domain) {
            return Err(SiteError::Invalid(format!(
                "domain `{domain}` must be a lowercase host name ending in {}",
                LOCAL_TLDS.join(" or ")
            )));
        }
        check_routes(&self.routes)?;
        let root = match (&self.root, self.proxy) {
            (Some(_), Some(_)) => {
                return Err(SiteError::Invalid(
                    "a site has either a root folder or a proxy port, not both".into(),
                ));
            }
            (None, None) => {
                return Err(SiteError::Invalid(
                    "a site needs a root folder or a proxy port".into(),
                ));
            }
            (None, Some(port)) => {
                if self.php.is_some() || self.server.is_some() {
                    return Err(SiteError::Invalid(
                        "an app site (proxy port) has no php or server".into(),
                    ));
                }
                if is_reserved_port(port) {
                    return Err(SiteError::Invalid(format!(
                        "proxy port {port} is used by the front proxy or a web server"
                    )));
                }
                return Ok(());
            }
            (Some(root), None) => root,
        };
        if !root.is_absolute() {
            return Err(SiteError::Invalid(format!(
                "root `{}` must be an absolute path",
                root.display()
            )));
        }
        // The root goes inside double-quoted Nginx and Apache values (and a
        // `\Q...\E` regex for Apache), so only what can end or expand such a
        // value is refused. On Windows `\` becomes `/` before it is written.
        let root = root.to_string_lossy();
        if root.chars().any(|c| {
            c.is_control() || matches!(c, '"' | '$' | '`') || (c == '\\' && !cfg!(windows))
        }) {
            return Err(SiteError::Invalid(format!(
                "root `{root}` contains a character web server configs cannot hold (\" $ ` or \\)"
            )));
        }
        if !SERVERS.contains(&self.server()) {
            return Err(SiteError::Invalid(format!(
                "server `{}` must be one of {}",
                self.server(),
                SERVERS.join(", ")
            )));
        }
        if let Some(php) = &self.php
            && VersionRequest::parse(php).is_none()
        {
            return Err(SiteError::Invalid(format!(
                "php `{php}` is not a version such as 8.3 or latest"
            )));
        }
        Ok(())
    }
}

pub fn is_valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn is_valid_domain(s: &str) -> bool {
    s.len() <= 253
        && LOCAL_TLDS
            .iter()
            .any(|t| s.ends_with(t) && s.len() > t.len())
        && s.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

pub fn sites_dir(paths: &Paths) -> PathBuf {
    paths.config_dir().join("sites")
}

pub fn site_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.toml"))
}

/// The user's own web server rules for site `name`, next to its site file:
/// `shop.nginx.conf`. One per server, so switching back finds the old ones.
pub fn rules_file(dir: &Path, name: &str, server: &str) -> PathBuf {
    dir.join(format!("{name}.{server}.conf"))
}

/// The user's own web server rules, as the site's config includes them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rules {
    /// Path of the file, `/`-separated.
    pub path: String,
    pub text: String,
}

impl Rules {
    /// Whether Nginx rules have a `location /` of their own. A `server` block
    /// takes only one, so ours is left out then.
    fn has_root_location(&self) -> bool {
        let code: String = self
            .text
            .lines()
            .map(|l| l.split('#').next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join(" ")
            .replace('{', " { ");
        let words: Vec<_> = code.split_whitespace().collect();
        words.windows(3).any(|w| w == ["location", "/", "{"])
    }
}

/// Every site in `dir`, sorted by name. Files that fail to parse are errors:
/// silently skipping one would drop a site from the web server.
pub fn load_all(dir: &Path) -> Result<Vec<Site>, SiteError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(SiteError::Read {
                path: dir.display().to_string(),
                source,
            });
        }
    };
    let mut out = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|source| SiteError::Read {
                path: dir.display().to_string(),
                source,
            })?
            .path();
        if path.extension().is_none_or(|e| e != "toml") {
            continue;
        }
        let text = std::fs::read_to_string(&path).map_err(|source| SiteError::Read {
            path: path.display().to_string(),
            source,
        })?;
        let site: Site = crate::format::from_toml(&text).map_err(|source| SiteError::Parse {
            path: path.display().to_string(),
            source: Box::new(source),
        })?;
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if stem != site.name {
            return Err(SiteError::Invalid(format!(
                "{} holds site `{}`; the file name must match",
                path.display(),
                site.name
            )));
        }
        site.validate()?;
        out.push(site);
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Folder of the PHP version that runs, for the `php.ini` all patch releases
/// of a minor version share.
pub const PHP_DIR_ENV: &str = "JAVAL_ENV_PHP_DIR";

/// Where PHP looks for `php.ini`, and for more files to read after it.
const INI_DIR: &str = "PHPRC";
const INI_SCAN_DIR: &str = "PHP_INI_SCAN_DIR";

/// Let `php` use the settings and extensions its sites have. A `php.ini`
/// that someone else chose with these variables stays; ours is replaced,
/// because a script may start another PHP version. Programs PHP starts
/// itself inherit them.
pub fn php_env(paths: &Paths, version: &str) -> Vec<(&'static str, PathBuf)> {
    let Some(version) = Version::parse(version) else {
        return Vec::new();
    };
    let dir = paths.service_dir(&pool_name(&version));
    let services = dir.parent().unwrap_or(&dir);
    let free = |name| std::env::var_os(name).is_none_or(|v| Path::new(&v).starts_with(services));
    if !free(INI_DIR) || !free(INI_SCAN_DIR) || !dir.join("php.ini").is_file() {
        return Vec::new();
    }
    vec![
        (
            PHP_DIR_ENV,
            paths.versions_dir().join("php").join(version.to_string()),
        ),
        (INI_SCAN_DIR, dir.join("conf.d")),
        (INI_DIR, dir),
    ]
}

/// Name of the PHP pool for a version: `php-8.3` (one pool per minor).
pub fn pool_name(v: &Version) -> String {
    let p = v.parts();
    format!(
        "php-{}.{}",
        p.first().copied().unwrap_or(0),
        p.get(1).copied().unwrap_or(0)
    )
}

/// FastCGI port of worker `worker` (0-based) in the pool for `v`:
/// `20000 + major*100 + minor*10 + worker`, so PHP 8.3 uses 20830-20837.
pub fn pool_port(v: &Version, worker: u16) -> Option<u16> {
    let p = v.parts();
    let major = *p.first()?;
    let minor = p.get(1).copied().unwrap_or(0);
    if minor >= 10 || worker >= MAX_PHP_WORKERS || major > 400 {
        return None;
    }
    u16::try_from(20000 + major * 100 + minor * 10 + u64::from(worker)).ok()
}

/// Nginx `upstream` name for a pool (`php-8.3` becomes `javal_env_php_8_3`).
pub fn upstream_name(pool: &str) -> String {
    format!("javal_env_{}", pool.replace(['-', '.'], "_"))
}

pub fn nginx_upstream(pool: &str, ports: &[u16]) -> String {
    let mut s = format!("upstream {} {{\n", upstream_name(pool));
    for port in ports {
        s.push_str(&format!("    server 127.0.0.1:{port} max_fails=0;\n"));
    }
    s.push_str("}\n");
    s
}

/// Paths in web server config use `/`. Only Windows paths are converted:
/// on Unix a backslash is an ordinary file name character.
pub fn slashes(path: &str) -> String {
    if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.to_owned()
    }
}

/// Certificate and key paths (already `/`-separated) for a site's HTTPS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsFiles {
    pub cert: String,
    pub key: String,
}

/// Nginx `server` block for `site`: on port 80 (and 443 when certificate
/// files are given), or on the internal port behind the front proxy. `pool`
/// is the PHP pool when the site uses PHP; `fastcgi_params` is the path of
/// Nginx's own params file. The user's own `rules` come first, because the
/// first regex location wins.
pub fn nginx_server(
    site: &Site,
    pool: Option<&str>,
    fastcgi_params: &str,
    listen: Listen<'_>,
    rules: Option<&Rules>,
) -> String {
    let root = slashes(
        &site
            .root
            .as_deref()
            .map(|r| r.to_string_lossy())
            .unwrap_or_default(),
    );
    let listens = match listen {
        Listen::Direct(_) => format!("    listen       127.0.0.1:{};\n", server_ports("nginx").0),
        Listen::Proxied(_) => {
            let (http, https) = backend_ports("nginx");
            format!("    listen       127.0.0.1:{http};\n    listen       127.0.0.1:{https};\n")
        }
    };
    let mut s = format!(
        "# Site `{name}`. Written by Javal Env from sites/{name}.toml; edits are lost.\n\
         server {{\n{listens}",
        name = site.name,
    );
    if let Listen::Direct(Some(tls)) = listen {
        s.push_str(&format!(
            "    listen       127.0.0.1:443 ssl;\n    \
             ssl_certificate      \"{}\";\n    ssl_certificate_key  \"{}\";\n",
            tls.cert, tls.key
        ));
    }
    s.push_str(&format!(
        "    server_name  {domain};\n    root         \"{root}\";\n",
        domain = site.domain(),
    ));
    if let Some(rules) = rules {
        s.push_str(&format!("    include      \"{}\";\n", rules.path));
    }
    match pool {
        Some(pool) => {
            s.push_str("    index        index.php index.html index.htm;\n");
            if !rules.is_some_and(Rules::has_root_location) {
                s.push_str(
                    "\n    location / {\n        \
                     try_files $uri $uri/ /index.php?$query_string;\n    }\n",
                );
            }
            s.push_str(&format!(
                "\n    location ~ \\.php$ {{\n        try_files $uri =404;\n        \
                 include \"{fastcgi_params}\";\n        \
                 fastcgi_param SCRIPT_FILENAME $document_root$fastcgi_script_name;\n{forwarded}        \
                 fastcgi_pass {upstream};\n    }}\n",
                upstream = upstream_name(pool),
                forwarded = match listen {
                    // `$javal_env_https` and `$javal_env_port` are maps in
                    // nginx.conf, from the internal port the proxy used.
                    Listen::Proxied(_) => {
                        "        fastcgi_param HTTPS $javal_env_https if_not_empty;\n        \
                         fastcgi_param SERVER_PORT $javal_env_port;\n        \
                         fastcgi_param REQUEST_SCHEME $javal_env_scheme;\n"
                    }
                    Listen::Direct(_) => "",
                },
            ));
        }
        None => {
            s.push_str("    index        index.html index.htm;\n");
            if site.php.is_some() {
                // The site wants PHP but no pool serves it: never hand out
                // PHP source as a download.
                s.push_str("\n    location ~ \\.php$ {\n        return 503;\n    }\n");
            }
        }
    }
    s.push_str("}\n");
    s
}

/// Apache balancer name for a pool, the same name as the Nginx upstream.
pub fn apache_balancer(pool: &str, ports: &[u16]) -> String {
    let mut s = format!("<Proxy \"balancer://{}\">\n", upstream_name(pool));
    for port in ports {
        // retry=0: a worker that was down (restart, crash) is tried again
        // at once instead of being skipped for a minute.
        s.push_str(&format!(
            "    BalancerMember \"fcgi://127.0.0.1:{port}\" retry=0\n"
        ));
    }
    s.push_str("</Proxy>\n");
    s
}

/// The PHP part of an Apache site: `.php` files go to the pool's balancer.
///
/// Through a balancer, mod_proxy_fcgi sends `SCRIPT_FILENAME` with extra
/// leading slashes, an empty `SCRIPT_NAME` and the file path as
/// `PATH_INFO`, which php-cgi (unlike php-fpm) does not repair. So the
/// CGI variables are set here as Nginx sets them. The path arrives
/// URL-encoded (a space as `%20`), hence `unescape`. The trailing `/` on the
/// handler keeps a Windows drive letter (`C:/www/...`) apart from the
/// balancer name.
fn apache_php(root: &str, pool: &str) -> String {
    let root = root.trim_end_matches('/');
    // `root` is literal text inside the regex (`#` would end it).
    let literal = format!("\\Q{}\\E", root.replace('#', "\\E\\x23\\Q"));
    format!(
        "    DirectoryIndex index.php index.html index.htm\n    \
         <FilesMatch \"\\.php$\">\n        \
         SetHandler \"proxy:balancer://{upstream}/\"\n        \
         ProxyFCGIBackendType GENERIC\n        \
         ProxyFCGISetEnvIf \"unescape(reqenv('SCRIPT_FILENAME')) =~ m#^/+([A-Za-z]:/.*)$#\" SCRIPT_FILENAME \"$1\"\n        \
         ProxyFCGISetEnvIf \"unescape(reqenv('SCRIPT_FILENAME')) =~ m#^//+(.*)$#\" SCRIPT_FILENAME \"/$1\"\n        \
         ProxyFCGISetEnvIf \"unescape(reqenv('SCRIPT_FILENAME')) =~ m#^{literal}(/.*)$#\" SCRIPT_NAME \"$1\"\n        \
         ProxyFCGISetEnvIf \"true\" !PATH_INFO\n        \
         ProxyFCGISetEnvIf \"true\" !PATH_TRANSLATED\n        \
         ProxyFCGISetEnvIf \"reqenv('REQUEST_URI') =~ m#^[^?]*?\\.php(/[^?]*)#\" PATH_INFO \"$1\"\n    \
         </FilesMatch>\n",
        upstream = upstream_name(pool),
    )
}

/// Apache `VirtualHost` blocks for `site`: on its HTTP port (and its HTTPS
/// port when certificate files are given), or on the internal ports behind
/// the front proxy. `pool` is the PHP pool when the site uses PHP. The user's
/// own `rules` come last, because the last setting wins.
pub fn apache_vhost(
    site: &Site,
    pool: Option<&str>,
    listen: Listen<'_>,
    rules: Option<&Rules>,
) -> String {
    let (direct_http, direct_https) = server_ports("apache");
    let (backend_http, backend_https) = backend_ports("apache");
    // Behind the proxy an `https://` name makes Apache's own redirects (a
    // missing `/`) and PHP use port 443 rather than the internal one.
    let (http, https, tls, https_name) = match listen {
        Listen::Direct(tls) => (direct_http, direct_https, tls, None),
        Listen::Proxied(tls) => (
            backend_http,
            backend_https,
            tls,
            Some(format!("https://{}:443", site.domain())),
        ),
    };
    let root = slashes(
        &site
            .root
            .as_deref()
            .map(|r| r.to_string_lossy())
            .unwrap_or_default(),
    );
    let domain = site.domain();
    let mut body = format!(
        "    DocumentRoot \"{root}\"\n    \
         <Directory \"{root}\">\n        Options FollowSymLinks\n        \
         AllowOverride All\n        Require all granted\n    </Directory>\n",
    );
    match pool {
        Some(pool) => body.push_str(&apache_php(&root, pool)),
        None => {
            body.push_str("    DirectoryIndex index.html index.htm\n");
            if site.php.is_some() {
                // The site wants PHP but no pool serves it: never hand out
                // PHP source as a download.
                body.push_str("    RedirectMatch 503 \"\\.php$\"\n");
            }
        }
    }
    if let Some(rules) = rules {
        body.push_str(&format!("    Include \"{}\"\n", rules.path));
    }
    let mut s = format!(
        "# Site `{name}`. Written by Javal Env from sites/{name}.toml; edits are lost.\n\
         <VirtualHost 127.0.0.1:{http}>\n    ServerName {domain}\n{body}</VirtualHost>\n",
        name = site.name,
    );
    if let Some(tls) = tls {
        // Behind the proxy all sites share one certificate, on purpose; Apache
        // would warn about its name for each of them on every reload.
        let log = if https_name.is_some() {
            "    LogLevel ssl:error\n"
        } else {
            ""
        };
        s.push_str(&format!(
            "<VirtualHost 127.0.0.1:{https}>\n    ServerName {name}\n    SSLEngine on\n    \
             SSLCertificateFile \"{}\"\n    SSLCertificateKeyFile \"{}\"\n{log}{body}</VirtualHost>\n",
            tls.cert,
            tls.key,
            name = https_name.as_deref().unwrap_or(&domain),
        ));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(name: &str, root: &Path) -> Site {
        Site {
            name: name.into(),
            domain: None,
            root: Some(root.to_path_buf()),
            php: Some("8.3".into()),
            server: None,
            proxy: None,
            routes: Vec::new(),
        }
    }

    #[test]
    fn app_sites_and_routes() {
        let dir = tempfile::tempdir().expect("tmp");
        let app = Site {
            name: "api".into(),
            domain: None,
            root: None,
            php: None,
            server: None,
            proxy: Some(3000),
            routes: Vec::new(),
        };
        app.validate().expect("app site");
        assert!(app.is_app() && !app.has_files());
        assert_eq!(app.url(Layout::Direct), "http://api.test/");
        assert_eq!(app.https_url(Layout::Direct), "https://api.test/");
        for port in [0, 80, 443, 18080, 18081, 18443, 18444] {
            let bad = Site {
                proxy: Some(port),
                ..app.clone()
            };
            assert!(bad.validate().is_err(), "{port}");
        }
        let both = Site {
            root: Some(dir.path().to_path_buf()),
            ..app.clone()
        };
        assert!(both.validate().is_err());
        let neither = Site {
            proxy: None,
            ..app.clone()
        };
        assert!(neither.validate().is_err());
        let with_php = Site {
            php: Some("8.3".into()),
            ..app.clone()
        };
        assert!(with_php.validate().is_err());

        let route = |path: &str, port| PathRoute {
            path: path.into(),
            port,
        };
        let mut s = site("shop", dir.path());
        s.routes = vec![
            route("/socket", 6001),
            route("/api/v2/", 7000),
            route("/api", 7001),
        ];
        s.validate().expect("routes");
        assert_eq!(route_for(&s.routes, "/socket").map(|r| r.port), Some(6001));
        assert_eq!(
            route_for(&s.routes, "/socket/x").map(|r| r.port),
            Some(6001)
        );
        assert_eq!(route_for(&s.routes, "/sockets"), None);
        assert_eq!(
            route_for(&s.routes, "/api/v2/x").map(|r| r.port),
            Some(7000)
        );
        assert_eq!(route_for(&s.routes, "/api/v1").map(|r| r.port), Some(7001));
        assert_eq!(route_for(&s.routes, "/"), None);
        assert!(route("/", 5000).matches("/anything"));
        for bad in ["socket", "/a b", "/../x", "/a//b", "/a\"\"", "/x?y", "/./x"] {
            s.routes = vec![route(bad, 6001)];
            assert!(s.validate().is_err(), "{bad}");
        }
        s.routes = vec![route("/x", 443)];
        assert!(s.validate().is_err());
        s.routes = vec![route("/x", 1), route("/x/", 2)];
        assert!(s.validate().is_err(), "same path twice");
        s.routes = (0..=MAX_ROUTES as u16)
            .map(|i| route(&format!("/r{i}"), 5000 + i))
            .collect();
        assert!(s.validate().is_err(), "too many");
    }

    #[test]
    fn validation() {
        let dir = tempfile::tempdir().expect("tmp");
        let ok = site("my-app", dir.path());
        ok.validate().expect("valid");
        assert_eq!(ok.domain(), "my-app.test");

        for bad in ["", "-x", "x-", "My", "a_b", "a.b", &"a".repeat(64)] {
            assert!(site(bad, dir.path()).validate().is_err(), "{bad}");
        }
        let mut s = ok.clone();
        s.domain = Some("example.com".into());
        assert!(s.validate().is_err(), "public domains are refused");
        s.domain = Some("api.my-app.localhost".into());
        s.validate().expect("localhost subdomain");
        s.domain = Some(".test".into());
        assert!(s.validate().is_err());

        let mut s = ok.clone();
        s.root = Some(PathBuf::from("relative/path"));
        assert!(s.validate().is_err());
        s.root = Some(dir.path().join("a\";evil"));
        assert!(s.validate().is_err());
        s.root = Some(dir.path().join("$host"));
        assert!(s.validate().is_err());
        // Common in Windows user names and folders, and safe in quotes.
        for fine in ["O'Brien", "a;b", "{x}", "50% off", "#tag"] {
            s.root = Some(dir.path().join(fine));
            s.validate().expect(fine);
        }
        if !cfg!(windows) {
            s.root = Some(dir.path().join("odd\\"));
            assert!(
                s.validate().is_err(),
                "a backslash would escape the closing quote"
            );
        }

        let mut s = ok.clone();
        s.php = Some("eight".into());
        assert!(s.validate().is_err());

        let mut s = ok;
        s.server = Some("apache".into());
        s.validate().expect("apache");
        assert_eq!(s.url(Layout::Direct), "http://my-app.test:8080/");
        assert_eq!(s.https_url(Layout::Direct), "https://my-app.test:8443/");
        // Behind the front proxy every server gets plain URLs.
        assert_eq!(s.url(Layout::Proxied), "http://my-app.test/");
        assert_eq!(s.https_url(Layout::Proxied), "https://my-app.test/");
        s.server = Some("iis".into());
        assert!(s.validate().is_err());
    }

    #[test]
    fn apache_vhost_blocks() {
        let dir = tempfile::tempdir().expect("tmp");
        let mut s = site("shop", dir.path());
        s.server = Some("apache".into());
        let tls = TlsFiles {
            cert: "/ca/shop.crt".into(),
            key: "/ca/shop.key".into(),
        };
        let text = apache_vhost(&s, Some("php-8.3"), Listen::Direct(Some(&tls)), None);
        assert!(text.contains("<VirtualHost 127.0.0.1:8080>"));
        assert!(text.contains("<VirtualHost 127.0.0.1:8443>"));
        // Trailing `/` keeps a drive letter apart from the balancer name.
        assert!(text.contains("SetHandler \"proxy:balancer://javal_env_php_8_3/\""));
        assert!(text.contains("ProxyFCGIBackendType GENERIC"));
        // SCRIPT_NAME comes from the file path under the root, as literal text.
        let root = slashes(&dir.path().to_string_lossy());
        assert!(
            text.contains(&format!(
                "m#^\\Q{}\\E(/.*)$#\" SCRIPT_NAME",
                root.trim_end_matches('/')
            )),
            "{text}"
        );
        assert!(text.contains("SSLCertificateFile \"/ca/shop.crt\""));
        assert!(text.contains("ServerName shop.test"));
        // PHP wanted but not installed: 503, never the source.
        assert!(!text.contains("18444") && !text.contains("https://"));
        let text = apache_vhost(&s, None, Listen::Direct(None), None);
        assert!(text.contains("RedirectMatch 503"));
        assert!(!text.contains("8443"));
        s.php = None;
        assert!(!apache_vhost(&s, None, Listen::Direct(None), None).contains("503"));
        // Behind the proxy: the internal ports, the second one with TLS so
        // that rewrite rules see HTTPS.
        let text = apache_vhost(&s, None, Listen::Proxied(None), None);
        assert!(text.contains("<VirtualHost 127.0.0.1:18081>"), "{text}");
        assert!(!text.contains("18444"), "{text}");
        let text = apache_vhost(&s, None, Listen::Proxied(Some(&tls)), None);
        assert!(text.contains("<VirtualHost 127.0.0.1:18081>"), "{text}");
        assert!(text.contains("<VirtualHost 127.0.0.1:18444>"), "{text}");
        assert!(text.contains("ServerName https://shop.test:443\n    SSLEngine on"));
        assert_eq!(text.matches("SSLEngine on").count(), 1, "HTTPS port only");
        assert_eq!(text.matches("ServerName ").count(), 2, "{text}");
        assert!(!text.contains(":8080") && !text.contains(":8443"));
        assert!(!text.contains("X-Forwarded"), "no header is trusted");
        let b = apache_balancer("php-8.3", &[20830, 20831]);
        assert!(b.contains("<Proxy \"balancer://javal_env_php_8_3\">"));
        assert!(b.contains("BalancerMember \"fcgi://127.0.0.1:20831\" retry=0"));
        // A `#` in the root cannot end the regex early.
        let php = apache_php("C:/www/a#b/", "php-8.3");
        assert!(
            php.contains(
                "unescape(reqenv('SCRIPT_FILENAME')) =~ m#^\\QC:/www/a\\E\\x23\\Qb\\E(/.*)$#"
            ),
            "{php}"
        );
    }

    #[test]
    fn a_running_server_keeps_its_layout() {
        for server in ["nginx", "apache"] {
            let (http, https) = server_ports(server);
            let at = |ports: &[u16]| running_layout(server, ports);
            assert_eq!(at(&[http, https]), (Layout::Direct, true));
            assert_eq!(at(&[http]), (Layout::Direct, false));
            let (http, https) = backend_ports(server);
            assert_eq!(at(&[http, https]), (Layout::Proxied, true));
            assert_eq!(at(&[http]), (Layout::Proxied, false));
        }
    }

    #[test]
    fn load_all_sorts_and_checks_file_names() {
        let dir = tempfile::tempdir().expect("tmp");
        let sites = dir.path().join("sites");
        assert!(load_all(&sites).expect("empty").is_empty());
        std::fs::create_dir_all(&sites).expect("mkdir");
        for name in ["b", "a"] {
            let text = toml::to_string(&site(name, dir.path())).expect("toml");
            std::fs::write(site_file(&sites, name), text).expect("write");
        }
        let names: Vec<_> = load_all(&sites)
            .expect("load")
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, ["a", "b"]);
        // A file whose name does not match its site is refused.
        let text = toml::to_string(&site("d", dir.path())).expect("toml");
        std::fs::write(sites.join("c.toml"), text).expect("write");
        assert!(load_all(&sites).is_err());
    }

    #[test]
    fn pool_ports_and_names() {
        let v = Version::parse("8.3.14").expect("v");
        assert_eq!(pool_name(&v), "php-8.3");
        assert_eq!(pool_port(&v, 0), Some(20830));
        assert_eq!(pool_port(&v, 7), Some(20837));
        assert_eq!(pool_port(&v, 8), None);
        assert_eq!(
            pool_port(&Version::parse("7.4").expect("v"), 0),
            Some(20740)
        );
        assert_eq!(upstream_name("php-8.3"), "javal_env_php_8_3");
    }

    #[test]
    fn nginx_snippets() {
        let dir = tempfile::tempdir().expect("tmp");
        let s = site("shop", dir.path());
        let tls = TlsFiles {
            cert: "C:/env/tls/sites/shop.crt".into(),
            key: "C:/env/tls/sites/shop.key".into(),
        };
        let conf = nginx_server(
            &s,
            Some("php-8.3"),
            "C:/nginx/conf/fastcgi_params",
            Listen::Direct(Some(&tls)),
            None,
        );
        assert!(conf.contains("server_name  shop.test;"));
        assert!(conf.contains("listen       127.0.0.1:80;"));
        assert!(conf.contains("listen       127.0.0.1:443 ssl;"));
        assert!(conf.contains("ssl_certificate      \"C:/env/tls/sites/shop.crt\";"));
        assert!(conf.contains("ssl_certificate_key  \"C:/env/tls/sites/shop.key\";"));
        assert!(conf.contains("fastcgi_pass javal_env_php_8_3;"));
        assert!(conf.contains("include \"C:/nginx/conf/fastcgi_params\";"));
        assert!(
            !conf.contains("javal_env_https"),
            "direct: header not trusted"
        );
        let missing_php = nginx_server(&s, None, "x", Listen::Direct(None), None);
        assert!(!missing_php.contains("443"), "HTTP only without TLS files");
        assert!(!missing_php.contains("fastcgi"));
        assert!(missing_php.contains("return 503;"));
        // The first regex location wins, so the user's come before ours.
        let mine = Rules {
            path: "C:/cfg/sites/shop.nginx.conf".into(),
            text: "location /build/ {\n}\n# location / {\nlocation = / {\n}\n".into(),
        };
        let rules = Some(&mine);
        let own = nginx_server(&s, Some("php-8.3"), "x", Listen::Direct(None), rules);
        let at = |what: &str| own.find(what).expect("in the config");
        assert!(at("include      \"C:/cfg/sites/shop.nginx.conf\";") < at("location ~"));
        // In Apache the last setting wins, and both hosts need the rules.
        let own = apache_vhost(&s, None, Listen::Direct(Some(&tls)), rules);
        let include = "    Include \"C:/cfg/sites/shop.nginx.conf\"\n</VirtualHost>";
        assert_eq!(own.matches(include).count(), 2, "{own}");
        // Two `location /` in one server are an error, so the user's wins.
        let ours = "location / {\n        try_files";
        let with = |rules| nginx_server(&s, Some("php-8.3"), "x", Listen::Direct(None), rules);
        assert!(with(None).contains(ours) && with(Some(&mine)).contains(ours));
        let own_root = Rules {
            text: "location /\n{\n}\n".into(),
            ..mine.clone()
        };
        assert!(!with(Some(&own_root)).contains(ours));
        let static_only = nginx_server(
            &Site {
                php: None,
                ..s.clone()
            },
            None,
            "x",
            Listen::Direct(Some(&tls)),
            None,
        );
        assert!(!static_only.contains(".php"));
        let proxied = nginx_server(&s, Some("php-8.3"), "x", Listen::Proxied(None), None);
        assert!(
            proxied.contains("listen       127.0.0.1:18080;"),
            "{proxied}"
        );
        assert!(
            proxied.contains("listen       127.0.0.1:18443;"),
            "{proxied}"
        );
        assert!(!proxied.contains(":443") && !proxied.contains("ssl"));
        assert!(proxied.contains("fastcgi_param HTTPS $javal_env_https if_not_empty;"));
        assert!(proxied.contains("fastcgi_param SERVER_PORT $javal_env_port;"));
        assert!(proxied.contains("fastcgi_param REQUEST_SCHEME $javal_env_scheme;"));
        let up = nginx_upstream("php-8.3", &[20830, 20831]);
        assert!(up.contains("upstream javal_env_php_8_3 {"));
        assert!(up.contains("server 127.0.0.1:20831"));
    }
}
