//! New sites from a template: fill a new folder, make its database, add the
//! site. What went wrong takes the new folder with it.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use javal_env_core::framework;
use javal_env_core::paths::Paths;
use javal_env_core::resolve::{find_executable, resolve_command};
use javal_env_core::rpc::{
    DbCreateParams, RpcError, SiteAddParams, SiteCreateParams, SiteInfo, SiteTemplateInfo,
    SiteTemplatesResult, method,
};
use javal_env_core::site_template::{self, SiteTemplate};
use tracing::{info, warn};

use crate::installer::{self, InstallError};
use crate::sites::Pool;
use crate::{State, blocking, dbadmin, dbauth, modules, rpc_err, sites};

type Result<T> = std::result::Result<T, InstallError>;

/// Composer downloads about a hundred packages, on a slow line too.
const RUN_LIMIT: Duration = Duration::from_secs(15 * 60);

/// Lines of a failed command's output to show.
const SHOWN_LINES: usize = 12;

/// `sites.templates`.
pub fn list(paths: &Paths) -> Result<SiteTemplatesResult> {
    let templates = templates()?
        .into_iter()
        .map(|t| {
            let missing = missing(paths, &t)?;
            Ok(SiteTemplateInfo {
                id: t.id,
                name: t.name,
                description: t.description,
                missing,
            })
        })
        .collect::<Result<_>>()?;
    Ok(SiteTemplatesResult {
        templates,
        folder: new_sites_folder()
            .map(|f| f.display().to_string())
            .unwrap_or_default(),
    })
}

fn templates() -> Result<Vec<SiteTemplate>> {
    site_template::all().map_err(InstallError::Failed)
}

/// Where a new project goes when nobody says.
fn new_sites_folder() -> Option<PathBuf> {
    std::env::home_dir()
        .filter(|h| h.is_absolute())
        .map(|h| h.join("Sites"))
}

/// A folder that no version file of a user reaches, to look up a command
/// whose PHP is chosen here: a `.php-version` in the home folder must not
/// make Composer "missing".
fn nowhere(paths: &Paths) -> &Path {
    paths
        .data_dir()
        .ancestors()
        .last()
        .unwrap_or(paths.data_dir())
}

/// Tools the template needs that are not installed or are off.
fn missing(paths: &Paths, t: &SiteTemplate) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for tool in ["php"].into_iter().chain(t.database.as_deref()) {
        let ready = modules::require_enabled(paths, tool).is_ok()
            && !installer::installed(paths, Some(tool))?.is_empty();
        if !ready {
            out.push(tool.to_owned());
        }
    }
    if let Some(command) = t.run.first()
        && !out.contains(command)
        // Without the PHP that runs it, Composer is not to be found either.
        && !out.iter().any(|m| m == "php")
        && resolve_command(paths, nowhere(paths), command).is_err()
    {
        out.push(command.clone());
    }
    Ok(out)
}

/// What to do about a tool in [`missing`].
fn how_to_get(paths: &Paths, tool: &str) -> String {
    let known = modules::catalog(paths).is_ok_and(|c| c.for_tool(tool).is_some());
    if known {
        format!("Run `jve enable {tool}` and `jve install {tool}`")
    } else {
        format!(
            "It is a plugin: run `jve plugin install ge.javal.env.{tool}` and `jve install {tool}`"
        )
    }
}

/// Only one site is created at a time. A folder stays empty for as long as
/// the download runs, so a second creation could fill it too, and delete the
/// work of the first when it fails. A file lock, because a daemon that is
/// stopping may still be unpacking when the next one runs.
fn lock(paths: &Paths) -> Result<File> {
    let dir = paths.data_dir();
    let file = dir.join("create-site.lock");
    let failed = |e: io::Error| InstallError::Failed(format!("locking {}: {e}", file.display()));
    fs::create_dir_all(dir).map_err(failed)?;
    let lock = File::create(&file).map_err(failed)?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(fs::TryLockError::WouldBlock) => Err(InstallError::Invalid(
            "another site is being created right now; wait for it to finish".into(),
        )),
        Err(fs::TryLockError::Error(e)) => Err(failed(e)),
    }
}

