//! Runs services (Nginx, php-cgi, MariaDB, ...) and keeps them alive.
//!
//! One tokio task per running service waits on the child process; nothing
//! polls. Output goes to `<logs>/<service>.log`. A service that exits on its
//! own is restarted with growing delays (1 s, 2 s, 4 s ... 30 s); after
//! [`MAX_CRASHES`] crashes within [`CRASH_WINDOW`] it is marked failed and
//! left alone until someone starts it again.
//!
//! Services with [`ServiceSpec::outlive`] (databases) keep running when the
//! daemon exits: a run record (pid, start time, spec) is kept next to their
//! data, and the next daemon takes them over with [`Supervisor::adopt`]
//! instead of starting a second copy.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{BufRead as _, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::sync::{Mutex, broadcast, watch};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::process::{
    ExitWatch, Group, Usage, identity, prepare, prepare_service, set_named_event, watch_exit,
};

/// Crashes allowed within [`CRASH_WINDOW`] before giving up.
pub const MAX_CRASHES: u32 = 5;
pub const CRASH_WINDOW: Duration = Duration::from_secs(120);
/// How long a service gets to stop before it is killed.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// Most log text in one reply; a message holds 1 MiB with its escapes.
const MAX_LOG_REPLY: usize = 256 * 1024;
/// Logs larger than this are rotated to `<name>.log.1` at start.
const LOG_ROTATE_BYTES: u64 = 10 * 1024 * 1024;

/// Everything needed to run one service.
///
/// Saved in run records, so a field added later must not break reading an
/// older record: missing fields take their defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServiceSpec {
    pub name: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
    /// Graceful stop: run this program with these arguments.
    pub stop: Option<(PathBuf, Vec<String>)>,
    pub ports: Vec<u16>,
    /// Ports among `ports` that are checked free at start but not waited
    /// on: the service opens them on demand (port ranges, such as FTP
    /// passive ports).
    pub idle_ports: Vec<u16>,
    pub log: PathBuf,
    /// Version folder the program runs from (for display and for refusing
    /// to delete a version in use).
    pub version_dir: Option<PathBuf>,
    /// Windows: named event (with `{pid}`) that asks the service to stop.
    pub stop_event: Option<String>,
    /// How long a clean stop may take; the supervisor default when `None`.
    pub stop_timeout: Option<Duration>,
    /// Keep running when the daemon exits, with the run record at this
    /// path so the next daemon can [`Supervisor::adopt`] it.
    pub outlive: Option<PathBuf>,
    /// Work to do once the service ended for good. Not part of a run record.
    #[serde(skip)]
    pub after_stop: Option<AfterStop>,
}

/// Extra time a stop with an [`AfterStop`] may take before supervision is
/// aborted. The work has its own, shorter limit.
const AFTER_STOP_BACKSTOP: Duration = Duration::from_secs(60);

/// Blocking work to do when a service ended for good, before it counts as
/// stopped, so that a restart waits for all of it.
#[derive(Clone)]
pub struct AfterStop(Arc<dyn Fn() + Send + Sync>);

impl AfterStop {
    pub fn new(work: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(work))
    }

    async fn run(self) {
        if let Err(e) = tokio::task::spawn_blocking(move || (self.0)()).await {
            warn!(error = %e, "the work after a stop failed");
        }
    }
}

impl std::fmt::Debug for AfterStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AfterStop")
    }
}

impl PartialEq for AfterStop {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for AfterStop {}

/// What a daemon leaves behind for a service that outlives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    pub pid: u32,
    /// Start time of the process, so a reused pid is not taken for it.
    pub identity: u64,
    /// Unix seconds the process started.
    pub since: u64,
    pub spec: ServiceSpec,
}

/// The run record at `path` if its process still runs; a stale record is
/// deleted.
pub fn live_record(path: &Path) -> Option<RunRecord> {
    let text = fs::read_to_string(path).ok()?;
    let record: Option<RunRecord> = serde_json::from_str(&text).ok();
    let live = record.filter(|r| {
        r.spec.outlive.as_deref() == Some(path)
            && identity(r.pid, &r.spec.program) == Some(r.identity)
    });
    if live.is_none() {
        let _ = fs::remove_file(path);
    }
    live
}

