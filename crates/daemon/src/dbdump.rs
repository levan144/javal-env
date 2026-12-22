//! Databases as files: `db.list`, `db.export` and `db.import`.
//!
//! The server's own programs make and read the dumps. The daemon only passes
//! the bytes on, so a dump of any size needs little memory, and packs or
//! unpacks gzip on the way.
//!
//! A dump may not use the client programs' own commands, some of which run
//! programs or read files (`\!`, `\copy`, `source`). That stops accidents and
//! simple tricks, but it is no sandbox: the superuser signs in to import, so
//! SQL written for harm can still do what a superuser can.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Read as _, Seek as _, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, PoisonError};

use flate2::Compression;
use flate2::bufread::MultiGzDecoder;
use flate2::write::GzEncoder;
use javal_env_core::paths::Paths;
use javal_env_core::rpc::{
    DbExportParams, DbExported, DbImportParams, DbImported, DbInfo, DbListResult,
};
use tempfile::NamedTempFile;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::runtime::Handle;
use tracing::info;

use crate::dbadmin::{self, Kind, RESERVED_DATABASES, STOP_ON_ERROR, Server};
use crate::installer::InstallError;
use crate::supervisor::Supervisor;

type Result<T> = std::result::Result<T, InstallError>;

/// Databases with an import under way. A new one is dropped when its import
/// fails, so nobody else may be filling it.
static IMPORTING: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// An entry in [`IMPORTING`], which goes when the import ends in any way.
struct Importing(String);

impl Importing {
    fn begin(service: &str, database: &str) -> Result<Self> {
        let name = format!("{service}/{database}").to_ascii_lowercase();
        let mut all = IMPORTING.lock().unwrap_or_else(PoisonError::into_inner);
        if !all.insert(name.clone()) {
            return Err(InstallError::Invalid(format!(
                "an import into `{database}` is still running"
            )));
        }
        Ok(Self(name))
    }
}

impl Drop for Importing {
    fn drop(&mut self) {
        let mut all = IMPORTING.lock().unwrap_or_else(PoisonError::into_inner);
        all.remove(&self.0);
    }
}

const CHUNK: usize = 64 * 1024;
const GZIP: [u8; 2] = [0x1f, 0x8b];

/// `db.list`: the user's databases, by name.
pub async fn list(paths: &Paths, sup: &Supervisor, service: &str) -> Result<DbListResult> {
    let server = dbadmin::server(paths, sup, service).await?;
    let sql = match server.kind {
        Kind::MariaDb => {
            "SELECT s.SCHEMA_NAME, COALESCE(SUM(t.DATA_LENGTH + t.INDEX_LENGTH), 0) \
             FROM information_schema.SCHEMATA s LEFT JOIN information_schema.TABLES t \
             ON t.TABLE_SCHEMA = s.SCHEMA_NAME GROUP BY s.SCHEMA_NAME;\n"
        }
        Kind::Postgres => {
            "SELECT datname || E'\\t' || pg_database_size(datname) FROM pg_database;\n"
        }
    };
    let mut databases: Vec<DbInfo> = dbadmin::run_sql(&server, sql)
        .await?
        .lines()
        .filter_map(|l| {
            let (name, size) = l.trim_end().split_once('\t')?;
            Some(DbInfo {
                name: name.to_owned(),
                size_bytes: size.parse().unwrap_or(0),
            })
        })
        .filter(|d| !RESERVED_DATABASES.contains(&d.name.as_str()))
        .collect();
    databases.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(DbListResult { databases })
}

/// Accept the name of a database that may already exist. It is an argument
/// of a program, so it holds nothing that a program could read as more.
fn check_existing_name(name: &str) -> Result<()> {
    let ok = (1..=64).contains(&name.len())
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'$'));
    // MariaDB on Windows does not tell `MySQL` from `mysql`.
    if !ok
        || RESERVED_DATABASES
            .iter()
            .any(|r| r.eq_ignore_ascii_case(name))
    {
        return Err(InstallError::Invalid(format!(
            "cannot export or import a database named `{name}`"
        )));
    }
    Ok(())
}

/// The file of a dump. Only these endings, so that no other file of the user
/// is written by mistake or by a tool that was tricked.
fn check_file(file: &str) -> Result<PathBuf> {
    let path = PathBuf::from(file);
    let lower = file.to_ascii_lowercase();
    if !path.is_absolute() || !(lower.ends_with(".sql") || lower.ends_with(".sql.gz")) {
        return Err(InstallError::Invalid(format!(
            "`{file}` must be a full path that ends with .sql or .sql.gz"
        )));
    }
    Ok(path)
}

