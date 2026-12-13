//! Sites: one TOML file per site under `<config>/sites/<name>.toml`, and the
//! pure parts of serving them (validation, PHP pool ports, Nginx snippets).
//!
//! The files are the source of truth; the daemon renders web server config
//! from them on every start and after every change.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::paths::Paths;
use crate::version::{Version, VersionRequest};

/// Top-level domains a site may use. Both only ever point at this machine.
pub const LOCAL_TLDS: &[&str] = &[".test", ".localhost"];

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
    #[error("writing {path}: {source}")]
    Write {
        path: String,
        source: std::io::Error,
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
}

impl Site {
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
        let root = self.root.to_string_lossy();
        if root
            .chars()
            .any(|c| c.is_control() || matches!(c, '"' | '\'' | '$' | '{' | '}' | ';' | '`'))
        {
            return Err(SiteError::Invalid(format!(
                "root `{root}` contains a character web server configs cannot hold (\" ' $ {{ }} ; `)"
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

fn site_file(dir: &Path, name: &str) -> PathBuf {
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

/// Write `site` (validated) atomically.
pub fn save(dir: &Path, site: &Site) -> Result<(), SiteError> {
    site.validate()?;
    let write_err = |path: &Path, source| SiteError::Write {
        path: path.display().to_string(),
        source,
    };
    std::fs::create_dir_all(dir).map_err(|e| write_err(dir, e))?;
    let text = toml::to_string(site).map_err(|e| SiteError::Invalid(e.to_string()))?;
    let path = site_file(dir, &site.name);
    let tmp = dir.join(format!(".{}.toml.tmp", site.name));
    std::fs::write(&tmp, text).map_err(|e| write_err(&tmp, e))?;
    std::fs::rename(&tmp, &path).map_err(|e| write_err(&path, e))
}

/// Delete a site's file. Returns `false` when there was none.
pub fn remove(dir: &Path, name: &str) -> Result<bool, SiteError> {
    if !is_valid_name(name) {
        return Err(SiteError::Invalid(format!("no site can be named `{name}`")));
    }
    let path = site_file(dir, name);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(SiteError::Write {
            path: path.display().to_string(),
            source,
        }),
    }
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

/// Nginx `server` block for `site`. `pool` is the PHP pool when the site
/// uses PHP; `fastcgi_params` is the path of Nginx's own params file.
pub fn nginx_server(site: &Site, pool: Option<&str>, fastcgi_params: &str) -> String {
    let root = site.root.to_string_lossy().replace('\\', "/");
    let mut s = format!(
        "# Site `{name}`. Written by Javal Env from sites/{name}.toml; edits are lost.\n\
         server {{\n    listen       127.0.0.1:80;\n    server_name  {domain};\n    root         \"{root}\";\n",
        name = site.name,
        domain = site.domain(),
    );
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

#[cfg(test)]
mod tests {
    use super::*;

    fn site(name: &str, root: &Path) -> Site {
        Site {
            name: name.into(),
            domain: None,
            root: root.to_path_buf(),
            php: Some("8.3".into()),
        }
    }

    #[test]
    fn validation() {
        let dir = tempfile::tempdir().expect("tmp");
        let ok = site("my-app", dir.path());
        ok.validate().expect("valid");
        assert_eq!(ok.domain(), "my-app.test");

        for bad in ["", "-x", "My", "a_b", "a.b", &"a".repeat(64)] {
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

        let mut s = ok;
        s.php = Some("eight".into());
        assert!(s.validate().is_err());
    }

    #[test]
    fn save_load_remove() {
        let dir = tempfile::tempdir().expect("tmp");
        let sites = dir.path().join("sites");
        assert!(load_all(&sites).expect("empty").is_empty());
        let b = site("b", dir.path());
        let a = Site {
            php: None,
            ..site("a", dir.path())
        };
        save(&sites, &b).expect("save b");
        save(&sites, &a).expect("save a");
        let all = load_all(&sites).expect("load");
        assert_eq!(all, vec![a, b]);
        assert!(remove(&sites, "a").expect("remove"));
        assert!(!remove(&sites, "a").expect("gone"));
        assert!(remove(&sites, "../x").is_err());

        // A file whose name does not match its site is refused.
        std::fs::write(
            sites.join("c.toml"),
            format!("name = \"d\"\nroot = {:?}\n", dir.path()),
        )
        .expect("write");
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
        let conf = nginx_server(&s, Some("php-8.3"), "C:/nginx/conf/fastcgi_params");
        assert!(conf.contains("server_name  shop.test;"));
        assert!(conf.contains("fastcgi_pass javal_env_php_8_3;"));
        assert!(conf.contains("include \"C:/nginx/conf/fastcgi_params\";"));
        let missing_php = nginx_server(&s, None, "x");
        assert!(!missing_php.contains("fastcgi"));
        assert!(missing_php.contains("return 503;"));
        let static_only = nginx_server(
            &Site {
                php: None,
                ..s.clone()
            },
            None,
            "x",
        );
        assert!(!static_only.contains(".php"));
        let up = nginx_upstream("php-8.3", &[20830, 20831]);
        assert!(up.contains("upstream javal_env_php_8_3 {"));
        assert!(up.contains("server 127.0.0.1:20831"));
    }
}
