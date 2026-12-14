//! phpMyAdmin as a built-in site.
//!
//! With the module on and a version installed, the daemon serves the newest
//! installed version as the site `phpmyadmin` (`http://phpmyadmin.test/`,
//! Nginx, newest installed PHP). A site the user saved under that name, or
//! one that uses its domain, wins over it.
//!
//! Each time the site is written, the daemon also writes the version's
//! `config.inc.php`: cookie sign-in against MariaDB on `127.0.0.1`, no
//! sign-in without a password, no call home for version checks. The
//! cookie secret is made once and kept in the service folder, so sessions
//! survive upgrades. Own settings go in `config.user.inc.php` in that
//! folder, which the managed file includes last.

use std::fs;
use std::path::{Path, PathBuf};

use javal_env_core::config::Config;
use javal_env_core::module::Catalog;
use javal_env_core::paths::Paths;
use javal_env_core::site::{self, Site, slashes};
use javal_env_core::version::{Version, VersionRequest, best_match, installed_versions};

use crate::installer::InstallError;
use crate::services::state_dir;
use crate::tls::write_atomic;

type Result<T> = std::result::Result<T, InstallError>;

/// Site name, tool name and service folder name.
pub const NAME: &str = "phpmyadmin";
/// Module id.
pub const MODULE: &str = "ge.javal.env.phpmyadmin";
/// File in the service folder that holds the cookie secret (hex).
const SECRET_FILE: &str = "blowfish";
/// The user's own settings, in the service folder.
pub const USER_CONFIG: &str = "config.user.inc.php";
/// MariaDB port when the manifest cannot be read.
const DEFAULT_DB_PORT: u16 = 3307;
/// Secret length in bytes (phpMyAdmin wants exactly 32).
const SECRET_BYTES: usize = 32;

/// The built-in site, when the module is on and a version is installed.
/// A problem finding it (unreadable config or versions folder, a data
/// folder path that cannot go into server config) is logged and leaves
/// it out, so it never takes the user's sites or the hosts file down.
pub fn site(paths: &Paths) -> Option<Site> {
    match find(paths) {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!(problem = %e, "phpMyAdmin site left out");
            None
        }
    }
}

fn find(paths: &Paths) -> Result<Option<Site>> {
    let enabled = Config::load(&paths.config_file())
        .map_err(|e| InstallError::Invalid(e.to_string()))?
        .enabled_modules();
    if !enabled.iter().any(|m| m == MODULE) {
        return Ok(None);
    }
    let Some(root) = newest(paths)? else {
        return Ok(None);
    };
    let s = Site {
        name: NAME.to_owned(),
        domain: None,
        root: Some(root),
        php: Some("latest".to_owned()),
        server: None,
        proxy: None,
        routes: Vec::new(),
    };
    s.validate()
        .map_err(|e| InstallError::Invalid(e.to_string()))?;
    Ok(Some(s))
}

/// Whether `site` is the built-in one: no user file by that name, and
/// served from the installed versions.
pub fn is_builtin(paths: &Paths, site: &Site) -> bool {
    site.name == NAME
        && site
            .root
            .as_ref()
            .is_some_and(|r| r.starts_with(paths.versions_dir().join(NAME)))
        && !site::site_file(&site::sites_dir(paths), NAME).exists()
}

/// Folder of the newest installed version.
fn newest(paths: &Paths) -> Result<Option<PathBuf>> {
    let installed = installed_versions(&paths.versions_dir(), NAME)
        .map_err(|e| InstallError::Failed(format!("reading installed phpMyAdmin versions: {e}")))?;
    let Some(best) = best_match(
        &VersionRequest::Latest,
        installed.iter().map(String::as_str),
    ) else {
        return Ok(None);
    };
    Ok(installed
        .iter()
        .find(|s| Version::parse(s).as_ref() == Some(&best))
        .map(|v| paths.versions_dir().join(NAME).join(v)))
}