fn file_err(what: &str, path: &Path, e: &std::io::Error) -> InstallError {
    InstallError::Failed(format!("{what} {}: {e}", path.display()))
}

/// `db.export`: write a database to a file, which appears once it is whole.
pub async fn export(paths: &Paths, sup: &Supervisor, p: DbExportParams) -> Result<DbExported> {
    check_existing_name(&p.database)?;
    let file = check_file(&p.file)?;
    let exists_already = || {
        InstallError::Invalid(format!(
            "{} already exists; choose another name or replace it",
            file.display()
        ))
    };
    if !p.replace && file.exists() {
        return Err(exists_already());
    }
    let server = dbadmin::server(paths, sup, &p.service).await?;
    if !dbadmin::exists(&server, &p.database).await? {
        return Err(unknown_database(&p.service, &p.database));
    }
    let mut cmd;
    match server.kind {
        Kind::MariaDb => {
            cmd = server.command(&server.program(&["mariadb-dump", "mysqldump"])?);
            cmd.args([
                "--single-transaction",
                "--quick",
                "--routines",
                "--triggers",
                "--events",
                "--hex-blob",
                "--default-character-set=utf8mb4",
                "--",
            ])
            .arg(&p.database);
        }
        Kind::Postgres => {
            cmd = server.command(&server.program(&["pg_dump"])?);
            // Owners and rights are this computer's; elsewhere the users
            // they name do not exist. Like MariaDB's, the dump replaces the
            // tables it has, so it can restore the database it came from.
            cmd.args(["--no-owner", "--no-privileges", "--clean", "--if-exists"])
                .arg("-d")
                .arg(&p.database);
        }
    }

    let write_err = |e: std::io::Error| file_err("writing", &file, &e);
    let folder = file.parent().unwrap_or(Path::new("")).to_owned();
    let tmp = blocking(move || {
        tempfile::Builder::new()
            .prefix(".javal-env-export-")
            .tempfile_in(folder)
    })
    .await?
    .map_err(write_err)?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| InstallError::Failed(format!("starting the export: {e}")))?;
    let stdout = child.stdout.take().expect_pipe()?;
    let mut stderr = child.stderr.take().expect_pipe()?;
    let packed = p.file.to_ascii_lowercase().ends_with(".gz");
    let copy = async {
        let rt = Handle::current();
        let copied = blocking(move || save(&rt, stdout, tmp, packed)).await;
        if !matches!(copied, Ok(Ok(_))) {
            // It would wait for a reader for ever.
            let _ = child.start_kill();
        }
        copied
    };
    let mut said = Vec::new();
    let (copied, _) = tokio::join!(copy, stderr.read_to_end(&mut said));
    let tmp = copied?.map_err(write_err)?;
    let status = child.wait().await.map_err(write_err)?;
    if !status.success() {
        return Err(InstallError::Failed(format!(
            "the export stopped, and no file was written: {}",
            first_error(&said)
        )));
    }
    let bytes = tmp.as_file().metadata().map_err(write_err)?.len();
    let target = file.clone();
    let saved = blocking(move || {
        if p.replace {
            tmp.persist(target)
        } else {
            tmp.persist_noclobber(target)
        }
    });
    saved.await?.map_err(|e| match e.error.kind() {
        std::io::ErrorKind::AlreadyExists => exists_already(),
        _ => write_err(e.error),
    })?;
    info!(service = %p.service, database = %p.database, bytes, "exported a database");
    Ok(DbExported {
        file: file.display().to_string(),
        bytes,
    })
}

/// File work, off the threads that serve everything else: a slow drive must
/// not hold up the proxy.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| InstallError::Failed(format!("reading or writing the file: {e}")))
}

/// Write what the export program says to `tmp`.
fn save(
    rt: &Handle,
    mut stdout: ChildStdout,
    mut tmp: NamedTempFile,
    packed: bool,
) -> std::io::Result<NamedTempFile> {
    let mut out: Box<dyn FinishWrite> = if packed {
        Box::new(GzEncoder::new(tmp.as_file_mut(), Compression::default()))
    } else {
        Box::new(tmp.as_file_mut())
    };
    let mut buf = vec![0; CHUNK];
    loop {
        match rt.block_on(stdout.read(&mut buf))? {
            0 => break,
            n => out.write_all(&buf[..n])?,
        }
    }
    out.finish_write()?;
    Ok(tmp)
}