/// Save the run record of an `outlive` service. A service without one could
/// not be taken over later, so a failure here fails the start.
fn write_record(spec: &ServiceSpec, pid: u32) -> Result<(), String> {
    let Some(path) = &spec.outlive else {
        return Ok(());
    };
    let identity = identity(pid, &spec.program)
        .ok_or_else(|| format!("cannot identify process {pid} for its run record"))?;
    let record = RunRecord {
        pid,
        identity,
        since: now_secs(),
        spec: spec.clone(),
    };
    serde_json::to_vec_pretty(&record)
        .map_err(std::io::Error::other)
        .and_then(|bytes| {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            let tmp = path.with_extension("tmp");
            fs::write(&tmp, bytes)?;
            fs::rename(&tmp, path)
        })
        .map_err(|e| format!("writing the run record {}: {e}", path.display()))
}

fn remove_record(spec: &ServiceSpec) {
    if let Some(path) = &spec.outlive {
        let _ = fs::remove_file(path);
    }
}

/// What the supervision task should do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ctl {
    Run,
    /// Stop the service.
    Stop,
    /// Let go of it, leaving it running (daemon exit, `outlive` only).
    Release,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Stopped,
    Running {
        pid: u32,
        since: u64,
    },
    /// Asked to stop; waiting for the processes to exit.
    Stopping,
    /// Crashed; waiting before the next start.
    Restarting {
        crashes: u32,
    },
    Failed {
        message: String,
    },
}

impl Status {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Running { .. } => "running",
            Self::Stopping => "stopping",
            Self::Restarting { .. } => "restarting",
            Self::Failed { .. } => "failed",
        }
    }
}

/// State of one service shared between the supervisor and its task.
#[derive(Debug)]
struct Shared {
    name: String,
    status: StdMutex<Status>,
    /// Processes of the current run, for metrics.
    group: StdMutex<Option<Arc<Group>>>,
    events: broadcast::Sender<String>,
}

impl Shared {
    fn get(&self) -> Status {
        lock(&self.status).clone()
    }

    /// Change the status and tell subscribers (by service name).
    fn set(&self, status: Status) {
        *lock(&self.status) = status;
        // No receivers is fine: nobody follows `services`.
        let _ = self.events.send(self.name.clone());
    }

    fn set_group(&self, group: Option<Arc<Group>>) {
        *lock(&self.group) = group;
    }
}

#[derive(Debug)]
struct Entry {
    spec: ServiceSpec,
    shared: Arc<Shared>,
    ctl: watch::Sender<Ctl>,
    task: Option<JoinHandle<()>>,
}

#[derive(Debug, thiserror::Error)]
pub enum SuperviseError {
    #[error("port {port} is already in use by {by}, so {service} cannot start")]
    PortInUse {
        service: String,
        port: u16,
        by: String,
    },
    #[error("{service} cannot use port {port}: {message}")]
    PortDenied {
        service: String,
        port: u16,
        message: String,
    },
    #[error("cannot start {service}: {message}")]
    Spawn { service: String, message: String },
}

/// All supervised services of this daemon.
#[derive(Debug)]
pub struct Supervisor {
    entries: Mutex<HashMap<String, Entry>>,
    backoff_base: Duration,
    stop_timeout: Duration,
    /// Names of services whose status changed.
    events: broadcast::Sender<String>,
    /// Set by [`Supervisor::stop_all`]: nothing starts any more.
    closed: std::sync::atomic::AtomicBool,
}