/// The new project's folder, removed again unless [`Self::keep`] is called:
/// also when the client goes away. Work on another thread holds its own `Arc`,
/// so nothing is written after the folder is gone.
struct NewFolder {
    path: PathBuf,
    /// It was there before, empty.
    existed: bool,
    keep: AtomicBool,
    /// Given back after the folder is removed.
    _lock: File,
}

impl NewFolder {
    fn make(path: PathBuf, lock: File) -> Result<Self> {
        let failed = |e: io::Error| {
            InstallError::Failed(format!("creating the folder {}: {e}", path.display()))
        };
        if !path.is_absolute() {
            return Err(InstallError::Invalid(format!(
                "folder {} is not a full path",
                path.display()
            )));
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(failed)?;
        }
        let existed = match fs::create_dir(&path) {
            Ok(()) => false,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                if !path.is_dir() || fs::read_dir(&path).map_err(failed)?.next().is_some() {
                    return Err(InstallError::Invalid(format!(
                        "{} already exists and is not empty; choose another folder, or add it \
                         as a site as it is",
                        path.display()
                    )));
                }
                true
            }
            Err(e) => return Err(failed(e)),
        };
        Ok(Self {
            path,
            existed,
            keep: AtomicBool::new(false),
            _lock: lock,
        })
    }

    fn keep(&self) {
        self.keep.store(true, Ordering::Relaxed);
    }
}