fn unknown_database(service: &str, database: &str) -> InstallError {
    InstallError::NotFound(format!("{service} has no database `{database}`"))
}

/// A writer that has more to write at the end (the gzip trailer).
trait FinishWrite: Write + Send {
    fn finish_write(self: Box<Self>) -> std::io::Result<()>;
}

impl FinishWrite for GzEncoder<&mut File> {
    fn finish_write(self: Box<Self>) -> std::io::Result<()> {
        self.finish().map(drop)
    }
}

impl FinishWrite for &mut File {
    fn finish_write(self: Box<Self>) -> std::io::Result<()> {
        Ok(())
    }
}

/// A pipe we asked for, which is only missing when it was taken before.
trait ExpectPipe<T> {
    fn expect_pipe(self) -> Result<T>;
}

impl<T> ExpectPipe<T> for Option<T> {
    fn expect_pipe(self) -> Result<T> {
        self.ok_or_else(|| InstallError::Failed("the database program has no pipe".into()))
    }
}

/// What is in a file to import.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Content {
    Sql,
    /// PostgreSQL's own format (`pg_dump -Fc`), which `pg_restore` reads.
    PostgresArchive,
}

/// Open a dump, whatever its name says, and look at what it is.
fn open_dump(path: &Path) -> Result<(Box<dyn BufRead + Send>, Content)> {
    let err = |e: std::io::Error| file_err("reading", path, &e);
    let mut file = File::open(path).map_err(err)?;
    if !file.metadata().map_err(err)?.is_file() {
        return Err(InstallError::Invalid(format!(
            "{} is not a file",
            path.display()
        )));
    }
    let mut start = Vec::new();
    (&file)
        .take(GZIP.len() as u64)
        .read_to_end(&mut start)
        .map_err(err)?;
    file.rewind().map_err(err)?;
    let plain = BufReader::with_capacity(CHUNK, file);
    let mut dump: Box<dyn BufRead + Send> = if start == GZIP {
        Box::new(BufReader::with_capacity(CHUNK, MultiGzDecoder::new(plain)))
    } else {
        Box::new(plain)
    };
    let start = dump.fill_buf().map_err(err)?;
    let refuse = |why: &str| Err(InstallError::Invalid(format!("{} {why}", path.display())));
    if start.is_empty() {
        return refuse("is empty");
    }
    if start.starts_with(b"PK\x03\x04") {
        return refuse("is a zip archive; unpack it first");
    }
    if start.starts_with(&[0xff, 0xfe]) || start.starts_with(&[0xfe, 0xff]) {
        return refuse(
            "is UTF-16 text, as PowerShell's `>` writes it; export again with the \
             program's own option for the file, or save it as UTF-8",
        );
    }
    let content = if start.starts_with(b"PGDMP") {
        Content::PostgresArchive
    } else {
        Content::Sql
    };
    Ok((dump, content))
}

/// `db.import`: run a dump in a database, made first when it is missing.
pub async fn import(paths: &Paths, sup: &Supervisor, p: DbImportParams) -> Result<DbImported> {
    check_existing_name(&p.database)?;
    let path = PathBuf::from(&p.file);
    if !path.is_absolute() {
        return Err(InstallError::Invalid(format!(
            "`{}` must be a full path",
            p.file
        )));
    }
    let _busy = Importing::begin(&p.service, &p.database)?;
    let (dump, content) = {
        let path = path.clone();
        blocking(move || open_dump(&path)).await??
    };
    let server = dbadmin::server(paths, sup, &p.service).await?;
    if content == Content::PostgresArchive && server.kind != Kind::Postgres {
        return Err(InstallError::Invalid(format!(
            "{} is a PostgreSQL dump",
            path.display()
        )));
    }
    let created = !dbadmin::exists(&server, &p.database).await?;
    if created {
        dbadmin::check_name("database", &p.database)?;
        dbadmin::create_empty(&server, &p.database).await?;
    }
    let before = match server.kind {
        Kind::MariaDb => String::new(),
        Kind::Postgres => dbadmin::run_sql_in(&server, &p.database, NEXT_CHANGE).await?,
    };
    if let Err(e) = run_dump(&server, &p.database, dump, content).await {
        // A dump can name other databases and commit on its own, so this
        // says only what is known.
        let left = if created {
            match dbadmin::drop_database(&server, &p.database).await {
                Ok(()) => "the new database was removed again",
                Err(_) => "the new database holds what came before that",
            }
        } else if server.kind == Kind::Postgres {
            "what it did was undone, except what the file itself committed"
        } else {
            "what came before that is in the database"
        };
        return Err(InstallError::Failed(format!(
            "the import stopped, and {left}: {e}"
        )));
    }
    if server.kind == Kind::Postgres {
        dbadmin::run_sql_in(&server, &p.database, &to_owner_sql(before.trim())?)
            .await
            .map_err(|e| {
                InstallError::Failed(format!(
                    "the dump was imported, but its tables still belong to the superuser: {e}"
                ))
            })?;
    }
    let tables = count_tables(&server, &p.database).await?;
    info!(service = %p.service, database = %p.database, tables, "imported a database");
    Ok(DbImported {
        database: p.database,
        created,
        tables,
    })
}

