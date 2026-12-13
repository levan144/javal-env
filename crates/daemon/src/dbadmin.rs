//! Database administration on a running MariaDB or PostgreSQL:
//! `db.set_password` and `db.create`.
//!
//! The daemon runs the server's own client (`mariadb` / `psql`) from the
//! installed version, signs in as the superuser with the saved password
//! (through the environment, never the command line) and sends the SQL on
//! stdin. Names are checked against a strict pattern and passwords are
//! escaped, so nothing from a request reaches SQL unquoted.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use javal_env_core::module::Catalog;
use javal_env_core::paths::Paths;
use javal_env_core::resolve::find_executable;
use javal_env_core::rpc::{DbCreateParams, DbCredentials, DbPasswordParams};
use tokio::io::AsyncWriteExt as _;

use crate::dbauth;
use crate::installer::InstallError;
use crate::services::state_dir;
use crate::supervisor::Supervisor;

type Result<T> = std::result::Result<T, InstallError>;

/// Longest one admin script may run.
const SQL_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest name for a database or user (PostgreSQL's limit is 63 bytes).
const MAX_NAME: usize = 63;
/// Hosts a MariaDB account gets: every way to reach the server on loopback.
const LOOPBACK: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    MariaDb,
    Postgres,
}

impl Kind {
    fn superuser(self) -> &'static str {
        match self {
            Self::MariaDb => "root",
            Self::Postgres => "postgres",
        }
    }

    fn scheme(self) -> &'static str {
        match self {
            Self::MariaDb => "mysql",
            Self::Postgres => "postgresql",
        }
    }
}

/// A running database server and how to reach it.
struct Server {
    service: String,
    kind: Kind,
    client: PathBuf,
    port: u16,
    state: PathBuf,
}

fn kind_of(service: &str) -> Result<(Kind, String, u16)> {
    let catalog = Catalog::builtin().map_err(|e| InstallError::Failed(e.to_string()))?;
    let (m, t) = catalog
        .service(service)
        .ok_or_else(|| InstallError::NotFound(format!("unknown service `{service}`")))?;
    let kind = match t.config.as_deref() {
        Some("mariadb") => Kind::MariaDb,
        Some("postgresql") => Kind::Postgres,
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
    Ok((kind, m.tool.clone(), port))
}

/// The running server behind `service`, with its client program.
async fn server(paths: &Paths, sup: &Supervisor, service: &str) -> Result<Server> {
    let (kind, tool, port) = kind_of(service)?;
    let info = crate::services::get(paths, sup, service).await?;
    if info.status != "running" {
        return Err(InstallError::Invalid(format!(
            "`{service}` is not running; start it with `jve start {service}`"
        )));
    }
    let version = info.version.ok_or_else(|| {
        InstallError::Failed(format!("`{service}` runs but its version is unknown"))
    })?;
    let dir = paths.versions_dir().join(&tool).join(&version);
    let names: &[&str] = match kind {
        Kind::MariaDb => &["mariadb", "mysql"],
        Kind::Postgres => &["psql"],
    };
    let client = names
        .iter()
        .find_map(|n| find_executable(&dir, n))
        .ok_or_else(|| {
            InstallError::NotFound(format!(
                "{} has no {} client, so the server cannot be managed",
                dir.display(),
                names[0]
            ))
        })?;
    Ok(Server {
        service: service.to_owned(),
        kind,
        client,
        port,
        state: state_dir(paths, service),
    })
}

/// Accept a database or user name: lower-case letters, digits and `_`,
/// starting with a letter or `_`, so it never needs quoting rules beyond
/// the plain identifier quotes, and means the same on every platform.
pub fn check_name(what: &str, name: &str) -> Result<()> {
    let mut chars = name.chars();
    let ok_first = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_');
    if !ok_first
        || name.len() > MAX_NAME
        || !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(InstallError::Invalid(format!(
            "`{name}` is not a valid {what} name: use a-z, 0-9 and `_` (up to {MAX_NAME}), \
             starting with a letter or `_`"
        )));
    }
    Ok(())
}

/// Names the servers keep for themselves.
fn check_not_reserved(what: &str, name: &str, reserved: &[&str]) -> Result<()> {
    if reserved.contains(&name) || name.starts_with("pg_") {
        return Err(InstallError::Invalid(format!(
            "`{name}` is reserved by the database server; pick another {what} name"
        )));
    }
    Ok(())
}

