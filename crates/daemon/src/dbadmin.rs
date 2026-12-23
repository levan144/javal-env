//! Database administration on a running MariaDB or PostgreSQL:
//! `db.set_password` and `db.create`.
//!
//! The daemon runs the server's own client (`mariadb` / `psql`) from the
//! installed version, signs in as the superuser with the saved password
//! (through the environment, never the command line) and sends the SQL on
//! stdin. Names are checked against a strict pattern and passwords are
//! escaped, so nothing from a request reaches SQL unquoted.

use std::path::{Path, PathBuf};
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
/// The system tables are few and small, whatever the databases hold.
const UPGRADE_TIMEOUT: Duration = Duration::from_secs(120);
/// Longest name for a database or user (PostgreSQL's limit is 63 bytes).
pub(crate) const MAX_NAME: usize = 63;
/// Hosts a MariaDB account gets: every way to reach the server on loopback.
const LOOPBACK: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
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
pub(crate) struct Server {
    pub service: String,
    pub kind: Kind,
    client: PathBuf,
    pub port: u16,
    state: PathBuf,
}

impl Server {
    /// Another program of the installed version, by its names from new to old.
    pub fn program(&self, names: &[&str]) -> Result<PathBuf> {
        let dir = self.client.parent().unwrap_or(Path::new(""));
        names
            .iter()
            .find_map(|n| find_executable(dir, n))
            .ok_or_else(|| InstallError::NotFound(format!("{} has no {}", dir.display(), names[0])))
    }