impl Drop for NewFolder {
    fn drop(&mut self) {
        if *self.keep.get_mut() {
            return;
        }
        // Windows frees the files of a program that was just ended a moment
        // later.
        let mut tries = 0;
        while let Err(e) = remove(&self.path, self.existed) {
            tries += 1;
            if tries == 10 {
                warn!("removing the unfinished {}: {e}", self.path.display());
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// Delete the folder, or only what is in it.
fn remove(folder: &Path, only_contents: bool) -> io::Result<()> {
    if !only_contents {
        return match fs::remove_dir_all(folder) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            done => done,
        };
    }
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// What [`prepare`] checked.
struct Job {
    template: SiteTemplate,
    folder: Arc<NewFolder>,
    site: SiteAddParams,
    php: Pool,
}

fn prepare(paths: &Paths, p: SiteCreateParams) -> Result<Job> {
    let all = templates()?;
    let known: Vec<_> = all.iter().map(|t| t.id.clone()).collect();
    let template = all
        .into_iter()
        .find(|t| t.id == p.template)
        .ok_or_else(|| {
            InstallError::NotFound(format!(
                "no template `{}`; there are {}",
                p.template,
                known.join(", ")
            ))
        })?;
    if let Some(tool) = missing(paths, &template)?.first() {
        return Err(InstallError::NotFound(format!(
            "{} needs {tool}, which is not installed or is off. {}",
            template.name,
            how_to_get(paths, tool)
        )));
    }
    let name = p.name.trim().to_owned();
    // Before a folder is made for it.
    if !javal_env_core::site::is_valid_name(&name) {
        return Err(InstallError::Invalid(format!("invalid site name `{name}`")));
    }
    let folder = match p.folder.as_deref().map(str::trim).filter(|f| !f.is_empty()) {
        Some(f) => PathBuf::from(f),
        None => new_sites_folder()
            .ok_or_else(|| InstallError::Invalid("say which folder to create".into()))?
            .join(&name),
    };
    let php = match p.php.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) => v.to_owned(),
        None => sites::all_pools(paths)?
            .first()
            .map(|pool| pool.name.trim_start_matches(sites::POOL_PREFIX).to_owned())
            .ok_or_else(|| InstallError::NotFound("no PHP version is installed".into()))?,
    };
    let folder = Arc::new(NewFolder::make(folder, lock(paths)?)?);
    let site = SiteAddParams {
        name,
        root: folder.path.display().to_string(),
        php: Some(php),
        server: p.server,
        ..SiteAddParams::default()
    };
    let php = sites::check_new(paths, &site)?;
    Ok(Job {
        template,
        folder,
        site,
        php,
    })
}

/// `sites.create`.
pub(crate) async fn create(
    state: &State,
    p: SiteCreateParams,
) -> std::result::Result<SiteInfo, RpcError> {
    let paths = state.paths.clone();
    let job = blocking(move || prepare(&paths, p)).await?;
    let done = fill(state, &job).await;
    let Job {
        folder,
        mut site,
        template,
        ..
    } = job;
    if let Err(e) = done {
        // Gone before the answer, so that trying again works.
        blocking(move || {
            drop(folder);
            Ok(())
        })
        .await?;
        return Err(e);
    }
    folder.keep();
    info!(site = %site.name, template = %template.id, folder = %folder.path.display(), "created");
    let project = framework::detect(&folder.path);
    site.root = project.root.display().to_string();
    crate::save_site(state, move |paths| sites::add_new(paths, site))
        .await
        .map_err(|e| {
            RpcError::new(
                e.code,
                format!(
                    "the project is in {}, but adding its site failed: {}",
                    folder.path.display(),
                    e.message
                ),
            )
        })
}

/// Everything between the empty folder and the site.
async fn fill(state: &State, job: &Job) -> std::result::Result<(), RpcError> {
    let t = &job.template;
    // Before minutes of downloading.
    let database = match &t.database {
        Some(service) => Some(free_database(state, service, &job.site.name).await?),
        None => None,
    };
    let (paths, folder) = (state.paths.clone(), job.folder.clone());
    let (unpack, files) = (t.unpack.clone(), t.files.clone());
    blocking(move || {
        if let Some(tool) = unpack {
            installer::unpack_newest(&paths, &tool, &folder.path)?;
        }
        write_files(&folder.path, &files)
    })
    .await?;
    if !t.run.is_empty() {
        run(&state.paths, job).await.map_err(rpc_err)?;
    }
    if let Some((params, port)) = database {
        if let Some(config) = &t.config {
            let port = port.to_string();
            let (config, folder) = (config.clone(), job.folder.clone());
            let (db, password) = (params.database.clone(), params.password.clone());
            blocking(move || {
                let values = [
                    ("database", db.as_str()),
                    ("user", db.as_str()),
                    ("password", password.as_deref().unwrap_or_default()),
                    ("host", "127.0.0.1"),
                    ("port", port.as_str()),
                ];
                write_config(&folder.path, &config, &values)
            })
            .await?;
        }
        // Last, because nothing after it can fail and leave it behind.
        let guard = state.changes.lock().await;
        // It may have gone back to sleep during the download.
        crate::wake_database(state, &guard, &params.service).await?;
        dbadmin::create(&state.paths, &state.supervisor, params)
            .await
            .map_err(rpc_err)?;
    }
    Ok(())
}

/// A database and user named after the site; the server runs afterwards.
async fn free_database(
    state: &State,
    service: &str,
    site: &str,
) -> std::result::Result<(DbCreateParams, u16), RpcError> {
    let mut name = site.replace(['-', '.'], "_");
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        name.insert_str(0, "site_");
    }
    name.truncate(dbadmin::MAX_NAME);
    {
        let guard = state.changes.lock().await;
        let status = crate::service_info(state, service).await?.status;
        if status != "running" {
            crate::service_action_locked(state, &guard, method::SERVICES_START, service).await?;
        }
    }
    let server = dbadmin::server(&state.paths, &state.supervisor, service)
        .await
        .map_err(rpc_err)?;
    dbadmin::check_free(&server, &name)
        .await
        .map_err(|e| RpcError::new(e.code(), format!("choose another site name: {e}")))?;
    let params = DbCreateParams {
        service: service.to_owned(),
        user: Some(name.clone()),
        database: name,
        password: Some(dbauth::generate().map_err(rpc_err)?),
        require_new_user: true,
    };
    Ok((params, server.port))
}

fn write_files(folder: &Path, files: &BTreeMap<String, String>) -> Result<()> {
    for (name, text) in files {
        let file = folder.join(name);
        let failed =
            |e: io::Error| InstallError::Failed(format!("writing {}: {e}", file.display()));
        if let Some(dir) = file.parent() {
            fs::create_dir_all(dir).map_err(failed)?;
        }
        fs::write(&file, text).map_err(failed)?;
    }
    Ok(())
}

fn write_config(
    folder: &Path,
    config: &site_template::ConfigFile,
    values: &[(&str, &str)],
) -> Result<()> {
    let from = folder.join(&config.from);
    let sample = fs::read_to_string(&from)
        .map_err(|e| InstallError::Failed(format!("reading {}: {e}", from.display())))?;
    // Enough for all its secrets; made first, because it can fail.
    let mut random = Vec::new();
    let places = config
        .secret
        .as_ref()
        .map_or(0, |s| sample.matches(s.as_str()).count());
    for _ in 0..places {
        random.push([dbauth::generate()?, dbauth::generate()?].concat());
    }
    let text = config
        .fill(&sample, values, || random.pop().unwrap_or_default())
        .map_err(InstallError::Failed)?;
    // It holds a password: on Unix for this user only, on Windows for whom
    // the folder is open to.
    crate::tls::write_atomic(&folder.join(&config.to), text.as_bytes(), true)
}

/// Run the template's command in the new folder, with the site's PHP.
async fn run(paths: &Paths, job: &Job) -> Result<()> {
    let Some((name, args)) = job.template.run.split_first() else {
        return Ok(());
    };
    let command = resolve_command(paths, nowhere(paths), name)
        .map_err(|e| InstallError::NotFound(e.to_string()))?;
    let script = command.runner.is_some();
    let runner = command.runner.unwrap_or_else(|| command.target.clone());
    let program = if runner.tool == "php" {
        find_executable(&job.php.version_dir, "php").ok_or_else(|| {
            InstallError::NotFound(format!("PHP {} has no php program", job.php.version))
        })?
    } else {
        runner.executable
    };
    let mut all = Vec::new();
    if script {
        all.push(command.target.executable.display().to_string());
    }
    all.extend(args.iter().cloned());
    // Its scripts may call `php` and other commands by name.
    let own = [job.php.version_dir.clone(), paths.shims_dir()];
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(own.into_iter().chain(std::env::split_paths(&path)))
        .map_err(|e| InstallError::Failed(format!("the PATH for {name}: {e}")))?;
    let mut env = vec![("PATH".to_owned(), path.to_string_lossy().into_owned())];
    for (key, value) in javal_env_core::site::php_env(paths, &job.php.version) {
        env.push((key.to_owned(), value.display().to_string()));
    }
    info!(command = name, folder = %job.folder.path.display(), "filling a new project");
    let done = crate::actions::run_program(&program, &all, &env, &job.folder.path, RUN_LIMIT)
        .await
        .map_err(InstallError::Failed)?;
    if done.status.success() {
        return Ok(());
    }
    let said = [done.stdout, done.stderr].concat();
    let said = String::from_utf8_lossy(&said);
    let lines: Vec<&str> = said.lines().filter(|l| !l.trim().is_empty()).collect();
    Err(InstallError::Failed(format!(
        "{name} could not create the project:\n{}",
        lines[lines.len().saturating_sub(SHOWN_LINES)..].join("\n")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unfinished_folder_goes_away() {
        let tmp = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(tmp.path().join("home"));
        let new = tmp.path().join("a/new");
        let folder = NewFolder::make(new.clone(), lock(&paths).expect("lock")).expect("made");
        write_files(
            &new,
            &BTreeMap::from([("public/index.php".into(), "x".into())]),
        )
        .expect("files");
        drop(folder);
        assert!(!new.exists());

        // One that was there, empty, stays.
        let old = tmp.path().join("old");
        fs::create_dir(&old).expect("mkdir");
        let folder =
            NewFolder::make(old.clone(), lock(&paths).expect("lock")).expect("empty is fine");
        assert!(lock(&paths).is_err(), "one at a time");
        fs::write(old.join("x"), "x").expect("write");
        drop(folder);
        assert_eq!(fs::read_dir(&old).expect("still there").count(), 0);

        // The user's files are safe.
        fs::write(old.join("x"), "x").expect("write");
        assert!(NewFolder::make(old.clone(), lock(&paths).expect("lock")).is_err());
        assert!(old.join("x").exists());

        let folder = NewFolder::make(new.clone(), lock(&paths).expect("lock")).expect("made again");
        folder.keep();
        drop(folder);
        assert!(new.exists());
        assert!(NewFolder::make("relative".into(), lock(&paths).expect("lock")).is_err());
    }
}
