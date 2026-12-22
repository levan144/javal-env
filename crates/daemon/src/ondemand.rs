//! On-demand services: they sleep until someone needs them and stop again
//! after `idle_minutes` without use.
//!
//! The setting lives in `config.toml` as `[on_demand.<service>]`. Two things
//! wake a service, both through [`DaemonWaker`]: a request to the front
//! proxy (web servers and web pages), and a connection to one of its ports,
//! which the daemon holds while it sleeps ([`crate::held`]; every service
//! but the web servers, whose ports only the proxy uses). The idle watch
//! ([`watch_idle`]) runs only while an on-demand service is awake, once a
//! minute, and stops the ones nobody used.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use javal_env_core::config::{Config, MAX_IDLE_MINUTES};
use javal_env_core::module::{OnDemand, ServiceTemplate};
use javal_env_core::paths::Paths;
use javal_env_core::rpc::{OnDemandInfo, OnDemandParams, ServiceInfo, method};
use javal_env_core::site;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::conns;
use crate::installer::InstallError;
use crate::proxy::{Wake, Waker};
use crate::supervisor::Status;

type Result<T> = std::result::Result<T, InstallError>;

/// How long a failed wake is reported before a request tries again, so a
/// broken service is not started on every request.
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(30);

fn load(paths: &Paths) -> Result<Config> {
    Config::load(&paths.config_file()).map_err(|e| InstallError::Invalid(e.to_string()))
}

/// The ports of `t` the daemon holds while the service sleeps. Range ports
/// (FTP passive ports) are opened by the service itself when needed.
fn held_ports(t: &ServiceTemplate) -> Vec<u16> {
    if site::SERVERS.contains(&t.name.as_str()) || !conns::SUPPORTED {
        return Vec::new();
    }
    let mut ports = t.ports.clone();
    ports.retain(|p| !t.range_ports.contains(p));
    ports
}

/// Whether `t` can run on demand: a web server or a service with a port,
/// unless its manifest says `on_demand = "never"`.
pub fn capable(t: &ServiceTemplate) -> bool {
    t.on_demand == OnDemand::Allowed
        && (site::SERVERS.contains(&t.name.as_str()) || !held_ports(t).is_empty())
}

/// Whether `service` can run on demand at all. Says why not otherwise.
fn check_kind(paths: &Paths, service: &str) -> Result<()> {
    if crate::services::is_pool(service) {
        return Err(InstallError::Invalid(format!(
            "{service} is a PHP pool; it starts and stops with the web server, so make \
             the web server on demand instead"
        )));
    }
    let catalog = crate::modules::catalog(paths)?;
    let Some((_, t)) = catalog.service(service) else {
        return Err(InstallError::NotFound(format!(
            "unknown service `{service}`"
        )));
    };
    if capable(t) {
        return Ok(());
    }
    let why = if t.on_demand == OnDemand::Never {
        "its plugin says it must not sleep"
    } else {
        "it has no port, so nothing would wake it"
    };
    Err(InstallError::Invalid(format!(
        "{service} cannot run on demand: {why}"
    )))
}