/// Port of the MariaDB service from its manifest.
fn db_port() -> u16 {
    Catalog::builtin()
        .ok()
        .and_then(|c| {
            c.for_tool("mariadb")
                .and_then(|m| m.services.first())
                .and_then(|s| s.ports.first().copied())
        })
        .unwrap_or(DEFAULT_DB_PORT)
}

/// Write `config.inc.php` into the version folder `root`.
pub fn write_config(paths: &Paths, root: &Path) -> Result<()> {
    let state = state_dir(paths, NAME);
    let tmp = state.join("tmp");
    fs::create_dir_all(&tmp)
        .map_err(|e| InstallError::Failed(format!("creating {}: {e}", tmp.display())))?;
    let secret = secret(&state)?;
    let text = config_text(&secret, db_port(), &tmp, &state.join(USER_CONFIG));
    let path = root.join("config.inc.php");
    if fs::read_to_string(&path).is_ok_and(|old| old == text) {
        return Ok(());
    }
    // Staged in the service folder, never in the served folder: a leftover
    // temp file there would be served as plain text, secret and all.
    let staged = state.join("config.inc.php");
    write_atomic(&staged, text.as_bytes(), true)?;
    fs::rename(&staged, &path).map_err(|e| {
        let _ = fs::remove_file(&staged);
        InstallError::Failed(format!("writing {}: {e}", path.display()))
    })
}

/// The kept cookie secret, made on first use.
fn secret(state: &Path) -> Result<String> {
    let path = state.join(SECRET_FILE);
    // Only a missing or broken secret is replaced: a new one signs every
    // user out, so a file that cannot be read right now is an error.
    match fs::read_to_string(&path) {
        Ok(text) => {
            let text = text.trim();
            if text.len() == SECRET_BYTES * 2 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Ok(text.to_ascii_lowercase());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(InstallError::Failed(format!(
                "reading {}: {e}",
                path.display()
            )));
        }
    }
    let mut bytes = [0u8; SECRET_BYTES];
    getrandom::fill(&mut bytes).map_err(|e| {
        InstallError::Failed(format!("no randomness for the phpMyAdmin secret: {e}"))
    })?;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    write_atomic(&path, hex.as_bytes(), true)?;
    Ok(hex)
}