    /// `program` signed in as the superuser. The password goes through the
    /// environment, never the command line.
    pub fn command(&self, program: &Path) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(program);
        let password = match self.kind {
            Kind::MariaDb => {
                cmd.args(["--no-defaults", "--protocol=TCP", "--host=127.0.0.1"])
                    .arg(format!("--port={}", self.port))
                    .arg("--user=root");
                "MYSQL_PWD"
            }
            Kind::Postgres => {
                cmd.args(["-h", "127.0.0.1", "-U", "postgres", "-w", "-p"])
                    .arg(self.port.to_string())
                    .env("PGCONNECT_TIMEOUT", "5");
                "PGPASSWORD"
            }
        };
        match dbauth::read(&self.state) {
            Some(p) => cmd.env(password, p),
            None => cmd.env_remove(password),
        };
        crate::process::prepare(&mut cmd);
        cmd
    }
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
pub(crate) async fn server(paths: &Paths, sup: &Supervisor, service: &str) -> Result<Server> {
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

/// Makes `psql` end at the first error, with a status that says so.
pub(crate) const STOP_ON_ERROR: [&str; 2] = ["-v", "ON_ERROR_STOP=1"];

pub(crate) const RESERVED_DATABASES: &[&str] = &[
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
pub(crate) async fn run_sql(server: &Server, sql: &str) -> Result<String> {
    let database = match server.kind {
        Kind::MariaDb => "mysql",
        Kind::Postgres => "postgres",
    };
    run_sql_in(server, database, sql).await
}

/// [`run_sql`] in `database`, a checked name.
pub(crate) async fn run_sql_in(server: &Server, database: &str, sql: &str) -> Result<String> {
    let mut cmd = server.command(&server.client);
    match server.kind {
        Kind::MariaDb => cmd.args([
            "--connect-timeout=5",
            "--batch",
            "--skip-column-names",
            "--",
            database,
        ]),
        Kind::Postgres => cmd
            .args(["-d", database, "-X", "-q", "-t", "-A"])
            .args(STOP_ON_ERROR),
    };
    run_client(cmd, &server.client, &server.service, sql, SQL_TIMEOUT).await
}

/// Update the system tables of a MariaDB server that runs a newer release
/// than its data did before. The user's own tables need nothing.
pub(crate) async fn upgrade_system_tables(
    paths: &Paths,
    sup: &Supervisor,
    service: &str,
) -> Result<()> {
    let server = server(paths, sup, service).await?;
    let program = server.program(&["mariadb-upgrade"])?;
    let mut cmd = server.command(&program);
    cmd.arg("--upgrade-system-tables");
    run_client(cmd, &program, service, "", UPGRADE_TIMEOUT).await?;
    Ok(())
}

/// Run a client program with `input` and return what it printed.
async fn run_client(
    mut cmd: tokio::process::Command,
    program: &Path,
    service: &str,
    input: &str,
    limit: Duration,
) -> Result<String> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let name = program
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut child = cmd
        .spawn()
        .map_err(|e| InstallError::Failed(format!("running {}: {e}", program.display())))?;
    let mut sent = Ok(());
    if let Some(mut stdin) = child.stdin.take() {
        // A client that quits early (refused sign-in) closes its stdin; its
        // exit status and stderr then say why, so a write error waits.
        sent = stdin.write_all(input.as_bytes()).await;
        // Dropping stdin tells the client the script is complete.
    }
    let out = tokio::time::timeout(limit, child.wait_with_output())
        .await
        .map_err(|_| {
            InstallError::Failed(format!(
                "{name} did not finish within {} s",
                limit.as_secs()
            ))
        })?
        .map_err(|e| InstallError::Failed(format!("waiting for {name}: {e}")))?;
    if !out.status.success() {
        return Err(InstallError::Failed(format!(
            "{} answered: {}",
            service,
            client_error(&out.stderr)
        )));
    }
    sent.map_err(|e| InstallError::Failed(format!("sending SQL to {name}: {e}")))?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The first lines a client program printed about its failure.
pub(crate) fn client_error(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("LINE ") && !l.starts_with('^'))
        .take(2)
        .collect();
    lines.join(" / ")
}

/// MariaDB admin scripts start here: escapes in string literals must mean
/// what [`dbauth::mariadb_literal`] expects, whatever `custom.cnf` sets.
const MARIADB_PRELUDE: &str =
    "SET SESSION sql_mode = REPLACE(@@SESSION.sql_mode, 'NO_BACKSLASH_ESCAPES', '');\n";

/// `'user'@'host1' IDENTIFIED BY ..., 'user'@'host2' ...`: one statement,
/// so either every host gets the password or none does.
fn mariadb_accounts(user: &str, hosts: &[String], lit: &str) -> String {
    hosts
        .iter()
        .map(|h| {
            format!(
                "'{user}'@{} IDENTIFIED BY {lit}",
                dbauth::mariadb_literal(h)
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn mariadb_set_password_sql(user: &str, hosts: &[String], password: &str) -> String {
    let lit = dbauth::mariadb_literal(password);
    format!(
        "{MARIADB_PRELUDE}ALTER USER {};\n",
        mariadb_accounts(user, hosts, &lit)
    )
}

fn mariadb_create_db_sql(database: &str) -> String {
    format!("CREATE DATABASE `{database}` CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;\n")
}

/// Give `user` (at every host in `hosts`, which include the loopback ones)
/// `password` and all rights on `database` alone. In a database-level
/// GRANT `_` is a wildcard, so it is escaped.
fn mariadb_user_sql(database: &str, user: &str, hosts: &[String], password: &str) -> String {
    let lit = dbauth::mariadb_literal(password);
    let pattern = database.replace('_', "\\_");
    let mut sql = MARIADB_PRELUDE.to_owned();
    for host in LOOPBACK {
        sql.push_str(&format!(
            "CREATE USER IF NOT EXISTS '{user}'@'{host}' IDENTIFIED BY {lit};\n"
        ));
    }
    for host in hosts {
        sql.push_str(&format!(
            "GRANT ALL PRIVILEGES ON `{pattern}`.* TO '{user}'@{};\n",
            dbauth::mariadb_literal(host)
        ));
    }
    // Last, and one statement: if anything before fails, an existing
    // user keeps the password it had.
    sql.push_str(&format!(
        "ALTER USER {};\n",
        mariadb_accounts(user, hosts, &lit)
    ));
    sql
}

/// `verifier` comes from [`dbauth::postgres_scram_verifier`]: base64,
/// digits, `$` and `:` only, so it needs no escaping.
fn postgres_role_sql(user: &str, verifier: &str, exists: bool) -> String {
    let verb = if exists { "ALTER" } else { "CREATE" };
    format!("{verb} ROLE \"{user}\" LOGIN PASSWORD '{verifier}';\n")
}

fn postgres_create_db_sql(database: &str, owner: &str) -> String {
    format!(
        "CREATE DATABASE \"{database}\" OWNER \"{owner}\" ENCODING 'UTF8' TEMPLATE template0;\n\
         REVOKE ALL ON DATABASE \"{database}\" FROM PUBLIC;\n"
    )
}

/// Every host the MariaDB account `user` has (empty: no such user).
async fn mariadb_hosts(server: &Server, user: &str) -> Result<Vec<String>> {
    let q = format!("SELECT Host FROM mysql.global_priv WHERE User = '{user}' ORDER BY Host;\n");
    Ok(run_sql(server, &q)
        .await?
        .lines()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(str::to_owned)
        .collect())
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
        check_not_reserved("user", &user, RESERVED_USERS)?;
    }
    let state = state_dir(paths, &p.service);

    // Before the first start: keep it for the data folder to come.
    if is_super && !state.join("data").exists() {
        if state.join("data.tmp").exists() {
            return Err(InstallError::Invalid(format!(
                "`{}` is creating its data folder right now; set the password once \
                 `jve start {}` has finished",
                p.service, p.service
            )));
        }
        std::fs::create_dir_all(&state)
            .map_err(|e| InstallError::Failed(format!("creating {}: {e}", state.display())))?;
        dbauth::store_pending(&state, &password)?;
        return dbauth::credentials(paths, &p.service);
    }

    let server = server(paths, sup, &p.service).await?;
    match kind {
        Kind::MariaDb => {
            // Every host the account has, so no old password stays valid.
            let hosts = mariadb_hosts(&server, &user).await?;
            if hosts.is_empty() {
                return Err(InstallError::NotFound(format!(
                    "MariaDB has no user `{user}`"
                )));
            }
            run_sql(&server, &mariadb_set_password_sql(&user, &hosts, &password)).await?;
        }
        Kind::Postgres => {
            if !is_super && !user_exists(&server, &user).await? {
                return Err(InstallError::NotFound(format!(
                    "PostgreSQL has no user `{user}`"
                )));
            }
            let verifier = dbauth::postgres_scram_verifier(&password)?;
            run_sql(
                &server,
                &format!("ALTER ROLE \"{user}\" PASSWORD '{verifier}';\n"),
            )
            .await?;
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

/// Whether the server has the database `db`, a checked name.
pub(crate) async fn exists(server: &Server, db: &str) -> Result<bool> {
    let sql = match server.kind {
        Kind::MariaDb => format!(
            "SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = '{db}';\n"
        ),
        Kind::Postgres => format!("SELECT count(*) FROM pg_database WHERE datname = '{db}';\n"),
    };
    Ok(run_sql(server, &sql).await?.trim() != "0")
}

/// Create the database `db`, a checked name that does not exist.
pub(crate) async fn create_empty(server: &Server, db: &str) -> Result<()> {
    let sql = match server.kind {
        Kind::MariaDb => mariadb_create_db_sql(db),
        Kind::Postgres => postgres_create_db_sql(db, "postgres"),
    };
    run_sql(server, &sql).await.map(drop)
}

/// Drop the database `db`, a checked name.
pub(crate) async fn drop_database(server: &Server, db: &str) -> Result<()> {
    let sql = match server.kind {
        Kind::MariaDb => format!("DROP DATABASE `{db}`;\n"),
        Kind::Postgres => format!("DROP DATABASE \"{db}\";\n"),
    };
    run_sql(server, &sql).await.map(drop)
}

/// Whether [`create`] would make the new database and user `name`, for a
/// caller with long work to do before it.
pub(crate) async fn check_free(server: &Server, name: &str) -> Result<()> {
    check_name("database", name)?;
    check_not_reserved("database", name, RESERVED_DATABASES)?;
    check_not_reserved("user", name, RESERVED_USERS)?;
    for (what, taken) in [
        ("database", exists(server, name).await?),
        ("user", user_exists(server, name).await?),
    ] {
        if taken {
            return Err(InstallError::Invalid(format!(
                "{} already has a {what} `{name}`",
                server.service
            )));
        }
    }
    Ok(())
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
    if exists(&server, db).await? {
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
    if user_existed && p.require_new_user {
        return Err(InstallError::Invalid(format!(
            "user `{}` already exists in {}; choose another name (changing its password \
             needs more rights)",
            p.user.as_deref().unwrap_or_default(),
            p.service
        )));
    }
    match (kind, user_pw) {
        (Kind::MariaDb, user_pw) => {
            create_empty(&server, db).await?;
            if let Some((user, pw)) = user_pw {
                let before = mariadb_hosts(&server, user).await.unwrap_or_default();
                let mut hosts = before.clone();
                for h in LOOPBACK {
                    if !hosts.iter().any(|x| x == h) {
                        hosts.push(h.to_owned());
                    }
                }
                if let Err(e) = run_sql(&server, &mariadb_user_sql(db, user, &hosts, pw)).await {
                    // Leave nothing half made: the database is new and empty,
                    // and so are accounts this call added.
                    let mut undo = format!("DROP DATABASE IF EXISTS `{db}`;\n");
                    for h in LOOPBACK.iter().filter(|h| !before.iter().any(|b| b == *h)) {
                        undo.push_str(&format!("DROP USER IF EXISTS '{user}'@'{h}';\n"));
                    }
                    let _ = run_sql(&server, &undo).await;
                    return Err(e);
                }
            }
        }
        (Kind::Postgres, Some((user, pw))) => {
            let verifier = dbauth::postgres_scram_verifier(pw)?;
            if user_existed {
                // Database first: an existing role's password changes only
                // once there is something for it to sign in to.
                run_sql(&server, &postgres_create_db_sql(db, user)).await?;
                if let Err(e) = run_sql(&server, &postgres_role_sql(user, &verifier, true)).await {
                    let _ = run_sql(&server, &format!("DROP DATABASE \"{db}\";\n")).await;
                    return Err(e);
                }
            } else {
                run_sql(&server, &postgres_role_sql(user, &verifier, false)).await?;
                if let Err(e) = run_sql(&server, &postgres_create_db_sql(db, user)).await {
                    let _ = run_sql(&server, &format!("DROP ROLE \"{user}\";\n")).await;
                    return Err(e);
                }
            }
        }
        (Kind::Postgres, None) => {
            create_empty(&server, db).await?;
        }
    }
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
        let hosts: Vec<String> = ["%", "127.0.0.1", "::1", "localhost"]
            .map(str::to_owned)
            .to_vec();
        let sql = mariadb_user_sql("my_shop", "shop", &hosts, "p'w\\");
        assert!(sql.starts_with(MARIADB_PRELUDE));
        for host in LOOPBACK {
            assert!(
                sql.contains(&format!(
                    "CREATE USER IF NOT EXISTS 'shop'@'{host}' IDENTIFIED BY 'p\\'w\\\\';"
                )),
                "{sql}"
            );
        }
        // One ALTER for every host, and `_` is not a wildcard in the grant.
        assert_eq!(sql.matches("ALTER USER").count(), 1, "{sql}");
        // The password changes last, after every grant.
        assert!(sql.find("ALTER USER") > sql.rfind("GRANT"), "{sql}");
        assert!(sql.contains("'shop'@'%' IDENTIFIED BY"));
        assert!(
            sql.contains("GRANT ALL PRIVILEGES ON `my\\_shop`.* TO 'shop'@'%';"),
            "{sql}"
        );
        assert!(
            mariadb_create_db_sql("shop").contains("CREATE DATABASE `shop` CHARACTER SET utf8mb4")
        );
        let sql = mariadb_set_password_sql("root", &["localhost".into(), "%".into()], "x");
        assert!(sql.ends_with(
            "ALTER USER 'root'@'localhost' IDENTIFIED BY 'x', 'root'@'%' IDENTIFIED BY 'x';\n"
        ));
    }

    #[test]
    fn postgres_scripts() {
        assert_eq!(
            postgres_role_sql("app", "SCRAM-SHA-256$4096:a$b:c", false),
            "CREATE ROLE \"app\" LOGIN PASSWORD 'SCRAM-SHA-256$4096:a$b:c';\n"
        );
        assert!(postgres_role_sql("app", "v", true).starts_with("ALTER ROLE"));
        let sql = postgres_create_db_sql("shop", "app");
        assert!(sql.contains("CREATE DATABASE \"shop\" OWNER \"app\""));
        assert!(sql.contains("REVOKE ALL ON DATABASE \"shop\" FROM PUBLIC;"));
    }
}