/// Turn on-demand on or off for a service, as `services.set_on_demand`.
pub fn set(paths: &Paths, p: &OnDemandParams) -> Result<()> {
    let config = load(paths)?;
    // Turning it off always works, also for a service that lost the ability
    // (a plugin update said `never`) or is gone.
    if p.enabled || !config.on_demand.contains_key(&p.service) {
        check_kind(paths, &p.service)?;
    }
    if !p.enabled {
        if p.idle_minutes.is_some() {
            return Err(InstallError::Invalid(
                "idle_minutes only goes with enabled = true".into(),
            ));
        }
        if !config.on_demand.contains_key(&p.service) {
            return Ok(());
        }
        crate::settings::edit(&paths.config_file(), |doc| {
            if let Some(t) = doc
                .get_mut("on_demand")
                .and_then(toml_edit::Item::as_table_like_mut)
            {
                t.remove(&p.service);
            }
            Ok(())
        })?;
        info!(service = %p.service, "on demand off");
        return Ok(());
    }
    if site::SERVERS.contains(&p.service.as_str()) && !config.front_proxy() {
        return Err(InstallError::Invalid(
            "on-demand web servers need the front proxy, which wakes them; turn it on with \
             `jve settings --front-proxy on`"
                .into(),
        ));
    }
    let minutes = match p.idle_minutes {
        Some(m) if !(1..=MAX_IDLE_MINUTES).contains(&m) => {
            return Err(InstallError::Invalid(format!(
                "idle_minutes must be 1-{MAX_IDLE_MINUTES}, not {m}"
            )));
        }
        Some(m) => m,
        None => config
            .on_demand(&p.service)
            .unwrap_or(javal_env_core::config::DEFAULT_IDLE_MINUTES),
    };
    crate::settings::edit(&paths.config_file(), |doc| {
        let entry = doc.entry("on_demand").or_insert_with(|| {
            let mut t = toml_edit::Table::new();
            // Only `[on_demand.<service>]` headers, no empty `[on_demand]`.
            t.set_implicit(true);
            toml_edit::Item::Table(t)
        });
        let Some(all) = entry.as_table_like_mut() else {
            return Err(InstallError::Invalid(
                "`on_demand` in config.toml must be a table".into(),
            ));
        };
        let mut one = toml_edit::Table::new();
        one.insert("idle_minutes", toml_edit::value(i64::from(minutes)));
        all.insert(&p.service, toml_edit::Item::Table(one));
        Ok(())
    })?;
    info!(service = %p.service, minutes, "on demand on");
    Ok(())
}

/// An on-demand service that something can wake now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wakeable {
    pub name: String,
    pub idle_minutes: u16,
    /// Requests through the front proxy wake it.
    pub proxy: bool,
    /// Connections to these ports wake it; empty when it is only reachable
    /// through the front proxy.
    pub ports: Vec<u16>,
}

/// On-demand services that something can wake now. Their module is on, and
/// either the front proxy serves a name of theirs or they have ports to
/// hold and an installed version to start.
pub fn wakeable(paths: &Paths) -> Result<Vec<Wakeable>> {
    let config = load(paths)?;
    if config.on_demand.is_empty() {
        return Ok(Vec::new());
    }
    let enabled = config.enabled_modules();
    let catalog = crate::modules::catalog(paths)?;
    // A site file that does not load must not keep databases from waking;
    // the proxy's own update reports it.
    let pages = if config.front_proxy() {
        crate::web::pages(paths).unwrap_or_else(|e| {
            debug!(error = %e, "web pages of on-demand services are unknown");
            Vec::new()
        })
    } else {
        Vec::new()
    };
    let mut out = Vec::new();
    for name in config.on_demand.keys() {
        let Some((m, t)) = catalog.service(name) else {
            continue;
        };
        let Some(idle_minutes) = config.on_demand(name) else {
            continue;
        };
        if !enabled.contains(&m.id) || !capable(t) {
            continue;
        }
        let proxy = config.front_proxy()
            && (site::SERVERS.contains(&name.as_str())
                || pages
                    .iter()
                    .any(|p| &p.service == name && p.problem.is_none()));
        let mut ports = held_ports(t);
        // Without a version to start, a refused connection is more honest
        // than one that is accepted and then closed.
        if !ports.is_empty() && crate::services::check_startable(paths, name).is_err() {
            ports.clear();
        }
        if proxy || !ports.is_empty() {
            out.push(Wakeable {
                name: name.clone(),
                idle_minutes,
                proxy,
                ports,
            });
        }
    }
    Ok(out)
}

/// `ServiceInfo.on_demand` for every service that has the setting.
pub fn infos(paths: &Paths) -> HashMap<String, OnDemandInfo> {
    let Ok(config) = load(paths) else {
        return HashMap::new();
    };
    // A broken page or site file must not hide the setting itself.
    let active = wakeable(paths).unwrap_or_else(|e| {
        warn!(error = %e, "cannot tell which on-demand services can wake");
        Vec::new()
    });
    config
        .on_demand
        .keys()
        .filter_map(|name| {
            Some((
                name.clone(),
                OnDemandInfo {
                    idle_minutes: config.on_demand(name)?,
                    active: active.iter().any(|w| &w.name == name),
                },
            ))
        })
        .collect()
}

