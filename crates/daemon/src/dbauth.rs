//! Database superuser passwords.
//!
//! When the daemon creates a MariaDB or PostgreSQL data folder it also
//! creates a random password for the superuser (`root` / `postgres`) and
//! keeps it in `<state>/password`, readable only by the user (owner-only on
//! Unix; on Windows the data folder under `%LOCALAPPDATA%` is private to the
//! user already). `db.credentials` reads it back for the CLI and other
//! clients. Data folders made before this existed have no password file and
//! keep whatever their superuser had.
//!
//! A password chosen before the first start (`db.set_password`) waits in
//! `<state>/password.next`; the first start uses it instead of a random one.

use std::path::Path;

use javal_env_core::module::Catalog;
use javal_env_core::paths::Paths;
use javal_env_core::rpc::DbCredentials;

use crate::installer::InstallError;
use crate::services::state_dir;

type Result<T> = std::result::Result<T, InstallError>;

/// File in a database's state folder that holds the superuser password.
pub const PASSWORD_FILE: &str = "password";
/// Superuser password chosen before the data folder exists.
pub const PENDING_FILE: &str = "password.next";
/// Longest password a user may choose.
pub const MAX_PASSWORD: usize = 128;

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
    read_file(&state.join(PASSWORD_FILE))
}

/// The superuser password chosen for the first start, if any.
pub fn pending(state: &Path) -> Option<String> {
    read_file(&state.join(PENDING_FILE))
}

/// Keep `password` for the first start (owner-only, like [`store`]).
pub fn store_pending(state: &Path, password: &str) -> Result<()> {
    crate::tls::write_atomic(&state.join(PENDING_FILE), password.as_bytes(), true)
}

/// Drop the pending password once the first start used it, unless it was
/// replaced meanwhile (then the new one waits for the next data folder).
pub fn clear_pending(state: &Path, used: &str) {
    if pending(state).as_deref() == Some(used) {
        let _ = std::fs::remove_file(state.join(PENDING_FILE));
    }
}

/// The password for a new data folder: the one chosen beforehand, else a
/// random one.
pub fn for_new_data(state: &Path) -> Result<String> {
    match pending(state) {
        Some(p) => Ok(p),
        None => generate(),
    }
}

fn read_file(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let pw = text.trim();
    (!pw.is_empty()).then(|| pw.to_owned())
}

/// Accept a password someone chose: 1 to [`MAX_PASSWORD`] printable ASCII
/// characters without spaces, so it survives config files, URLs, `initdb
/// --pwfile` (one line) and every client.
pub fn check_password(password: &str) -> Result<()> {
    if password.is_empty() || password.len() > MAX_PASSWORD {
        return Err(InstallError::Invalid(format!(
            "a password needs 1 to {MAX_PASSWORD} characters"
        )));
    }
    if !password.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(InstallError::Invalid(
            "a password may only use printable ASCII characters, without spaces".to_owned(),
        ));
    }
    Ok(())
}

/// `password` as a MariaDB string literal. The session must not use
/// `NO_BACKSLASH_ESCAPES` (bootstrap never does; admin scripts turn it off).
pub fn mariadb_literal(password: &str) -> String {
    let mut s = String::with_capacity(password.len() + 2);
    s.push('\'');
    for c in password.chars() {
        if matches!(c, '\'' | '\\') {
            s.push('\\');
        }
        s.push(c);
    }
    s.push('\'');
    s
}

/// `user[:password]@host:port/database` part of a connection URL, with the
/// password percent-encoded.
pub fn url(
    scheme: &str,
    user: &str,
    password: Option<&str>,
    host: &str,
    port: u16,
    database: Option<&str>,
) -> String {
    let pw = password
        .map(|p| {
            let mut out = String::from(":");
            for b in p.bytes() {
                if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                    out.push(char::from(b));
                } else {
                    out.push_str(&format!("%{b:02X}"));
                }
            }
            out
        })
        .unwrap_or_default();
    format!(
        "{scheme}://{user}{pw}@{host}:{port}/{}",
        database.unwrap_or_default()
    )
}

/// PostgreSQL's SCRAM-SHA-256 verifier for `password` (RFC 5802/7677,
/// 4096 iterations, 16-byte random salt), so `ALTER ROLE ... PASSWORD`
/// never carries the password itself and a statement log cannot leak it.
/// SASLprep leaves the printable ASCII that [`check_password`] allows (and
/// generated passwords) unchanged.
pub fn postgres_scram_verifier(password: &str) -> Result<String> {
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt)
        .map_err(|e| InstallError::Failed(format!("no randomness for a salt: {e}")))?;
    Ok(scram_verifier(password, &salt, 4096))
}