/// The number of the next change, as rows of the catalog carry it in `xmin`.
const NEXT_CHANGE: &str = "SELECT txid_current() % 4294967296;\n";

/// SQL that gives what an import made as the superuser to the owner of the
/// database, whose user could not use it otherwise. What was there before the
/// change `since` stays with the superuser, and so do parts of extensions;
/// sequences that belong to a column follow the table.
fn to_owner_sql(since: &str) -> Result<String> {
    let since: u32 = since.parse().map_err(|_| {
        InstallError::Failed(format!(
            "PostgreSQL gave `{since}` as the number of a change"
        ))
    })?;
    Ok(TO_OWNER.replace("{since}", &since.to_string()))
}

const TO_OWNER: &str = r"
SET search_path = pg_catalog;
DO $$
DECLARE
  me oid := (SELECT oid FROM pg_roles WHERE rolname = current_user);
  owner name := (SELECT pg_get_userbyid(datdba) FROM pg_database
                 WHERE datname = current_database());
  mine regnamespace[] := ARRAY(SELECT oid FROM pg_namespace
    WHERE nspname !~ '^pg_' AND nspname <> 'information_schema');
  part oid[] := ARRAY(SELECT objid FROM pg_depend WHERE deptype = 'e');
  since bigint := {since};
  todo text;
BEGIN
  IF owner = current_user THEN RETURN; END IF;
  FOR todo IN
    SELECT format('SCHEMA %s', n.oid::regnamespace) FROM pg_namespace n
      WHERE n.nspowner = me AND n.xmin::text::bigint >= since
        AND n.oid = ANY (mine) AND n.oid <> ALL (part)
    UNION ALL
    SELECT format('TABLE %s', c.oid::regclass) FROM pg_class c
      WHERE c.relowner = me AND c.xmin::text::bigint >= since
        AND c.relnamespace = ANY (mine) AND c.oid <> ALL (part)
        AND c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S')
        AND NOT EXISTS (SELECT FROM pg_depend d WHERE d.objid = c.oid
          AND d.classid = 'pg_class'::regclass AND d.refobjsubid > 0
          AND c.relkind = 'S' AND d.deptype IN ('a', 'i'))
    UNION ALL
    SELECT format('ROUTINE %s', p.oid::regprocedure) FROM pg_proc p
      WHERE p.proowner = me AND p.xmin::text::bigint >= since
        AND p.pronamespace = ANY (mine) AND p.oid <> ALL (part)
    UNION ALL
    SELECT format('TYPE %s', t.oid::regtype) FROM pg_type t
      LEFT JOIN pg_class c ON c.oid = t.typrelid
      WHERE t.typowner = me AND t.xmin::text::bigint >= since
        AND t.typnamespace = ANY (mine) AND t.oid <> ALL (part)
        AND (t.typtype IN ('d', 'e', 'r') OR c.relkind = 'c')
    UNION ALL
    SELECT format('LARGE OBJECT %s', l.oid) FROM pg_largeobject_metadata l
      WHERE l.lomowner = me AND l.xmin::text::bigint >= since
  LOOP
    EXECUTE format('ALTER %s OWNER TO %I', todo, owner);
  END LOOP;
END $$;
";

async fn count_tables(server: &Server, database: &str) -> Result<u64> {
    let count = match server.kind {
        Kind::MariaDb => {
            let sql = format!(
                "SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA = '{database}';\n"
            );
            dbadmin::run_sql(server, &sql).await?
        }
        Kind::Postgres => {
            let sql = "SELECT count(*) FROM pg_tables \
                       WHERE schemaname NOT IN ('pg_catalog', 'information_schema');\n";
            dbadmin::run_sql_in(server, database, sql).await?
        }
    };
    Ok(count.trim().parse().unwrap_or(0))
}