/// The last start of one service: how it goes, and when it ended.
#[derive(Debug)]
struct Waking {
    progress: watch::Receiver<Wake>,
    ended: Arc<Mutex<Option<Instant>>>,
}

/// Starts sleeping services for the proxy and for connections to held
/// ports, through the same path as
/// `services.start`, one start per service at a time.
#[derive(Debug)]
pub struct DaemonWaker {
    state: Weak<crate::State>,
    wakes: Mutex<HashMap<String, Waking>>,
}

/// How long after a start a service that refuses connections counts as
/// still starting rather than broken.
const SLOW_START: Duration = Duration::from_secs(120);

impl DaemonWaker {
    pub fn new(state: Weak<crate::State>) -> Self {
        Self {
            state,
            wakes: Mutex::default(),
        }
    }
}

impl Waker for DaemonWaker {
    fn pending(&self, service: &str) -> Option<watch::Receiver<Wake>> {
        let wakes = self.wakes.lock().unwrap_or_else(|e| e.into_inner());
        let w = wakes.get(service)?;
        (*w.progress.borrow() == Wake::Starting && w.progress.has_changed().is_ok())
            .then(|| w.progress.clone())
    }

    fn just_woke<'a>(
        &'a self,
        service: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            let recent = {
                let wakes = self.wakes.lock().unwrap_or_else(|e| e.into_inner());
                wakes.get(service).is_some_and(|w| {
                    let ended = *w.ended.lock().unwrap_or_else(|e| e.into_inner());
                    *w.progress.borrow() == Wake::Ready
                        && ended.is_some_and(|at| at.elapsed() < SLOW_START)
                })
            };
            // One that crashed is broken, not slow.
            match self.state.upgrade() {
                Some(state) if recent => {
                    matches!(
                        state.supervisor.status(service).await,
                        Status::Running { .. }
                    )
                }
                _ => false,
            }
        })
    }

    fn wake(&self, service: &str) -> watch::Receiver<Wake> {
        // Not remembered as a failed start, so it can wake right after.
        if self
            .state
            .upgrade()
            .is_some_and(|s| is_kept_asleep(&s, service))
        {
            return watch::channel(Wake::Failed(KEPT_ASLEEP.into())).1;
        }
        let mut wakes = self.wakes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(w) = wakes.get(service) {
            let ended = *w.ended.lock().unwrap_or_else(|e| e.into_inner());
            let current = w.progress.borrow().clone();
            // A start task that ended without saying how (it panicked) left
            // `Starting` behind for good: start anew.
            let alive = w.progress.has_changed().is_ok();
            match (current, ended) {
                // Join the start under way.
                (Wake::Starting, _) if alive => return w.progress.clone(),
                // Do not start a broken service on every request.
                (Wake::Failed(_), Some(at)) if at.elapsed() < RETRY_AFTER_FAILURE => {
                    return w.progress.clone();
                }
                // It stopped again since (the request saw it asleep): start anew.
                _ => {}
            }
        }
        let (tx, rx) = watch::channel(Wake::Starting);
        let state = self.state.upgrade().filter(|s| !*s.shutdown.borrow());
        let Some(state) = state else {
            let _ = tx.send(Wake::Failed("the daemon is stopping".into()));
            return rx;
        };
        let ended = Arc::new(Mutex::new(None));
        wakes.insert(
            service.to_owned(),
            Waking {
                progress: rx.clone(),
                ended: ended.clone(),
            },
        );
        let name = service.to_owned();
        tokio::spawn(async move {
            info!(service = %name, "starting on-demand service");
            let outcome = match start(&state, &name).await {
                Ok(()) => Wake::Ready,
                Err(why) => Wake::Failed(why),
            };
            if let Wake::Failed(why) = &outcome {
                warn!(service = %name, error = %why, "on-demand service did not start");
            }
            *ended.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            let _ = tx.send(outcome);
        });
        rx
    }
}