fn scram_verifier(password: &str, salt: &[u8], iterations: u32) -> String {
    use ring::{digest, hmac, pbkdf2};
    let mut salted = [0u8; 32];
    let rounds = std::num::NonZeroU32::new(iterations).unwrap_or(std::num::NonZeroU32::MIN);
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        rounds,
        salt,
        password.as_bytes(),
        &mut salted,
    );
    let key = hmac::Key::new(hmac::HMAC_SHA256, &salted);
    let client_key = hmac::sign(&key, b"Client Key");
    let stored_key = digest::digest(&digest::SHA256, client_key.as_ref());
    let server_key = hmac::sign(&key, b"Server Key");
    format!(
        "SCRAM-SHA-256${iterations}:{}${}:{}",
        base64(salt),
        base64(stored_key.as_ref()),
        base64(server_key.as_ref())
    )
}

/// Standard base64 with padding.
fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (i, shift) in [18u32, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(char::from(T[((n >> shift) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// SQL that MariaDB runs once in `--bootstrap` mode right after
/// `mariadb-install-db`: drop accounts that would allow other ways in
/// (`root` at the machine's own name, however install-db escaped it, and
/// anonymous users), then give every loopback `root` the password.
pub fn mariadb_bootstrap_sql(password: &str) -> String {
    let lit = mariadb_literal(password);
    format!(
        "FLUSH PRIVILEGES;\n\
         DELETE FROM mysql.global_priv WHERE User = '' \
         OR (User = 'root' AND Host NOT IN ('localhost', '127.0.0.1', '::1'));\n\
         FLUSH PRIVILEGES;\n\
         ALTER USER IF EXISTS 'root'@'localhost' IDENTIFIED BY {lit}, \
         'root'@'127.0.0.1' IDENTIFIED BY {lit}, \
         'root'@'::1' IDENTIFIED BY {lit};\n"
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
    let mut password = read(&state).filter(|_| has_data);
    let note = if password.is_some() {
        None
    } else if !has_data && let Some(p) = pending(&state) {
        password = Some(p);
        Some(format!(
            "the first `jve start {service}` creates the database with this password"
        ))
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
    let url = url(scheme, user, password.as_deref(), &host, port, None);
    Ok(DbCredentials {
        service: service.to_owned(),
        host,
        port,
        user: user.to_owned(),
        password,
        database: None,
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
    fn chosen_passwords_are_checked_and_escaped() {
        assert!(check_password("p@ss'w\\rd!").is_ok());
        for bad in [
            "",
            "has space",
            "tab\t",
            "new\nline",
            "ünï",
            &"x".repeat(129),
        ] {
            assert!(check_password(bad).is_err(), "{bad:?}");
        }
        assert_eq!(mariadb_literal(r"a'b\c"), r"'a\'b\\c'");
        assert_eq!(
            url(
                "mysql",
                "root",
                Some("a@b:c/d"),
                "127.0.0.1",
                3307,
                Some("shop")
            ),
            "mysql://root:a%40b%3Ac%2Fd@127.0.0.1:3307/shop"
        );
        assert_eq!(
            url("postgresql", "postgres", None, "127.0.0.1", 5432, None),
            "postgresql://postgres@127.0.0.1:5432/"
        );
    }

    #[test]
    fn scram_verifier_matches_rfc_7677() {
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b"abc"), "YWJj");
        assert_eq!(base64(b"a"), "YQ==");
        // RFC 7677 section 3: user password "pencil".
        let salt = [
            0x5b, 0x6d, 0x99, 0x68, 0x9d, 0x12, 0x35, 0x8e, 0xec, 0xa0, 0x4b, 0x14, 0x12, 0x36,
            0xfa, 0x81,
        ];
        assert_eq!(base64(&salt), "W22ZaJ0SNY7soEsUEjb6gQ==");
        assert_eq!(
            scram_verifier("pencil", &salt, 4096),
            "SCRAM-SHA-256$4096:W22ZaJ0SNY7soEsUEjb6gQ==$\
             WG5d8oPm3OtcPnkdi4Uo7BkeZkBFzpcXkuLmtbsT4qY=:\
             wfPLwcE6nTWhTAmQ7tl2KeoiWGPlZqQxSrmfPwDl2dU="
        );
        let v = postgres_scram_verifier("x").expect("verifier");
        assert!(v.starts_with("SCRAM-SHA-256$4096:") && !v.contains('\''));
    }

    #[test]
    fn pending_password_is_used_once() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        let state = state_dir(&paths, "mariadb");
        std::fs::create_dir_all(&state).expect("state");
        assert_eq!(for_new_data(&state).expect("gen").len(), LENGTH);
        store_pending(&state, "Mine!123").expect("pending");
        assert_eq!(for_new_data(&state).expect("pending"), "Mine!123");
        let c = credentials(&paths, "mariadb").expect("creds");
        assert_eq!(c.password.as_deref(), Some("Mine!123"));
        assert!(c.note.is_some_and(|n| n.contains("first")));
        // Replaced meanwhile: the newer choice stays.
        clear_pending(&state, "Other!1");
        assert_eq!(pending(&state).as_deref(), Some("Mine!123"));
        clear_pending(&state, "Mine!123");
        assert_eq!(pending(&state), None);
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