impl Default for Supervisor {
    fn default() -> Self {
        Self::new(Duration::from_secs(1), STOP_TIMEOUT)
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

fn lock<T>(m: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Supervisor {
    /// `backoff_base` is the first restart delay and `stop_timeout` how
    /// long a stop may take before the tree is killed (tests use short ones).
    pub fn new(backoff_base: Duration, stop_timeout: Duration) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            backoff_base,
            stop_timeout,
            events: broadcast::channel(256).0,
            closed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Names of services as their status changes (each change once).
    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.events.subscribe()
    }

    /// Tell subscribers that `name` looks different to clients, although
    /// its process did not change (its ports are held now).
    pub fn notify(&self, name: &str) {
        let _ = self.events.send(name.to_owned());
    }

    /// Tell subscribers that services came or went. No service has an empty
    /// name, so they are told to list services again.
    pub fn notify_list(&self) {
        self.notify("");
    }

    /// CPU and memory of every service with live processes.
    pub async fn usage(&self) -> Vec<(String, Usage)> {
        let groups: Vec<(String, Arc<Group>)> = {
            let entries = self.entries.lock().await;
            entries
                .iter()
                .filter_map(|(n, e)| lock(&e.shared.group).clone().map(|g| (n.clone(), g)))
                .collect()
        };
        // Reading /proc or the job takes a moment; not under the lock.
        tokio::task::spawn_blocking(move || {
            groups
                .into_iter()
                .filter_map(|(n, g)| g.usage().ok().map(|u| (n, u)))
                .collect()
        })
        .await
        .unwrap_or_default()
    }

    /// Current status of `name`.
    pub async fn status(&self, name: &str) -> Status {
        let entries = self.entries.lock().await;
        entries
            .get(name)
            .map(|e| e.shared.get())
            .unwrap_or(Status::Stopped)
    }

    /// Start a service. Returns once the first process is running (or
    /// failed to spawn). Starting a running service does nothing.
    pub async fn start(&self, spec: ServiceSpec) -> Result<Status, SuperviseError> {
        let mut entries = self.entries.lock().await;
        // Checked under the lock `stop_all` lists the services with, so none
        // slips in behind it.
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(SuperviseError::Spawn {
                service: spec.name,
                message: "the daemon is stopping".into(),
            });
        }
        if let Some(e) = entries.get(&spec.name) {
            let current = e.shared.get();
            if matches!(
                current,
                Status::Running { .. } | Status::Restarting { .. } | Status::Stopping
            ) {
                return Ok(current);
            }
        }
        check_ports(&spec)?;
        let first = spawn_once(&spec).map_err(|message| SuperviseError::Spawn {
            service: spec.name.clone(),
            message,
        })?;
        let shared = Arc::new(Shared {
            name: spec.name.clone(),
            status: StdMutex::new(Status::Stopped),
            group: StdMutex::new(Some(first.group.clone())),
            events: self.events.clone(),
        });
        shared.set(Status::Running {
            pid: first.pid,
            since: now_secs(),
        });
        Ok(self.supervise(&mut entries, spec, first, shared))
    }

    fn supervise(
        &self,
        entries: &mut HashMap<String, Entry>,
        spec: ServiceSpec,
        first: Spawned,
        shared: Arc<Shared>,
    ) -> Status {
        let (ctl_tx, ctl_rx) = watch::channel(Ctl::Run);
        let name = spec.name.clone();
        let timings = (self.backoff_base, self.stop_timeout);
        let task = tokio::spawn(run(spec.clone(), first, shared.clone(), ctl_rx, timings));
        let now = shared.get();
        entries.insert(
            name,
            Entry {
                spec,
                shared,
                ctl: ctl_tx,
                task: Some(task),
            },
        );
        now
    }

    /// Take over a service an earlier daemon left running (see
    /// [`live_record`]). Does nothing when the service is already known.
    pub async fn adopt(&self, record: RunRecord) -> Result<Status, SuperviseError> {
        let mut entries = self.entries.lock().await;
        if let Some(e) = entries.get(&record.spec.name) {
            return Ok(e.shared.get());
        }
        let spec = record.spec;
        let pid = record.pid;
        let failed = |e: std::io::Error| SuperviseError::Spawn {
            service: spec.name.clone(),
            message: format!("taking over process {pid}: {e}"),
        };
        let group = Arc::new(Group::reattach(pid).map_err(failed)?);
        let watch = watch_exit(pid).map_err(failed)?;
        let shared = Arc::new(Shared {
            name: spec.name.clone(),
            status: StdMutex::new(Status::Stopped),
            group: StdMutex::new(Some(group.clone())),
            events: self.events.clone(),
        });
        shared.set(Status::Running {
            pid,
            since: record.since,
        });
        info!(service = %spec.name, pid, "took over a running service");
        let first = Spawned {
            proc: Proc::Adopted(watch),
            group,
            pid,
        };
        Ok(self.supervise(&mut entries, spec, first, shared))
    }

    /// Stop a service and wait until its processes are gone. While this
    /// runs the service reports `stopping`.
    pub async fn stop(&self, name: &str) {
        let mut backstop = self.stop_timeout * 3;
        let (task, shared, spec) = {
            let mut entries = self.entries.lock().await;
            let Some(e) = entries.get_mut(name) else {
                return;
            };
            if let Some(t) = e.spec.stop_timeout {
                backstop = backstop.max(t * 3);
            }
            if e.spec.after_stop.is_some() {
                backstop += AFTER_STOP_BACKSTOP;
            }
            if !matches!(e.shared.get(), Status::Failed { .. } | Status::Stopped) {
                e.shared.set(Status::Stopping);
            }
            let _ = e.ctl.send(Ctl::Stop);
            (e.task.take(), e.shared.clone(), e.spec.clone())
        };
        if let Some(mut task) = task {
            // The task kills the tree after `stop_timeout`; this is a backstop.
            if tokio::time::timeout(backstop, &mut task).await.is_err() {
                warn!(service = %name, "stop did not finish; aborting supervision");
                // End the tree here: an `outlive` service is not ended by
                // dropping the task's Child and Group.
                if let Some(g) = lock(&shared.group).clone() {
                    g.kill();
                }
                task.abort();
                let _ = task.await;
                remove_record(&spec);
            }
        }
        // The task normally reports `stopped` itself; not when it was
        // aborted above or had already ended (failed).
        if !matches!(shared.get(), Status::Stopped | Status::Failed { .. }) {
            shared.set_group(None);
            shared.set(Status::Stopped);
        }
        self.entries.lock().await.remove(name);
    }

    /// The spec of a service that is running, restarting or stopping.
    pub async fn active_spec(&self, name: &str) -> Option<ServiceSpec> {
        let entries = self.entries.lock().await;
        let e = entries.get(name)?;
        let live = !matches!(e.shared.get(), Status::Stopped | Status::Failed { .. });
        live.then(|| e.spec.clone())
    }

    /// Active services whose program lives under `dir`.
    pub async fn using_dir(&self, dir: &Path) -> Vec<String> {
        let entries = self.entries.lock().await;
        entries
            .iter()
            .filter(|(_, e)| !matches!(e.shared.get(), Status::Stopped | Status::Failed { .. }))
            .filter(|(_, e)| {
                e.spec.version_dir.as_deref() == Some(dir) || e.spec.program.starts_with(dir)
            })
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// Daemon shutdown: stop every service and start none from now on. With `keep_outliving`,
    /// services with `outlive` are only let go of and keep running.
    pub async fn stop_all(&self, keep_outliving: bool) {
        let entries: Vec<(String, bool)> = {
            let entries = self.entries.lock().await;
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
            entries
                .iter()
                .map(|(n, e)| (n.clone(), keep_outliving && e.spec.outlive.is_some()))
                .collect()
        };
        for (name, outlive) in entries {
            if outlive {
                self.release(&name).await;
            } else {
                self.stop(&name).await;
            }
        }
    }

    /// Stop supervising `name` but leave its processes running.
    async fn release(&self, name: &str) {
        let task = {
            let mut entries = self.entries.lock().await;
            let Some(mut e) = entries.remove(name) else {
                return;
            };
            let _ = e.ctl.send(Ctl::Release);
            e.task.take()
        };
        if let Some(task) = task {
            let _ = task.await;
        }
        info!(service = %name, "left running for the next daemon");
    }

    /// Names of services this supervisor knows about.
    pub async fn names(&self) -> Vec<String> {
        self.entries.lock().await.keys().cloned().collect()
    }
}

#[derive(Debug)]
enum Proc {
    Child(Box<tokio::process::Child>),
    /// Started by an earlier daemon; not our child.
    Adopted(ExitWatch),
}

#[derive(Debug)]
struct Spawned {
    proc: Proc,
    group: Arc<Group>,
    pid: u32,
}

impl Spawned {
    /// Wait for the first process to exit; returns how it ended.
    async fn wait(&mut self) -> String {
        match &mut self.proc {
            Proc::Child(c) => match c.wait().await {
                Ok(s) => s.to_string(),
                Err(e) => e.to_string(),
            },
            Proc::Adopted(w) => {
                w.wait().await;
                "exited".into()
            }
        }
    }
}

fn open_log(path: &Path) -> std::io::Result<fs::File> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    if fs::metadata(path).is_ok_and(|m| m.len() > LOG_ROTATE_BYTES) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        let _ = fs::rename(path, PathBuf::from(old));
    }
    OpenOptions::new().create(true).append(true).open(path)
}