/// Start `name` because something needs it; says why not on failure.
async fn start(state: &crate::State, name: &str) -> std::result::Result<(), String> {
    let guard = state.changes.lock().await;
    if state.supervisor.active_spec(name).await.is_none() {
        // The wait for the lock may have been for the change that turned on
        // demand off, or for an action that needs the service stopped.
        let list = load_wakeable(state).await.unwrap_or_default();
        if !list.iter().any(|w| w.name == name) {
            return Err("it is no longer on demand".into());
        }
        if is_kept_asleep(state, name) {
            return Err(KEPT_ASLEEP.into());
        }
    }
    let info = crate::service_action_locked(state, &guard, method::SERVICES_START, name)
        .await
        .map_err(|e| e.message)?;
    // `restarting`: it crashed and the supervisor tries again. That is a
    // failure here, so that retrying clients do not start it over and over.
    if info.status == "running" {
        Ok(())
    } else {
        Err(info
            .message
            .unwrap_or_else(|| "it stopped right after starting".into()))
    }
}

const KEPT_ASLEEP: &str = "an action that needs it stopped is running";

fn is_kept_asleep(state: &crate::State, name: &str) -> bool {
    let kept = state.kept_asleep.lock().unwrap_or_else(|e| e.into_inner());
    kept.iter().any(|n| n == name)
}

/// While this lives, no request or connection wakes the service.
pub struct KeptAsleep<'a> {
    state: &'a crate::State,
    name: String,
}

impl std::fmt::Debug for KeptAsleep<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("KeptAsleep").field(&self.name).finish()
    }
}

/// Keep `name` from being woken; a start by hand still works.
pub async fn keep_asleep<'a>(state: &'a crate::State, name: &str) -> KeptAsleep<'a> {
    state
        .kept_asleep
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(name.to_owned());
    let guard = KeptAsleep {
        state,
        name: name.to_owned(),
    };
    // A wake that already passed the check has the lock; see it through, so
    // the caller sees that the service runs.
    drop(state.changes.lock().await);
    guard
}

impl Drop for KeptAsleep<'_> {
    fn drop(&mut self) {
        let mut kept = self
            .state
            .kept_asleep
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(i) = kept.iter().position(|n| *n == self.name) {
            kept.swap_remove(i);
        }
    }
}

/// Start the idle watch unless it runs. Call after an on-demand service
/// started, or when a port could not be held; the watch ends by itself once
/// none is awake and every port is held.
pub fn watch_idle(state: &crate::State) {
    if state
        .idle_watch
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        )
        .is_err()
    {
        return;
    }
    let Some(state) = state.me.upgrade() else {
        state
            .idle_watch
            .store(false, std::sync::atomic::Ordering::SeqCst);
        return;
    };
    tokio::spawn(idle_loop(state));
}

/// Read which on-demand services something can wake; problems are logged.
async fn load_wakeable(state: &crate::State) -> Option<Vec<Wakeable>> {
    let paths = state.paths.clone();
    match tokio::task::spawn_blocking(move || wakeable(&paths)).await {
        Ok(Ok(l)) => Some(l),
        Ok(Err(e)) => {
            warn!(error = %e, "cannot read the on-demand services");
            None
        }
        Err(e) => {
            warn!(error = %e, "reading the on-demand services failed");
            None
        }
    }
}

/// On-demand services that run now.
async fn awake(state: &crate::State) -> Vec<Wakeable> {
    let mut out = Vec::new();
    for w in load_wakeable(state).await.unwrap_or_default() {
        if state.supervisor.active_spec(&w.name).await.is_some() {
            out.push(w);
        }
    }
    out
}

