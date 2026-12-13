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

/// HTTP and HTTPS ports of a site server. They match the manifests'
/// `ports`: Nginx owns 80/443 and Apache runs next to it on 8080/8443.
pub fn server_ports(server: &str) -> (u16, u16) {
    match server {
        "apache" => (8080, 8443),
        _ => (80, 443),
    }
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
    /// Folder served as the document root.
    pub root: PathBuf,
    /// PHP version request (`8.3`, `8`, `latest`); none serves static files only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub php: Option<String>,
    /// Web server that serves it: `nginx` (default) or `apache`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
}

impl Site {
    pub fn server(&self) -> &str {
        self.server.as_deref().unwrap_or(SERVERS[0])
    }

    /// `http://<domain>/`, with the port when it is not 80.
    pub fn url(&self) -> String {
        let (http, _) = server_ports(self.server());
        match http {
            80 => format!("http://{}/", self.domain()),
            p => format!("http://{}:{p}/", self.domain()),
        }
    }

    /// `https://<domain>/`, with the port when it is not 443.
    pub fn https_url(&self) -> String {
        let (_, https) = server_ports(self.server());
        match https {
            443 => format!("https://{}/", self.domain()),
            p => format!("https://{}:{p}/", self.domain()),
        }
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
        if !self.root.is_absolute() {
            return Err(SiteError::Invalid(format!(
                "root `{}` must be an absolute path",
                self.root.display()
            )));
        }
        // The root goes inside double-quoted Nginx and Apache values (and a
        // `\Q...\E` regex for Apache), so only what can end or expand such a
        // value is refused. On Windows `\` becomes `/` before it is written.
        let root = self.root.to_string_lossy();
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
        let site: Site = toml::from_str(&text).map_err(|source| SiteError::Parse {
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

/// Nginx `server` block for `site` on port 80, and on 443 when `tls` is
/// given. `pool` is the PHP pool when the site uses PHP; `fastcgi_params` is
/// the path of Nginx's own params file.
pub fn nginx_server(
    site: &Site,
    pool: Option<&str>,
    fastcgi_params: &str,
    tls: Option<&TlsFiles>,
) -> String {
    let root = slashes(&site.root.to_string_lossy());
    let mut s = format!(
        "# Site `{name}`. Written by Javal Env from sites/{name}.toml; edits are lost.\n\
         server {{\n    listen       127.0.0.1:80;\n",
        name = site.name,
    );
    if let Some(tls) = tls {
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
    match pool {
        Some(pool) => {
            s.push_str(&format!(
                "    index        index.php index.html index.htm;\n\n    \
                 location / {{\n        try_files $uri $uri/ /index.php?$query_string;\n    }}\n\n    \
                 location ~ \\.php$ {{\n        try_files $uri =404;\n        \
                 include \"{fastcgi_params}\";\n        \
                 fastcgi_param SCRIPT_FILENAME $document_root$fastcgi_script_name;\n        \
                 fastcgi_pass {upstream};\n    }}\n",
                upstream = upstream_name(pool),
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

/// Apache `VirtualHost` blocks for `site` on its HTTP port, and on its HTTPS
/// port when `tls` is given. `pool` is the PHP pool when the site uses PHP.
pub fn apache_vhost(site: &Site, pool: Option<&str>, tls: Option<&TlsFiles>) -> String {
    let (http, https) = server_ports("apache");
    let root = slashes(&site.root.to_string_lossy());
    let mut body = format!(
        "    ServerName {domain}\n    DocumentRoot \"{root}\"\n    \
         <Directory \"{root}\">\n        Options FollowSymLinks\n        \
         AllowOverride All\n        Require all granted\n    </Directory>\n",
        domain = site.domain(),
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
    let mut s = format!(
        "# Site `{name}`. Written by Javal Env from sites/{name}.toml; edits are lost.\n\
         <VirtualHost 127.0.0.1:{http}>\n{body}</VirtualHost>\n",
        name = site.name,
    );
    if let Some(tls) = tls {
        s.push_str(&format!(
            "<VirtualHost 127.0.0.1:{https}>\n    SSLEngine on\n    \
             SSLCertificateFile \"{}\"\n    SSLCertificateKeyFile \"{}\"\n{body}</VirtualHost>\n",
            tls.cert, tls.key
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
            root: root.to_path_buf(),
            php: Some("8.3".into()),
            server: None,
        }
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
        s.root = PathBuf::from("relative/path");
        assert!(s.validate().is_err());
        s.root = dir.path().join("a\";evil");
        assert!(s.validate().is_err());
        s.root = dir.path().join("$host");
        assert!(s.validate().is_err());
        // Common in Windows user names and folders, and safe in quotes.
        for fine in ["O'Brien", "a;b", "{x}", "50% off", "#tag"] {
            s.root = dir.path().join(fine);
            s.validate().expect(fine);
        }
        if !cfg!(windows) {
            s.root = dir.path().join("odd\\");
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
        assert_eq!(s.url(), "http://my-app.test:8080/");
        assert_eq!(s.https_url(), "https://my-app.test:8443/");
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
        let text = apache_vhost(&s, Some("php-8.3"), Some(&tls));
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
        let text = apache_vhost(&s, None, None);
        assert!(text.contains("RedirectMatch 503"));
        assert!(!text.contains("8443"));
        s.php = None;
        assert!(!apache_vhost(&s, None, None).contains("503"));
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
            Some(&tls),
        );
        assert!(conf.contains("server_name  shop.test;"));
        assert!(conf.contains("listen       127.0.0.1:80;"));
        assert!(conf.contains("listen       127.0.0.1:443 ssl;"));
        assert!(conf.contains("ssl_certificate      \"C:/env/tls/sites/shop.crt\";"));
        assert!(conf.contains("ssl_certificate_key  \"C:/env/tls/sites/shop.key\";"));
        assert!(conf.contains("fastcgi_pass javal_env_php_8_3;"));
        assert!(conf.contains("include \"C:/nginx/conf/fastcgi_params\";"));
        let missing_php = nginx_server(&s, None, "x", None);
        assert!(!missing_php.contains("443"), "HTTP only without TLS files");
        assert!(!missing_php.contains("fastcgi"));
        assert!(missing_php.contains("return 503;"));
        let static_only = nginx_server(
            &Site {
                php: None,
                ..s.clone()
            },
            None,
            "x",
            Some(&tls),
        );
        assert!(!static_only.contains(".php"));
        let up = nginx_upstream("php-8.3", &[20830, 20831]);
        assert!(up.contains("upstream javal_env_php_8_3 {"));
        assert!(up.contains("server 127.0.0.1:20831"));
    }
}
