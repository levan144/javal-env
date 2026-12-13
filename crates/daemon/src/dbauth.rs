//! Database superuser passwords.
//!
//! When the daemon creates a MariaDB or PostgreSQL data folder it also
//! creates a random password for the superuser (`root` / `postgres`) and
//! keeps it in `<state>/password`, readable only by the user (owner-only on
//! Unix; on Windows the data folder under `%LOCALAPPDATA%` is private to the
//! user already). `db.credentials` reads it back for the CLI and other
//! clients. Data folders made before this existed have no password file and
//! keep whatever their superuser had.

use std::path::Path;

use javal_env_core::module::Catalog;
use javal_env_core::paths::Paths;
use javal_env_core::rpc::DbCredentials;

use crate::installer::InstallError;
use crate::services::state_dir;

type Result<T> = std::result::Result<T, InstallError>;

/// File in a database's state folder that holds the superuser password.
pub const PASSWORD_FILE: &str = "password";

/// Length of a generated password. Letters and digits only, so it needs no
/// quoting in SQL, URLs, config files or shells.
const LENGTH: usize = 24;
const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// A new random password (about 143 bits).
pub fn generate() -> Result<String> {
    let mut out = String::with_capacity(LENGTH);
    let mut buf = [0u8; 64];
    while out.len() < LENGTH {
        getrandom::fill(&mut buf)
            .map_err(|e| InstallError::Failed(format!("no randomness for a password: {e}")))?;
        // 248 = 4 * 62: rejecting the rest keeps every character equally likely.
        for b in buf.iter().filter(|b| **b < 248) {
            if out.len() == LENGTH {
                break;
            }
            out.push(char::from(ALPHABET[usize::from(*b) % ALPHABET.len()]));
        }
    }
    Ok(out)
}

/// Save the password owner-only in `<state>/password`.
pub fn store(state: &Path, password: &str) -> Result<()> {
    crate::tls::write_atomic(&state.join(PASSWORD_FILE), password.as_bytes(), true)
}

/// The saved password, if the daemon made one for this data folder.
pub fn read(state: &Path) -> Option<String> {
    let text = std::fs::read_to_string(state.join(PASSWORD_FILE)).ok()?;
    let pw = text.trim();
    (!pw.is_empty()).then(|| pw.to_owned())
}

/// SQL that MariaDB runs once in `--bootstrap` mode right after
/// `mariadb-install-db`: drop accounts that would allow other ways in
/// (`root` at the machine's own name, however install-db escaped it, and
/// anonymous users), then give every loopback `root` the password.
/// `password` is letters and digits only.
pub fn mariadb_bootstrap_sql(password: &str) -> String {
    debug_assert!(password.chars().all(|c| c.is_ascii_alphanumeric()));
    format!(
        "FLUSH PRIVILEGES;\n\
         DELETE FROM mysql.global_priv WHERE User = '' \
         OR (User = 'root' AND Host NOT IN ('localhost', '127.0.0.1', '::1'));\n\
         FLUSH PRIVILEGES;\n\
         ALTER USER IF EXISTS 'root'@'localhost' IDENTIFIED BY '{password}', \
         'root'@'127.0.0.1' IDENTIFIED BY '{password}', \
         'root'@'::1' IDENTIFIED BY '{password}';\n"
    )
}

/// Forget the saved password before a new data folder is made, so a
/// failed attempt never leaves one that belongs to no database.
pub fn forget(state: &Path) {
    let _ = std::fs::remove_file(state.join(PASSWORD_FILE));
}