/// Hold the ports of sleeping services and track the awake ones, after
/// anything that may have changed either: starts and stops, settings,
/// modules, plugins and versions. The caller holds the change lock.
/// Returns problems (a port that another program has).
pub async fn sync_ports(state: &crate::State) -> Vec<String> {
    // On a broken config, what is held stays as it is.
    let Some(list) = load_wakeable(state).await else {
        return Vec::new();
    };
    let (mut sleeping, mut awake) = (Vec::new(), Vec::new());
    for w in list.into_iter().filter(|w| !w.ports.is_empty()) {
        if state.supervisor.active_spec(&w.name).await.is_some() {
            let dir = crate::services::state_dir(&state.paths, &w.name);
            awake.push((w.name, w.ports, dir));
        } else if !matches!(
            state.supervisor.status(&w.name).await,
            crate::supervisor::Status::Failed { .. }
        ) {
            // One that keeps crashing stays failed until the user starts or
            // stops it; clients that retry would start it all over again.
            sleeping.push((w.name, w.ports));
        }
    }
    let watch = !awake.is_empty();
    let (changed, problems) = state.held.sync(sleeping, awake).await;
    // They sleep only from now on (see `note_held`).
    for name in changed {
        state.supervisor.notify(&name);
    }
    if watch || state.held.has_problems() {
        watch_idle(state);
    }
    problems
}

/// Correct `info` of a sleeping service whose ports are not held: another
/// program has one, or it stopped a moment ago and they are taken next.
pub fn note_held(state: &crate::State, info: &mut ServiceInfo) {
    if info.status != "sleeping"
        || site::SERVERS.contains(&info.name.as_str())
        || state.held.holds(&info.name)
    {
        return;
    }
    "stopped".clone_into(&mut info.status);
    if let (Some(d), Some(why)) = (info.on_demand.as_mut(), state.held.problem(&info.name)) {
        d.active = false;
        info.message = Some(format!("nothing can wake it: {why}"));
    }
}

/// Look at the connection table once, for all awake services.
async fn look(state: &crate::State) -> bool {
    if state.held.tracked().is_empty() {
        return true;
    }
    match tokio::task::spawn_blocking(conns::table).await {
        Ok(Ok(table)) => {
            state.held.look(&table);
            true
        }
        Ok(Err(e)) => {
            warn!(error = %e, "cannot read the TCP connections, so no idle service is stopped");
            false
        }
        Err(_) => false,
    }
}