fn spawn_once(spec: &ServiceSpec) -> Result<Spawned, String> {
    let log = open_log(&spec.log).map_err(|e| format!("opening {}: {e}", spec.log.display()))?;
    let err_log = log
        .try_clone()
        .map_err(|e| format!("opening {}: {e}", spec.log.display()))?;
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args)
        .current_dir(&spec.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(err_log));
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    prepare_service(&mut cmd);
    let outlive = spec.outlive.is_some();
    if outlive {
        cmd.kill_on_drop(false);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("running {}: {e}", spec.program.display()))?;
    let pid = child.id().unwrap_or_default();
    // On failure the child must not be left running: an `outlive` child is
    // not killed when dropped.
    let group = match Group::adopt(&child, outlive) {
        Ok(g) => g,
        Err(e) => {
            let _ = child.start_kill();
            return Err(format!("controlling process {pid}: {e}"));
        }
    };
    if let Err(e) = write_record(spec, pid) {
        group.kill();
        let _ = child.start_kill();
        return Err(e);
    }
    info!(service = %spec.name, pid, "service started");
    Ok(Spawned {
        proc: Proc::Child(Box::new(child)),
        group: Arc::new(group),
        pid,
    })
}

/// Whether a failed bind means that another program has the port. Windows
/// answers "access denied" when that program took it for itself alone, as IIS
/// does with port 80; it has no ports that need more rights, like Unix.
pub(crate) fn port_taken(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::AddrInUse
        || (cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied)
}