/// Connection details for a database service (`db.credentials`).
pub fn credentials(paths: &Paths, service: &str) -> Result<DbCredentials> {
    let catalog = Catalog::builtin().map_err(|e| InstallError::Failed(e.to_string()))?;
    let (_, t) = catalog
        .service(service)
        .ok_or_else(|| InstallError::NotFound(format!("unknown service `{service}`")))?;
    let (user, scheme) = match t.config.as_deref() {
        Some("mariadb") => ("root", "mysql"),
        Some("postgresql") => ("postgres", "postgresql"),
        _ => {
            return Err(InstallError::Invalid(format!(
                "`{service}` is not a database; try `mariadb` or `postgresql`"
            )));
        }
    };
    let port =
        t.ports.first().copied().ok_or_else(|| {
            InstallError::Failed(format!("the `{service}` manifest lists no port"))
        })?;
    let state = state_dir(paths, service);
    let has_data = state.join("data").exists();
    // A password only counts with the data folder it was made for.
    let password = read(&state).filter(|_| has_data);
    let note = if password.is_some() {
        None
    } else if has_data {
        Some(format!(
            "this data folder was made before Javal Env set passwords, so `{user}` keeps \
             the password it had (none unless you set one)"
        ))
    } else {
        Some(format!(
            "the first `jve start {service}` creates the database and a password for `{user}`"
        ))
    };
    let host = "127.0.0.1".to_owned();
    let url = format!(
        "{scheme}://{user}{}@{host}:{port}/",
        password
            .as_deref()
            .map(|p| format!(":{p}"))
            .unwrap_or_default()
    );
    Ok(DbCredentials {
        service: service.to_owned(),
        host,
        port,
        user: user.to_owned(),
        password,
        url,
        note,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_are_long_random_and_plain() {
        let a = generate().expect("a");
        let b = generate().expect("b");
        assert_eq!(a.len(), LENGTH);
        assert_ne!(a, b);
        assert!(a.bytes().all(|c| ALPHABET.contains(&c)));
    }

    #[test]
    fn store_and_read() {
        let dir = tempfile::tempdir().expect("tmp");
        assert_eq!(read(dir.path()), None);
        // A stale temp file with wide permissions does not leak its mode.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let stale = dir.path().join(".password.tmp");
            std::fs::write(&stale, "old").expect("stale");
            std::fs::set_permissions(&stale, std::fs::Permissions::from_mode(0o644))
                .expect("chmod");
        }
        store(dir.path(), "Secret123").expect("store");
        assert_eq!(read(dir.path()).as_deref(), Some("Secret123"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(PASSWORD_FILE))
                .expect("meta")
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "owner only: {mode:o}");
        }
    }

    #[test]
    fn bootstrap_sql_sets_every_loopback_root() {
        let sql = mariadb_bootstrap_sql("Pw1");
        for host in ["localhost", "127.0.0.1", "::1"] {
            assert!(
                sql.contains(&format!("'root'@'{host}' IDENTIFIED BY 'Pw1'")),
                "{sql}"
            );
        }
        assert!(sql.starts_with("FLUSH PRIVILEGES;"));
        // Accounts are removed before the password is set.
        assert!(sql.find("DELETE FROM mysql.global_priv") < sql.find("ALTER USER"));
    }

    #[test]
    fn credentials_for_databases_only() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        let c = credentials(&paths, "mariadb").expect("mariadb");
        assert_eq!((c.user.as_str(), c.port), ("root", 3307));
        assert!(c.password.is_none() && c.note.is_some());
        let state = state_dir(&paths, "postgresql");
        store(&state, "Pw9").expect("store");
        // No data folder: the file is not reported.
        assert!(
            credentials(&paths, "postgresql")
                .expect("pg")
                .password
                .is_none()
        );
        std::fs::create_dir_all(state.join("data")).expect("data");
        let c = credentials(&paths, "postgresql").expect("pg");
        assert_eq!(c.password.as_deref(), Some("Pw9"));
        assert_eq!(c.url, "postgresql://postgres:Pw9@127.0.0.1:5432/");
        assert!(c.note.is_none());
        assert!(matches!(
            credentials(&paths, "nginx"),
            Err(InstallError::Invalid(_))
        ));
        assert!(matches!(
            credentials(&paths, "nope"),
            Err(InstallError::NotFound(_))
        ));
    }
}