/// `s` as a PHP single-quoted string literal.
fn php_string(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn config_text(secret: &str, port: u16, tmp: &Path, user: &Path) -> String {
    let tmp = php_string(&slashes(&tmp.to_string_lossy()));
    let user = php_string(&slashes(&user.to_string_lossy()));
    format!(
        "<?php\n\
         // Written by Javal Env each time the site is written; edits are lost.\n\
         // Put your own settings in {USER_CONFIG} in the phpmyadmin service folder.\n\
         declare(strict_types=1);\n\
         \n\
         $cfg['blowfish_secret'] = hex2bin('{secret}');\n\
         $i = 1;\n\
         $cfg['Servers'][$i]['auth_type'] = 'cookie';\n\
         $cfg['Servers'][$i]['host'] = '127.0.0.1';\n\
         $cfg['Servers'][$i]['port'] = '{port}';\n\
         $cfg['Servers'][$i]['AllowNoPassword'] = false;\n\
         $cfg['VersionCheck'] = false;\n\
         $cfg['TempDir'] = {tmp};\n\
         if (is_file({user})) {{\n    include {user};\n}}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enable(paths: &Paths, modules: &[&str]) {
        let list: Vec<String> = modules.iter().map(|m| format!("\"{m}\"")).collect();
        fs::create_dir_all(paths.config_file().parent().expect("parent")).expect("mkdir");
        fs::write(
            paths.config_file(),
            format!("[modules]\nenabled = [{}]\n", list.join(", ")),
        )
        .expect("config");
    }

    #[test]
    fn site_needs_module_and_version() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        enable(&paths, &["ge.javal.env.nginx", "ge.javal.env.php"]);
        assert_eq!(site(&paths), None);
        enable(&paths, &["ge.javal.env.nginx", "ge.javal.env.php", MODULE]);
        assert_eq!(site(&paths), None);
        for v in ["5.2.1", "5.2.10", "5.1.4"] {
            fs::create_dir_all(paths.versions_dir().join(NAME).join(v)).expect("mkdir");
        }
        let s = site(&paths).expect("built in");
        assert_eq!(s.domain(), "phpmyadmin.test");
        assert_eq!(s.root, Some(paths.versions_dir().join(NAME).join("5.2.10")));
        assert!(s.php_request().is_some());
        s.validate().expect("valid");
        assert!(is_builtin(&paths, &s));
        let mut own = s.clone();
        own.root = Some(dir.path().join("www"));
        assert!(!is_builtin(&paths, &own));
        // A user site of that name is never the built-in one, wherever it points.
        let sites = site::sites_dir(&paths);
        fs::create_dir_all(&sites).expect("mkdir");
        fs::write(site::site_file(&sites, NAME), "").expect("user file");
        assert!(!is_builtin(&paths, &s));
        fs::remove_file(site::site_file(&sites, NAME)).expect("rm");

        // A broken config leaves it out instead of failing.
        fs::write(paths.config_file(), "[modules\n").expect("break");
        assert_eq!(site(&paths), None);
    }

    #[test]
    fn config_is_written_and_secret_kept() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        let root = paths.versions_dir().join(NAME).join("5.2.2");
        fs::create_dir_all(&root).expect("mkdir");
        write_config(&paths, &root).expect("write");
        let text = fs::read_to_string(root.join("config.inc.php")).expect("read");
        assert!(text.starts_with("<?php\n"));
        assert!(text.contains("['auth_type'] = 'cookie'"));
        assert!(text.contains("['host'] = '127.0.0.1'"));
        assert!(text.contains("['port'] = '3307'"));
        assert!(text.contains("['AllowNoPassword'] = false"));
        assert!(text.contains("$cfg['VersionCheck'] = false"));
        assert!(text.contains(USER_CONFIG));
        let state = state_dir(&paths, NAME);
        assert!(state.join("tmp").is_dir());
        let secret = fs::read_to_string(state.join(SECRET_FILE)).expect("secret");
        assert_eq!(secret.len(), 64);
        assert!(text.contains(&format!("hex2bin('{secret}')")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for p in [state.join(SECRET_FILE), root.join("config.inc.php")] {
                let mode = fs::metadata(&p).expect("meta").permissions().mode();
                assert_eq!(mode & 0o077, 0, "{} is private", p.display());
            }
        }
        // Nothing is staged in the served folder.
        let names: Vec<_> = fs::read_dir(&root)
            .expect("ls")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(names, ["config.inc.php"]);
        // A new version gets the same secret.
        let next = paths.versions_dir().join(NAME).join("5.2.3");
        fs::create_dir_all(&next).expect("mkdir");
        write_config(&paths, &next).expect("write");
        assert_eq!(
            fs::read_to_string(next.join("config.inc.php")).expect("read"),
            text
        );
        // A secret that cannot be read is an error, not a new secret.
        fs::remove_file(state.join(SECRET_FILE)).expect("rm");
        fs::create_dir(state.join(SECRET_FILE)).expect("dir in the way");
        assert!(write_config(&paths, &next).is_err());
        fs::remove_dir(state.join(SECRET_FILE)).expect("rmdir");
        fs::write(state.join(SECRET_FILE), &secret).expect("restore");
        // A broken secret file is replaced.
        fs::write(state.join(SECRET_FILE), "short").expect("break");
        write_config(&paths, &next).expect("write");
        let again = fs::read_to_string(state.join(SECRET_FILE)).expect("secret");
        assert_eq!(again.len(), 64);
        assert_ne!(again, secret);
    }

    #[test]
    fn php_strings_are_escaped() {
        assert_eq!(php_string(r"C:/a'b\c"), r"'C:/a\'b\\c'");
        let text = config_text(
            &"ab".repeat(32),
            3307,
            Path::new("/x/it's/tmp"),
            Path::new("/x/it's/config.user.inc.php"),
        );
        assert!(text.contains(r"$cfg['TempDir'] = '/x/it\'s/tmp';"));
        assert!(text.contains(r"include '/x/it\'s/config.user.inc.php';"));
    }
}