/// Refuse a start while something else holds one of the ports.
pub fn check_ports(spec: &ServiceSpec) -> Result<(), SuperviseError> {
    for port in &spec.ports {
        if let Err(e) = std::net::TcpListener::bind(("127.0.0.1", *port)) {
            return Err(if port_taken(&e) {
                SuperviseError::PortInUse {
                    service: spec.name.clone(),
                    port: *port,
                    by: crate::listeners::on(*port),
                }
            } else {
                SuperviseError::PortDenied {
                    service: spec.name.clone(),
                    port: *port,
                    message: e.to_string(),
                }
            });
        }
    }
    Ok(())
}

/// [`ServiceSpec::after_stop`], for a service whose processes are gone.
async fn clean_up(spec: &ServiceSpec, status: &Shared) {
    if let Some(work) = spec.after_stop.clone() {
        // Nothing runs any more, but it must not start again yet.
        status.set(Status::Stopping);
        work.run().await;
    }
}

/// Supervise one service until asked to stop.
async fn run(
    spec: ServiceSpec,
    mut current: Spawned,
    status: Arc<Shared>,
    mut ctl: watch::Receiver<Ctl>,
    (backoff_base, stop_timeout): (Duration, Duration),
) {
    let mut crashes: Vec<Instant> = Vec::new();
    loop {
        let exited = tokio::select! {
            detail = current.wait() => Some(detail),
            _ = ctl.wait_for(|c| *c != Ctl::Run) => None,
        };
        let Some(detail) = exited else {
            if *ctl.borrow() == Ctl::Release {
                // The processes and the run record stay for the next daemon.
                return;
            }
            graceful_stop(
                &spec,
                &mut current,
                spec.stop_timeout.unwrap_or(stop_timeout),
            )
            .await;
            remove_record(&spec);
            status.set_group(None);
            clean_up(&spec, &status).await;
            status.set(Status::Stopped);
            info!(service = %spec.name, "service stopped");
            return;
        };
        // Make sure no orphaned children keep ports open.
        current.group.kill();
        status.set_group(None);
        let now = Instant::now();
        crashes.retain(|t| now.duration_since(*t) < CRASH_WINDOW);
        crashes.push(now);
        let count = u32::try_from(crashes.len()).unwrap_or(u32::MAX);
        warn!(service = %spec.name, %detail, crashes = count, "service exited");
        if count >= MAX_CRASHES {
            remove_record(&spec);
            clean_up(&spec, &status).await;
            status.set(Status::Failed {
                message: format!(
                    "exited {count} times in {} s (last: {detail}); see {}",
                    CRASH_WINDOW.as_secs(),
                    spec.log.display()
                ),
            });
            return;
        }
        status.set(Status::Restarting { crashes: count });
        let delay = (backoff_base * 2u32.saturating_pow(count - 1)).min(Duration::from_secs(30));
        let stopped = tokio::select! {
            _ = tokio::time::sleep(delay) => false,
            _ = ctl.wait_for(|c| *c != Ctl::Run) => true,
        };
        if stopped {
            // Nothing runs: no record to leave behind either way.
            remove_record(&spec);
            clean_up(&spec, &status).await;
            if *ctl.borrow() == Ctl::Stop {
                status.set(Status::Stopped);
            }
            return;
        }
        match spawn_once(&spec) {
            Ok(next) => {
                status.set_group(Some(next.group.clone()));
                status.set(Status::Running {
                    pid: next.pid,
                    since: now_secs(),
                });
                current = next;
            }
            Err(message) => {
                remove_record(&spec);
                clean_up(&spec, &status).await;
                status.set(Status::Failed { message });
                return;
            }
        }
    }
}