/// The program that reads the dump from its stdin.
fn reader(server: &Server, database: &str, content: Content) -> Result<Command> {
    if server.kind == Kind::MariaDb {
        let mut cmd = server.command(&server.program(&["mariadb", "mysql"])?);
        // Binary mode also turns off the client's own commands.
        cmd.args([
            "--batch",
            "--binary-mode",
            "--default-character-set=utf8mb4",
            "--max-allowed-packet=1G",
            "--init-command=SET SESSION lock_wait_timeout=30",
            "--",
        ])
        .arg(database);
        return Ok(cmd);
    }
    let mut cmd = match content {
        Content::PostgresArchive => {
            let mut cmd = server.command(&server.program(&["pg_restore"])?);
            cmd.args([
                "--no-owner",
                "--no-privileges",
                "--single-transaction",
                "--exit-on-error",
                "--clean",
                "--if-exists",
            ]);
            cmd
        }
        Content::Sql => {
            let mut cmd = server.command(&server.program(&["psql"])?);
            cmd.args(["-X", "-q", "--single-transaction"])
                .args(STOP_ON_ERROR)
                .arg("-c")
                .arg(format!("\\restrict {}", crate::dbauth::generate()?))
                .args(["-f", "-"]);
            cmd
        }
    };
    cmd.arg("-d")
        .arg(database)
        .env("PGCLIENTENCODING", "UTF8")
        .env("PGOPTIONS", "-c client_min_messages=error");
    Ok(cmd)
}

async fn run_dump(
    server: &Server,
    database: &str,
    dump: Box<dyn BufRead + Send>,
    content: Content,
) -> Result<()> {
    let mut cmd = reader(server, database, content)?;
    let failed = |e: std::io::Error| InstallError::Failed(e.to_string());
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(failed)?;
    let stdin = child.stdin.take().expect_pipe()?;
    let mut stderr = child.stderr.take().expect_pipe()?;
    let mut said = Vec::new();
    let no_restrict = server.kind == Kind::Postgres && content == Content::Sql;
    let send = async {
        let rt = Handle::current();
        let (sent, stdin) = blocking(move || {
            let mut stdin = stdin;
            (feed(&rt, dump, &mut stdin, no_restrict), stdin)
        })
        .await?;
        if matches!(sent, Err(Feed::Read(_))) {
            // Before its input ends: it would take what it has for all of
            // the dump, and commit it.
            let _ = child.kill().await;
        }
        drop(stdin);
        Ok::<_, InstallError>(sent)
    };
    let (sent, _) = tokio::join!(send, stderr.read_to_end(&mut said));
    let sent = sent?;
    let status = child.wait().await.map_err(failed)?;
    match sent {
        Err(Feed::Read(e)) => Err(InstallError::Failed(format!("reading the file: {e}"))),
        // A program that stops early closes its stdin; it says why.
        _ if first_error(&said).contains("invalid command \\restrict") => {
            Err(InstallError::Failed(
                "this PostgreSQL release cannot read a dump safely; install a release \
                 of the same major version from August 2025 or later"
                    .into(),
            ))
        }
        _ if !status.success() => Err(InstallError::Failed(first_error(&said))),
        Err(Feed::Write(e)) => Err(failed(e)),
        Ok(()) => Ok(()),
    }
}

enum Feed {
    Read(std::io::Error),
    Write(std::io::Error),
}

/// Pass the dump on. `no_restrict` empties the lines `\restrict <key>` and
/// `\unrestrict <key>` that newer `pg_dump`s write around a dump: `psql` is
/// already restricted, with a key that no file knows.
fn feed(
    rt: &Handle,
    mut dump: Box<dyn BufRead + Send>,
    stdin: &mut ChildStdin,
    no_restrict: bool,
) -> std::result::Result<(), Feed> {
    let mut key: Option<Vec<u8>> = None;
    let mut buf = Vec::with_capacity(2 * CHUNK);
    // Whether the next bytes begin a line; a long one comes in parts.
    let mut line_start = true;
    loop {
        buf.clear();
        while buf.len() < CHUNK {
            let start = buf.len();
            if no_restrict {
                (&mut dump)
                    .take(CHUNK as u64)
                    .read_until(b'\n', &mut buf)
                    .map_err(Feed::Read)?;
                if line_start && is_restrict_line(&buf[start..], &mut key) {
                    buf.truncate(start);
                    buf.push(b'\n');
                }
                line_start = buf.ends_with(b"\n");
            } else {
                let more = dump.fill_buf().map_err(Feed::Read)?;
                let n = more.len();
                buf.extend_from_slice(more);
                dump.consume(n);
            }
            if buf.len() == start {
                break;
            }
        }
        if buf.is_empty() {
            return rt.block_on(stdin.shutdown()).map_err(Feed::Write);
        }
        rt.block_on(stdin.write_all(&buf)).map_err(Feed::Write)?;
    }
}

