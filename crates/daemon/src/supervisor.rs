//! Runs services (Nginx, php-cgi, MariaDB, ...) and keeps them alive.
//!
//! One tokio task per running service waits on the child process; nothing
//! polls. Output goes to `<logs>/<service>.log`. A service that exits on its
//! own is restarted with growing delays (1 s, 2 s, 4 s ... 30 s); after
//! [`MAX_CRASHES`] crashes within [`CRASH_WINDOW`] it is marked failed and
//! left alone until someone starts it again.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::process::Command;
use tokio::sync::{Mutex, broadcast, watch};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::process::{Group, Usage, prepare, prepare_service, set_named_event};

/// Crashes allowed within [`CRASH_WINDOW`] before giving up.
pub const MAX_CRASHES: u32 = 5;
pub const CRASH_WINDOW: Duration = Duration::from_secs(120);
/// How long a service gets to stop before it is killed.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// Logs larger than this are rotated to `<name>.log.1` at start.
const LOG_ROTATE_BYTES: u64 = 10 * 1024 * 1024;

/// Everything needed to run one service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceSpec {
    pub name: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
    /// Graceful stop: run this program with these arguments.
    pub stop: Option<(PathBuf, Vec<String>)>,
    pub ports: Vec<u16>,
    pub log: PathBuf,
    /// Version folder the program runs from (for display and for refusing
    /// to delete a version in use).
    pub version_dir: Option<PathBuf>,
    /// Windows: named event (with `{pid}`) that asks the service to stop.
    pub stop_event: Option<String>,
    /// How long a clean stop may take; the supervisor default when `None`.
    pub stop_timeout: Option<Duration>,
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
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

#[derive(Debug, thiserror::Error)]
pub enum SuperviseError {
    #[error("port {port} is already in use, so {service} cannot start")]
    PortInUse { service: String, port: u16 },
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
        }
    }

    /// Names of services as their status changes (each change once).
    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.events.subscribe()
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
        if let Some(e) = entries.get(&spec.name) {
            let current = e.shared.get();
            if matches!(
                current,
                Status::Running { .. } | Status::Restarting { .. } | Status::Stopping
            ) {
                return Ok(current);
            }
        }
        for port in &spec.ports {
            if let Err(e) = std::net::TcpListener::bind(("127.0.0.1", *port)) {
                return Err(if e.kind() == std::io::ErrorKind::AddrInUse {
                    SuperviseError::PortInUse {
                        service: spec.name.clone(),
                        port: *port,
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
        let (stop_tx, stop_rx) = watch::channel(false);
        let name = spec.name.clone();
        let timings = (self.backoff_base, self.stop_timeout);
        let task = tokio::spawn(run(spec.clone(), first, shared.clone(), stop_rx, timings));
        let now = shared.get();
        entries.insert(
            name,
            Entry {
                spec,
                shared,
                stop: stop_tx,
                task: Some(task),
            },
        );
        Ok(now)
    }

    /// Stop a service and wait until its processes are gone. While this
    /// runs the service reports `stopping`.
    pub async fn stop(&self, name: &str) {
        let mut backstop = self.stop_timeout * 3;
        let (task, shared) = {
            let mut entries = self.entries.lock().await;
            let Some(e) = entries.get_mut(name) else {
                return;
            };
            if let Some(t) = e.spec.stop_timeout {
                backstop = backstop.max(t * 3);
            }
            if !matches!(e.shared.get(), Status::Failed { .. } | Status::Stopped) {
                e.shared.set(Status::Stopping);
            }
            let _ = e.stop.send(true);
            (e.task.take(), e.shared.clone())
        };
        if let Some(mut task) = task {
            // The task kills the tree after `stop_timeout`; this is a backstop.
            if tokio::time::timeout(backstop, &mut task).await.is_err() {
                warn!(service = %name, "stop did not finish; aborting supervision");
                // Dropping the task's Child and Group ends the processes.
                task.abort();
                let _ = task.await;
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

    /// Stop every service (daemon shutdown).
    pub async fn stop_all(&self) {
        let names: Vec<String> = self.entries.lock().await.keys().cloned().collect();
        let stops = names.iter().map(|n| self.stop(n));
        for s in stops {
            s.await;
        }
    }

    /// Names of services this supervisor knows about.
    pub async fn names(&self) -> Vec<String> {
        self.entries.lock().await.keys().cloned().collect()
    }
}

#[derive(Debug)]
struct Spawned {
    child: tokio::process::Child,
    group: Arc<Group>,
    pid: u32,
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
    let child = cmd
        .spawn()
        .map_err(|e| format!("running {}: {e}", spec.program.display()))?;
    let pid = child.id().unwrap_or_default();
    let group = Group::adopt(&child).map_err(|e| format!("controlling process {pid}: {e}"))?;
    info!(service = %spec.name, pid, "service started");
    Ok(Spawned {
        child,
        group: Arc::new(group),
        pid,
    })
}

/// Supervise one service until asked to stop.
async fn run(
    spec: ServiceSpec,
    mut current: Spawned,
    status: Arc<Shared>,
    mut stop: watch::Receiver<bool>,
    (backoff_base, stop_timeout): (Duration, Duration),
) {
    let mut crashes: Vec<Instant> = Vec::new();
    loop {
        let exited = tokio::select! {
            exit = current.child.wait() => Some(match exit {
                Ok(s) => s.to_string(),
                Err(e) => e.to_string(),
            }),
            _ = stop.wait_for(|s| *s) => None,
        };
        let Some(detail) = exited else {
            graceful_stop(
                &spec,
                &mut current,
                spec.stop_timeout.unwrap_or(stop_timeout),
            )
            .await;
            status.set_group(None);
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
            _ = stop.wait_for(|s| *s) => true,
        };
        if stopped {
            status.set(Status::Stopped);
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
    if tokio::time::timeout(timeout, current.child.wait())
        .await
        .is_err()
    {
        warn!(service = %spec.name, "service did not stop in time; ending it");
    }
    current.group.kill();
    let _ = current.child.wait().await;
}

/// The last `lines` lines of a log file (reads at most the last 256 KiB).
pub fn tail(path: &Path, lines: usize) -> std::io::Result<Vec<String>> {
    let mut f = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let len = f.metadata()?.len();
    let start = len.saturating_sub(256 * 1024);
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

#[cfg(test)]
mod tests {
    use super::*;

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