/// How long nobody used `name`, through the proxy or directly.
fn idle_for(state: &crate::State, name: &str) -> Option<Duration> {
    match (state.proxy.idle_for(name), state.held.idle_for(name)) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

async fn idle_loop(state: Arc<crate::State>) {
    use std::sync::atomic::Ordering;
    loop {
        let minute = state.idle_minute();
        tokio::time::sleep(minute).await;
        let running = awake(&state).await;
        // One ended by itself (it crashed), or a port was taken by another
        // program that may be gone now.
        let ended = |n: &String| !running.iter().any(|w| &w.name == n);
        if state.held.has_problems() || state.held.tracked().iter().any(ended) {
            let _guard = state.changes.lock().await;
            sync_ports(&state).await;
        }
        if running.is_empty() && !state.held.has_problems() {
            state.idle_watch.store(false, Ordering::SeqCst);
            // A service may have started between the check and the store;
            // its watch_idle call saw the flag still set.
            if (awake(&state).await.is_empty() && !state.held.has_problems())
                || state
                    .idle_watch
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
            {
                return;
            }
            continue;
        }
        if look(&state).await {
            for w in running {
                stop_if_idle(&state, &w.name, minute * u32::from(w.idle_minutes)).await;
            }
        }
    }
}

/// Stop `name` when nobody used it for `limit`; returns whether it did.
async fn stop_if_idle(state: &crate::State, name: &str, limit: Duration) -> bool {
    let idle = || idle_for(state, name).is_some_and(|i| i >= limit);
    if !idle() {
        return false;
    }
    // Waiting for the lock can take as long as an install does, and a
    // request or connection may have come in: look again once it is held.
    let guard = state.changes.lock().await;
    if !look(state).await || !idle() {
        return false;
    }
    info!(service = %name, "stopping on-demand service after idle time");
    match crate::service_action_locked(state, &guard, method::SERVICES_STOP, name).await {
        Ok(_) => true,
        Err(e) => {
            warn!(service = %name, error = %e.message, "idle stop failed");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(service: &str, enabled: bool, idle: Option<u16>) -> OnDemandParams {
        OnDemandParams {
            service: service.into(),
            enabled,
            idle_minutes: idle,
        }
    }

    #[test]
    fn set_writes_and_removes_the_setting() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        let file = paths.config_file();
        std::fs::create_dir_all(file.parent().expect("dir")).expect("mkdir");
        std::fs::write(&file, "# mine\n[php]\nworkers = 2\n").expect("write");

        set(&paths, &params("nginx", true, None)).expect("on");
        let c = load(&paths).expect("load");
        assert_eq!(c.on_demand("nginx"), Some(15));
        let text = std::fs::read_to_string(&file).expect("read");
        assert!(
            text.contains("# mine") && text.contains("[on_demand.nginx]"),
            "{text}"
        );
        assert!(!text.contains("[on_demand]\n"), "{text}");

        set(&paths, &params("nginx", true, Some(5))).expect("change");
        assert_eq!(load(&paths).expect("load").on_demand("nginx"), Some(5));
        // Turning it on again keeps the minutes.
        set(&paths, &params("nginx", true, None)).expect("again");
        assert_eq!(load(&paths).expect("load").on_demand("nginx"), Some(5));

        let got = infos(&paths);
        assert_eq!(got["nginx"].idle_minutes, 5);
        assert!(got["nginx"].active, "nginx is on by default: {got:?}");

        set(&paths, &params("nginx", false, None)).expect("off");
        assert_eq!(load(&paths).expect("load").on_demand("nginx"), None);
        set(&paths, &params("nginx", false, None)).expect("off twice");
        assert!(infos(&paths).is_empty());
    }

    #[test]
    fn set_refuses_what_cannot_wake() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        let msg = |r: Result<()>| r.expect_err("refused").to_string();
        assert!(msg(set(&paths, &params("nope", true, None))).contains("unknown service"));
        assert!(msg(set(&paths, &params("php-8.3", true, None))).contains("PHP pool"));
        assert!(msg(set(&paths, &params("nginx", true, Some(0)))).contains("1-1440"));
        assert!(msg(set(&paths, &params("nginx", true, Some(1441)))).contains("1-1440"));
        assert!(msg(set(&paths, &params("nginx", false, Some(5)))).contains("enabled = true"));

        let file = paths.config_file();
        std::fs::create_dir_all(file.parent().expect("dir")).expect("mkdir");
        std::fs::write(&file, "[services]\nfront_proxy = false\n").expect("write");
        assert!(msg(set(&paths, &params("nginx", true, None))).contains("front proxy"));
        // Databases are woken by connections, not by the proxy.
        if conns::SUPPORTED {
            set(&paths, &params("mariadb", true, None)).expect("no proxy needed");
        }
        // Turning it off always works.
        set(&paths, &params("nginx", false, None)).expect("off");
    }

    #[test]
    fn services_with_a_port_are_capable_unless_told_never() {
        let service = |lines: &str| {
            javal_env_core::module::Manifest::parse(
                "inbox.toml",
                &format!(
                    "id = \"ge.javal.env.inbox\"\nname = \"Inbox\"\ntool = \"inbox\"\n\
                     category = \"mail\"\nbinaries = [\"inbox\"]\n[[services]]\n\
                     name = \"inbox\"\nbinary = \"inbox\"\n{lines}\n"
                ),
            )
            .expect("manifest")
            .services
            .remove(0)
        };
        let both = service("ports = [1025, 8025]\nport_ranges = [[2000, 2002]]");
        assert_eq!(capable(&both), conns::SUPPORTED);
        if conns::SUPPORTED {
            assert_eq!(held_ports(&both), vec![1025, 8025]);
        }
        assert!(!capable(&service("ports = []")));
        assert!(!capable(&service("ports = [1025]\non_demand = \"never\"")));
        let catalog = crate::modules::catalog(&Paths::under(std::path::Path::new("/nonexistent")))
            .expect("catalog");
        let (_, nginx) = catalog.service("nginx").expect("nginx");
        assert!(capable(nginx));
        assert!(held_ports(nginx).is_empty(), "only the proxy uses its port");
    }

    #[tokio::test]
    async fn a_request_during_the_wait_for_the_lock_prevents_the_stop() {
        use crate::proxy::{Backend, Routes};
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir().expect("tmp");
        let state = crate::State::new("test".into(), Paths::under(dir.path()), None);
        // A server that takes requests and never answers, so they stay open.
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = silent.local_addr().expect("addr").port();
        let mut routes = Routes::default();
        routes.hosts.insert(
            "shop.test".into(),
            Backend::server("nginx", Some((port, port))).on_demand((port, port)),
        );
        state.proxy.set_routes(routes);
        let any = "127.0.0.1:0".parse().expect("addr");
        let http = state.proxy.start(any, any).await.expect("proxy").http;

        let limit = Duration::from_millis(100);
        tokio::time::sleep(limit * 2).await;
        assert!(state.proxy.idle_for("nginx").expect("tracked") >= limit);

        // Idle for long enough, but another change (an install) is under way.
        let busy = state.changes.lock().await;
        let stopping = {
            let state = state.clone();
            tokio::spawn(async move { stop_if_idle(&state, "nginx", limit).await })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!stopping.is_finished(), "waits for the lock");
        let mut client = tokio::net::TcpStream::connect(http).await.expect("connect");
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: shop.test\r\n\r\n")
            .await
            .expect("request");
        let _open = silent.accept().await.expect("request reached the server");
        drop(busy);
        assert!(!stopping.await.expect("join"), "stopped while in use");

        // Without a request it does stop.
        drop(client);
        drop(_open);
        tokio::time::sleep(limit * 3).await;
        assert!(stop_if_idle(&state, "nginx", limit).await);
        state.proxy.stop().await;
    }

    #[tokio::test]
    async fn a_wake_that_waited_for_the_switch_off_does_nothing() {
        let dir = tempfile::tempdir().expect("tmp");
        let state = crate::State::new("test".into(), Paths::under(dir.path()), None);
        set(&state.paths, &params("nginx", true, None)).expect("on");
        let change = state.changes.lock().await;
        let mut wake = DaemonWaker::new(state.me.clone()).wake("nginx");
        set(&state.paths, &params("nginx", false, None)).expect("off");
        drop(change);
        let got = wake
            .wait_for(|w| *w != Wake::Starting)
            .await
            .expect("answer")
            .clone();
        assert_eq!(got, Wake::Failed("it is no longer on demand".into()));
    }

    #[test]
    fn off_works_for_a_service_that_lost_the_ability() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        let file = paths.config_file();
        std::fs::create_dir_all(file.parent().expect("dir")).expect("mkdir");
        // A pool never had it and `ghost` is gone: both stand for that.
        std::fs::write(&file, "[on_demand.ghost]\n[on_demand.\"php-8.3\"]\n").expect("write");
        for name in ["ghost", "php-8.3"] {
            assert!(set(&paths, &params(name, true, None)).is_err());
            set(&paths, &params(name, false, None)).expect("off");
        }
        assert!(load(&paths).expect("load").on_demand.is_empty());
        assert!(set(&paths, &params("ghost", false, None)).is_err(), "typo");
    }

    #[test]
    fn only_reachable_services_can_wake() {
        let dir = tempfile::tempdir().expect("tmp");
        let paths = Paths::under(dir.path());
        let file = paths.config_file();
        std::fs::create_dir_all(file.parent().expect("dir")).expect("mkdir");
        std::fs::write(
            &file,
            "[modules]\nenabled = [\"ge.javal.env.nginx\"]\n\
             [on_demand.nginx]\nidle_minutes = 3\n[on_demand.apache]\n[on_demand.ghost]\n",
        )
        .expect("write");
        // Apache's module is off; `ghost` is no service.
        assert_eq!(
            wakeable(&paths).expect("list"),
            vec![Wakeable {
                name: "nginx".into(),
                idle_minutes: 3,
                proxy: true,
                ports: Vec::new(),
            }]
        );
        let got = infos(&paths);
        assert!(got["nginx"].active);
        assert!(!got["apache"].active);

        std::fs::write(
            &file,
            "[services]\nfront_proxy = false\n[on_demand.nginx]\n",
        )
        .expect("write");
        assert!(wakeable(&paths).expect("list").is_empty());
        assert!(!infos(&paths)["nginx"].active);
    }
}