/// Whether a line is the first `\restrict <key>` or its `\unrestrict <key>`.
fn is_restrict_line(line: &[u8], key: &mut Option<Vec<u8>>) -> bool {
    let line = line.trim_ascii_end();
    match key {
        None => match line.strip_prefix(b"\\restrict ") {
            Some(k) if !k.is_empty() && k.iter().all(u8::is_ascii_alphanumeric) => {
                *key = Some(k.to_vec());
                true
            }
            _ => false,
        },
        Some(k) => line.strip_prefix(b"\\unrestrict ") == Some(k.as_slice()),
    }
}

/// The line that says what went wrong; warnings may come before it.
fn first_error(said: &[u8]) -> String {
    let text = String::from_utf8_lossy(said);
    text.lines()
        .map(str::trim)
        .find(|l| l.contains("ERROR") || l.contains("error:"))
        .map_or_else(|| dbadmin::client_error(said), str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_files() {
        for ok in ["shop", "Shop-2", "wp_1$"] {
            check_existing_name(ok).expect(ok);
        }
        for bad in [
            "", "-h", "a b", "host=x", "a;b", "mysql", "MySQL", "postgres",
        ] {
            assert!(check_existing_name(bad).is_err(), "{bad}");
        }
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        for ok in ["shop.sql", "Shop.SQL.gz"] {
            check_file(&format!("{root}{ok}")).expect(ok);
        }
        for bad in ["shop.txt", "shop.gz", ".bashrc"] {
            assert!(check_file(&format!("{root}{bad}")).is_err(), "{bad}");
        }
        assert!(check_file("shop.sql").is_err(), "not a full path");
    }

    #[test]
    fn one_import_into_a_database_at_a_time() {
        let first = Importing::begin("mariadb", "one").expect("free");
        assert!(Importing::begin("mariadb", "ONE").is_err(), "taken");
        Importing::begin("postgresql", "one").expect("another server");
        drop(first);
        Importing::begin("mariadb", "one").expect("free again");
    }

    #[test]
    fn restrict_lines_of_the_dump_go() {
        let mut key = None;
        assert!(!is_restrict_line(b"\\! touch x\n", &mut key));
        assert!(!is_restrict_line(b"\\restrict a \\! touch x\n", &mut key));
        assert!(!is_restrict_line(b"\\unrestrict abc\n", &mut key));
        assert!(is_restrict_line(b"\\restrict abc\r\n", &mut key));
        // Only that pair: the same text can be a row.
        assert!(!is_restrict_line(b"\\restrict abc\n", &mut key));
        assert!(!is_restrict_line(b"\\unrestrict other\n", &mut key));
        assert!(is_restrict_line(b"\\unrestrict abc\n", &mut key));
    }

    #[test]
    fn dumps_are_known_by_their_content() {
        let tmp = tempfile::tempdir().expect("tmp");
        let open = |bytes: &[u8]| {
            let path = tmp.path().join("dump");
            std::fs::write(&path, bytes).expect("write");
            open_dump(&path).map_err(|e| e.to_string())
        };
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(b"SELECT 1;").expect("pack");
        let (mut dump, content) = open(&gz.finish().expect("pack")).expect("gzip");
        let mut text = String::new();
        dump.read_to_string(&mut text).expect("unpack");
        assert_eq!((text.as_str(), content), ("SELECT 1;", Content::Sql));
        let (_, content) = open(b"PGDMP\x01").expect("archive");
        assert_eq!(content, Content::PostgresArchive);
        for (bytes, why) in [
            (b"".as_slice(), "empty"),
            (b"PK\x03\x04", "zip"),
            (b"\xff\xfeS\0", "UTF-16"),
        ] {
            let e = open(bytes).err().expect("refused");
            assert!(e.contains(why), "{e}");
        }
        assert!(open_dump(tmp.path()).is_err(), "a folder");
    }

    #[test]
    fn finds_the_error_line() {
        let said = b"WARNING: old\nERROR 1064 (42000) at line 2: bad\n";
        assert_eq!(first_error(said), "ERROR 1064 (42000) at line 2: bad");
        assert_eq!(first_error(b"no route\n"), "no route");
    }
}