async fn graceful_stop(spec: &ServiceSpec, current: &mut Spawned, timeout: Duration) {
    let mut asked = false;
    if let Some(event) = &spec.stop_event {
        let name = event.replace("{pid}", &current.pid.to_string());
        match set_named_event(&name) {
            Ok(()) => asked = true,
            Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {}
            Err(e) => {
                warn!(service = %spec.name, event = %name, error = %e, "could not set stop event");
            }
        }
    }
    if let (false, Some((program, args))) = (asked, &spec.stop) {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .envs(spec.env.iter().map(|(k, v)| (k, v)))
            .current_dir(&spec.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        prepare(&mut cmd);
        match cmd.spawn() {
            Ok(mut c) => match tokio::time::timeout(timeout, c.wait()).await {
                // A stop command that fails at once (no pid file yet, stale
                // state) falls back to the plain stop below instead of
                // waiting out the whole timeout.
                Ok(Ok(status)) if !status.success() => {
                    warn!(service = %spec.name, %status, "stop command failed");
                }
                _ => asked = true,
            },
            Err(e) => warn!(service = %spec.name, error = %e, "stop command failed"),
        }
    }
    if !asked {
        if cfg!(windows) {
            // No portable stop request on Windows: end the tree now rather
            // than waiting out the timeout.
            current.group.kill();
        } else {
            current.group.terminate();
        }
    }
    if tokio::time::timeout(timeout, current.wait()).await.is_err() {
        warn!(service = %spec.name, "service did not stop in time; ending it");
    }
    current.group.kill();
    let _ = current.wait().await;
}

/// The last `lines` lines of a log file (reads at most the last 256 KiB).
pub fn tail(path: &Path, lines: usize) -> std::io::Result<Vec<String>> {
    let mut f = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let len = f.metadata()?.len();
    let start = len.saturating_sub(MAX_LOG_REPLY as u64);
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let mut all: Vec<&str> = text.lines().collect();
    if start > 0 && !all.is_empty() {
        all.remove(0); // probably a partial line
    }
    let from = all.len().saturating_sub(lines);
    Ok(all[from..].iter().map(|s| (*s).to_owned()).collect())
}

/// The last `lines` lines of a whole log that hold `text`, whatever its case.
pub fn search(path: &Path, text: &str, lines: usize) -> std::io::Result<Vec<String>> {
    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut file = std::io::BufReader::new(file);
    let text = text.to_lowercase();
    let mut found = VecDeque::new();
    let mut bytes = 0;
    let mut line = Vec::new();
    loop {
        line.clear();
        // A longer line comes in parts, so that no log fills the memory.
        let mut part = Read::take(&mut file, 64 * 1024);
        if part.read_until(b'\n', &mut line)? == 0 {
            return Ok(found.into());
        }
        let l = String::from_utf8_lossy(&line);
        if l.to_lowercase().contains(&text) {
            let l = l.trim_end_matches(['\r', '\n']).to_owned();
            bytes += l.len();
            found.push_back(l);
            while found.len() > lines || bytes > MAX_LOG_REPLY {
                bytes -= found.pop_front().map_or(0, |l| l.len());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_port_taken_exclusively_counts_as_in_use() {
        use std::io::{Error, ErrorKind};
        assert!(port_taken(&Error::from(ErrorKind::AddrInUse)));
        assert_eq!(
            port_taken(&Error::from(ErrorKind::PermissionDenied)),
            cfg!(windows)
        );
        assert!(!port_taken(&Error::from(ErrorKind::AddrNotAvailable)));
    }

    #[test]
    fn tail_returns_last_lines() {
        let dir = tempfile::tempdir().expect("tmp");
        let p = dir.path().join("x.log");
        assert!(tail(&p, 5).expect("missing").is_empty());
        fs::write(&p, "a\nb\nc\nd\n").expect("write");
        assert_eq!(tail(&p, 2).expect("tail"), vec!["c", "d"]);
        assert_eq!(tail(&p, 10).expect("tail").len(), 4);
    }

    #[test]
    fn search_reads_the_whole_log() {
        let dir = tempfile::tempdir().expect("tmp");
        let p = dir.path().join("x.log");
        assert!(search(&p, "x", 5).expect("missing").is_empty());
        let filler = "nothing here\n".repeat(40_000);
        fs::write(&p, format!("PHP Fatal: one\r\n{filler}fatal: two\nFATAL 3")).expect("write");
        let all = ["PHP Fatal: one", "fatal: two", "FATAL 3"];
        assert_eq!(search(&p, "Fatal", 5).expect("search"), all);
        assert_eq!(search(&p, "fatal", 2).expect("search"), all[1..]);
        assert!(search(&p, "warning", 5).expect("search").is_empty());
        // Never more than fits in one message.
        let all = search(&p, "nothing", 100_000).expect("search");
        assert_eq!(all.len(), MAX_LOG_REPLY / "nothing here".len());
    }

    #[test]
    fn big_logs_rotate_on_open() {
        let dir = tempfile::tempdir().expect("tmp");
        let p = dir.path().join("svc.log");
        let f = fs::File::create(&p).expect("create");
        f.set_len(LOG_ROTATE_BYTES + 1).expect("grow");
        drop(f);
        open_log(&p).expect("open");
        assert!(dir.path().join("svc.log.1").is_file());
        assert_eq!(fs::metadata(&p).expect("meta").len(), 0);
    }
}