const RESERVED_DATABASES: &[&str] = &[
    "mysql",
    "information_schema",
    "performance_schema",
    "sys",
    "postgres",
    "template0",
    "template1",
];
const RESERVED_USERS: &[&str] = &["root", "postgres", "mysql", "public"];

/// Run `sql` as the superuser and return what the client printed.
async fn run_sql(server: &Server, sql: &str) -> Result<String> {
    let password = dbauth::read(&server.state);
    let port = server.port.to_string();
    let mut cmd = tokio::process::Command::new(&server.client);
    match server.kind {
        Kind::MariaDb => {
            cmd.args([
                "--no-defaults",
                "--protocol=TCP",
                "--host=127.0.0.1",
                &format!("--port={port}"),
                "--user=root",
                "--connect-timeout=5",
                "--batch",
                "--skip-column-names",
            ]);
            match &password {
                Some(p) => cmd.env("MYSQL_PWD", p),
                None => cmd.env_remove("MYSQL_PWD"),
            };
        }
        Kind::Postgres => {
            cmd.args([
                "-h",
                "127.0.0.1",
                "-p",
                &port,
                "-U",
                "postgres",
                "-d",
                "postgres",
                "-X",
                "-q",
                "-t",
                "-A",
                "-w",
                "-v",
                "ON_ERROR_STOP=1",
            ])
            .env("PGCONNECT_TIMEOUT", "5");
            match &password {
                Some(p) => cmd.env("PGPASSWORD", p),
                None => cmd.env_remove("PGPASSWORD"),
            };
        }
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let name = server
        .client
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut child = cmd
        .spawn()
        .map_err(|e| InstallError::Failed(format!("running {}: {e}", server.client.display())))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(sql.as_bytes())
            .await
            .map_err(|e| InstallError::Failed(format!("sending SQL to {name}: {e}")))?;
        // Dropping stdin tells the client the script is complete.
    }
    let out = tokio::time::timeout(SQL_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| {
            InstallError::Failed(format!(
                "{name} did not finish within {} s",
                SQL_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|e| InstallError::Failed(format!("waiting for {name}: {e}")))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let msg: Vec<&str> = err
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("LINE ") && !l.starts_with('^'))
            .take(2)
            .collect();
        return Err(InstallError::Failed(format!(
            "{} refused the change: {}",
            server.service,
            msg.join(" / ")
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// MariaDB admin scripts start here: escapes in string literals must mean
/// what [`dbauth::mariadb_literal`] expects, whatever `custom.cnf` sets.
const MARIADB_PRELUDE: &str =
    "SET SESSION sql_mode = REPLACE(@@SESSION.sql_mode, 'NO_BACKSLASH_ESCAPES', '');\n";

fn mariadb_set_password_sql(user: &str, hosts: &[String], password: &str) -> String {
    let lit = dbauth::mariadb_literal(password);
    let mut sql = MARIADB_PRELUDE.to_owned();
    for host in hosts {
        let host = dbauth::mariadb_literal(host);
        sql.push_str(&format!(
            "ALTER USER '{user}'@{host} IDENTIFIED BY {lit};\n"
        ));
    }
    sql
}

fn mariadb_create_sql(database: &str, user: Option<(&str, &str)>) -> String {
    let mut sql = MARIADB_PRELUDE.to_owned();
    sql.push_str(&format!(
        "CREATE DATABASE `{database}` CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;\n"
    ));
    if let Some((user, password)) = user {
        let lit = dbauth::mariadb_literal(password);
        for host in LOOPBACK {
            sql.push_str(&format!(
                "CREATE USER IF NOT EXISTS '{user}'@'{host}' IDENTIFIED BY {lit};\n\
                 ALTER USER '{user}'@'{host}' IDENTIFIED BY {lit};\n\
                 GRANT ALL PRIVILEGES ON `{database}`.* TO '{user}'@'{host}';\n"
            ));
        }
    }
    sql
}

fn postgres_set_password_sql(user: &str, password: &str) -> String {
    format!(
        "ALTER ROLE \"{user}\" PASSWORD {};\n",
        dbauth::postgres_literal(password)
    )
}

fn postgres_create_sql(database: &str, user: Option<(&str, &str, bool)>) -> String {
    let mut sql = String::new();
    let owner = match user {
        Some((user, password, exists)) => {
            let verb = if exists { "ALTER" } else { "CREATE" };
            sql.push_str(&format!(
                "{verb} ROLE \"{user}\" LOGIN PASSWORD {};\n",
                dbauth::postgres_literal(password)
            ));
            user
        }
        None => "postgres",
    };
    sql.push_str(&format!(
        "CREATE DATABASE \"{database}\" OWNER \"{owner}\" ENCODING 'UTF8' TEMPLATE template0;\n\
         REVOKE ALL ON DATABASE \"{database}\" FROM PUBLIC;\n"
    ));
    sql
}

fn details(
    server: &Server,
    user: &str,
    password: Option<String>,
    database: Option<&str>,
) -> DbCredentials {
    let host = "127.0.0.1".to_owned();
    let url = dbauth::url(
        server.kind.scheme(),
        user,
        password.as_deref(),
        &host,
        server.port,
        database,
    );
    DbCredentials {
        service: server.service.clone(),
        host,
        port: server.port,
        user: user.to_owned(),
        password,
        database: database.map(str::to_owned),
        url,
        note: None,
    }
}

/// `db.set_password`.
pub async fn set_password(
    paths: &Paths,
    sup: &Supervisor,
    p: DbPasswordParams,
) -> Result<DbCredentials> {
    let (kind, _, _) = kind_of(&p.service)?;
    let password = match p.password {
        Some(pw) => {
            dbauth::check_password(&pw)?;
            pw
        }
        None => dbauth::generate()?,
    };
    let user = p.user.unwrap_or_else(|| kind.superuser().to_owned());
    let is_super = user == kind.superuser();
    if !is_super {
        check_name("user", &user)?;
    }
    let state = state_dir(paths, &p.service);

    // Before the first start: keep it for the data folder to come.
    if is_super && !state.join("data").exists() {
        std::fs::create_dir_all(&state)
            .map_err(|e| InstallError::Failed(format!("creating {}: {e}", state.display())))?;
        dbauth::store_pending(&state, &password)?;
        return dbauth::credentials(paths, &p.service);
    }

    let server = server(paths, sup, &p.service).await?;
    match kind {
        Kind::MariaDb => {
            // Every host the account has, so no old password stays valid.
            let lookup = format!(
                "SELECT Host FROM mysql.global_priv WHERE User = '{user}' ORDER BY Host;\n"
            );
            let hosts: Vec<String> = run_sql(&server, &lookup)
                .await?
                .lines()
                .map(str::trim)
                .filter(|h| !h.is_empty())
                .map(str::to_owned)
                .collect();
            if hosts.is_empty() {
                return Err(InstallError::NotFound(format!(
                    "MariaDB has no user `{user}`"
                )));
            }
            run_sql(&server, &mariadb_set_password_sql(&user, &hosts, &password)).await?;
        }
        Kind::Postgres => {
            if !user_exists(&server, &user).await? {
                return Err(InstallError::NotFound(format!(
                    "PostgreSQL has no user `{user}`"
                )));
            }
            run_sql(&server, &postgres_set_password_sql(&user, &password)).await?;
        }
    }
    if is_super {
        // The server already uses the new password: say it if saving fails.
        dbauth::store(&server.state, &password).map_err(|e| {
            InstallError::Failed(format!(
                "the {user} password is now `{password}`, but saving it failed: {e}"
            ))
        })?;
    }
    Ok(details(&server, &user, Some(password), None))
}

/// `db.create`.
pub async fn create(paths: &Paths, sup: &Supervisor, p: DbCreateParams) -> Result<DbCredentials> {
    let (kind, _, _) = kind_of(&p.service)?;
    check_name("database", &p.database)?;
    check_not_reserved("database", &p.database, RESERVED_DATABASES)?;
    if let Some(user) = &p.user {
        check_name("user", user)?;
        check_not_reserved("user", user, RESERVED_USERS)?;
    } else if p.password.is_some() {
        return Err(InstallError::Invalid(
            "a password needs a user to go with it".to_owned(),
        ));
    }
    let password = match (&p.user, p.password) {
        (None, _) => None,
        (Some(_), Some(pw)) => {
            dbauth::check_password(&pw)?;
            Some(pw)
        }
        (Some(_), None) => Some(dbauth::generate()?),
    };
    let server = server(paths, sup, &p.service).await?;
    let db = p.database.as_str();
    let exists_sql = match kind {
        Kind::MariaDb => format!(
            "SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = '{db}';\n"
        ),
        Kind::Postgres => format!("SELECT count(*) FROM pg_database WHERE datname = '{db}';\n"),
    };
    if run_sql(&server, &exists_sql).await?.trim() != "0" {
        return Err(InstallError::Invalid(format!(
            "database `{db}` already exists in {}",
            p.service
        )));
    }
    let user_pw = p.user.as_deref().zip(password.as_deref());
    let user_existed = match user_pw {
        Some((user, _)) => user_exists(&server, user).await?,
        None => false,
    };
    let sql = match kind {
        Kind::MariaDb => mariadb_create_sql(db, user_pw),
        Kind::Postgres => postgres_create_sql(db, user_pw.map(|(u, pw)| (u, pw, user_existed))),
    };
    run_sql(&server, &sql).await?;
    Ok(match (&p.user, password) {
        (Some(user), pw) => {
            let mut d = details(&server, user, pw, Some(db));
            if user_existed {
                d.note = Some(format!(
                    "user `{user}` already existed; its password is now this one, so update \
                     anything else that signs in as `{user}`"
                ));
            }
            d
        }
        (None, _) => {
            let superuser = kind.superuser();
            details(&server, superuser, dbauth::read(&server.state), Some(db))
        }
    })
}

/// Whether the server has an account named `user` (a checked name).
async fn user_exists(server: &Server, user: &str) -> Result<bool> {
    let q = match server.kind {
        Kind::MariaDb => format!("SELECT COUNT(*) FROM mysql.global_priv WHERE User = '{user}';\n"),
        Kind::Postgres => format!("SELECT count(*) FROM pg_roles WHERE rolname = '{user}';\n"),
    };
    Ok(run_sql(server, &q).await?.trim() != "0")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_strict() {
        for ok in ["shop", "_x", "a1_b2", &"a".repeat(63)] {
            assert!(check_name("database", ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "Shop",
            "1db",
            "a-b",
            "a b",
            "a'b",
            "a`b",
            "a\"b",
            &"a".repeat(64),
        ] {
            assert!(check_name("database", bad).is_err(), "{bad}");
        }
        assert!(check_not_reserved("user", "root", RESERVED_USERS).is_err());
        assert!(check_not_reserved("database", "pg_x", RESERVED_DATABASES).is_err());
        assert!(check_not_reserved("database", "shop", RESERVED_DATABASES).is_ok());
    }

    #[test]
    fn mariadb_scripts() {
        let sql = mariadb_create_sql("shop", Some(("shop", "p'w\\")));
        assert!(sql.starts_with(MARIADB_PRELUDE));
        assert!(sql.contains("CREATE DATABASE `shop` CHARACTER SET utf8mb4"));
        for host in LOOPBACK {
            assert!(
                sql.contains(&format!(
                    "CREATE USER IF NOT EXISTS 'shop'@'{host}' IDENTIFIED BY 'p\\'w\\\\';"
                )),
                "{sql}"
            );
            assert!(sql.contains(&format!(
                "GRANT ALL PRIVILEGES ON `shop`.* TO 'shop'@'{host}';"
            )));
        }
        assert!(!mariadb_create_sql("shop", None).contains("USER"));
        let sql = mariadb_set_password_sql("root", &["localhost".into(), "%".into()], "x");
        assert!(sql.contains("ALTER USER 'root'@'localhost' IDENTIFIED BY 'x';"));
        assert!(sql.contains("ALTER USER 'root'@'%' IDENTIFIED BY 'x';"));
    }

    #[test]
    fn postgres_scripts() {
        let sql = postgres_create_sql("shop", Some(("app", "p'w\\", false)));
        assert!(
            sql.contains("CREATE ROLE \"app\" LOGIN PASSWORD E'p\\'w\\\\';"),
            "{sql}"
        );
        assert!(sql.contains("CREATE DATABASE \"shop\" OWNER \"app\""));
        assert!(sql.contains("REVOKE ALL ON DATABASE \"shop\" FROM PUBLIC;"));
        let sql = postgres_create_sql("shop", Some(("app", "x", true)));
        assert!(sql.starts_with("ALTER ROLE \"app\" LOGIN PASSWORD E'x';"));
        assert!(postgres_create_sql("shop", None).contains("OWNER \"postgres\""));
        assert_eq!(
            postgres_set_password_sql("postgres", "a"),
            "ALTER ROLE \"postgres\" PASSWORD E'a';\n"
        );
    }
}
