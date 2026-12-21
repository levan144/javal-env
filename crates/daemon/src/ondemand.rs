//! On-demand web services: a site server (Nginx, Apache) or a service with
//! a web page that sleeps until the front proxy gets a request for it, and
//! stops again after `idle_minutes` without requests.
//!
//! The setting lives in `config.toml` as `[on_demand.<service>]`. The proxy
//! wakes a service through [`DaemonWaker`] and counts its requests; the
//! idle watch ([`watch_idle`]) runs only while an on-demand service is
//! awake, once a minute, and stops the ones nobody used.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use javal_env_core::config::{Config, MAX_IDLE_MINUTES};
use javal_env_core::paths::Paths;
use javal_env_core::rpc::{OnDemandInfo, OnDemandParams, method};
use javal_env_core::site;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::installer::InstallError;
use crate::proxy::{Wake, Waker};

type Result<T> = std::result::Result<T, InstallError>;

/// How long a failed wake is reported before a request tries again, so a
/// broken service is not started on every request.
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(30);

fn load(paths: &Paths) -> Result<Config> {
    Config::load(&paths.config_file()).map_err(|e| InstallError::Invalid(e.to_string()))
}

/// Whether service `name` of module `m` can run on demand: a site server,
/// or a service with a web page whose every port is a web page port. A
/// port that is not (Mailpit's SMTP) would be refused while it sleeps and
/// would not count as use, so such services wait for TCP waking.
pub fn capable(m: &javal_env_core::module::Manifest, name: &str) -> bool {
    if site::SERVERS.contains(&name) {
        return true;
    }
    let Some(t) = m.services.iter().find(|t| t.name == name) else {
        return false;
    };
    let web: Vec<u16> = crate::web::pages_of(m)
        .iter()
        .filter(|p| p.service == name)
        .map(|p| p.port)
        .collect();
    !web.is_empty() && t.ports.iter().all(|p| web.contains(p))
}

/// Whether `service` can run on demand at all: a site server, or a service
/// whose module has a web page. Says why not otherwise.
fn check_kind(paths: &Paths, service: &str) -> Result<()> {
    if crate::services::is_pool(service) {
        return Err(InstallError::Invalid(format!(
            "{service} is a PHP pool; it starts and stops with the web server, so make \
             the web server on demand instead"
        )));
    }
    let catalog = crate::modules::catalog(paths)?;
    let Some((m, _)) = catalog.service(service) else {
        return Err(InstallError::NotFound(format!(
            "unknown service `{service}`"
        )));
    };
    if capable(m, service) {
        Ok(())
    } else {
        Err(InstallError::Invalid(format!(
            "{service} cannot run on demand: only web servers and services whose ports are \
             all web pages can, since a request through the front proxy is what wakes them \
             and keeps them awake"
        )))
    }
}

/// Turn on-demand on or off for a service, as `services.set_on_demand`.
pub fn set(paths: &Paths, p: &OnDemandParams) -> Result<()> {
    check_kind(paths, &p.service)?;
    let config = load(paths)?;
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
    if !config.front_proxy() {
        return Err(InstallError::Invalid(
            "on-demand services need the front proxy, which wakes them; turn it on with \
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

/// On-demand services a request can wake now, with their idle minutes:
/// the front proxy is on, the module is on, and a web page has its name.
pub fn wakeable(paths: &Paths) -> Result<Vec<(String, u16)>> {
    let config = load(paths)?;
    if config.on_demand.is_empty() || !config.front_proxy() {
        return Ok(Vec::new());
    }
    let enabled = config.enabled_modules();
    let catalog = crate::modules::catalog(paths)?;
    let pages = crate::web::pages(paths)?;
    let mut out = Vec::new();
    for name in config.on_demand.keys() {
        let Some((m, _)) = catalog.service(name) else {
            continue;
        };
        if !enabled.contains(&m.id) {
            continue;
        }
        let reachable = site::SERVERS.contains(&name.as_str())
            || pages
                .iter()
                .any(|p| &p.service == name && p.problem.is_none());
        if reachable && let Some(minutes) = config.on_demand(name) {
            out.push((name.clone(), minutes));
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
                    active: active.iter().any(|(n, _)| n == name),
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

/// Starts sleeping services for the proxy, through the same path as
/// `services.start`, one start per service at a time.
#[derive(Debug)]
pub struct DaemonWaker {
    state: Weak<crate::State>,
    wakes: Mutex<HashMap<String, Waking>>,
}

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

    fn wake(&self, service: &str) -> watch::Receiver<Wake> {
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
        let Some(state) = self.state.upgrade() else {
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
            info!(service = %name, "starting on-demand service for a request");
            let outcome = match crate::service_action(&state, method::SERVICES_START, &name).await {
                Err(e) => Wake::Failed(e.message),
                Ok(i) if i.status == "failed" => Wake::Failed(
                    i.message
                        .unwrap_or_else(|| "it stopped right after starting".into()),
                ),
                Ok(_) => Wake::Ready,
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

/// Start the idle watch unless it runs. Call after an on-demand service
/// started; the watch ends by itself once none is awake.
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

/// Whether any on-demand service runs; the services and their minutes.
async fn awake(state: &crate::State) -> Vec<(String, u16)> {
    let paths = state.paths.clone();
    let list = match tokio::task::spawn_blocking(move || wakeable(&paths)).await {
        Ok(Ok(l)) => l,
        Ok(Err(e)) => {
            warn!(error = %e, "idle watch cannot read the on-demand services");
            Vec::new()
        }
        Err(e) => {
            warn!(error = %e, "idle watch task failed");
            Vec::new()
        }
    };
    let mut out = Vec::new();
    for (name, minutes) in list {
        if state.supervisor.active_spec(&name).await.is_some() {
            out.push((name, minutes));
        }
    }
    out
}

async fn idle_loop(state: Arc<crate::State>) {
    use std::sync::atomic::Ordering;
    loop {
        let minute = state.idle_minute();
        tokio::time::sleep(minute).await;
        let running = awake(&state).await;
        if running.is_empty() {
            state.idle_watch.store(false, Ordering::SeqCst);
            // A service may have started between the check and the store;
            // its watch_idle call saw the flag still set.
            if awake(&state).await.is_empty()
                || state
                    .idle_watch
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
            {
                return;
            }
            continue;
        }
        for (name, minutes) in running {
            stop_if_idle(&state, &name, minute * u32::from(minutes)).await;
        }
    }
}

/// Stop `name` when nobody used it for `limit`; returns whether it did.
async fn stop_if_idle(state: &crate::State, name: &str, limit: Duration) -> bool {
    let idle = || state.proxy.idle_for(name).is_some_and(|i| i >= limit);
    if !idle() {
        return false;
    }
    // Waiting for the lock can take as long as an install does, and a
    // request may have come in meanwhile: look again once it is held.
    let guard = state.changes.lock().await;
    if !idle() {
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
        assert!(msg(set(&paths, &params("mariadb", true, None))).contains("cannot run on demand"));
        assert!(msg(set(&paths, &params("nope", true, None))).contains("unknown service"));
        assert!(msg(set(&paths, &params("php-8.3", true, None))).contains("PHP pool"));
        assert!(msg(set(&paths, &params("nginx", true, Some(0)))).contains("1-1440"));
        assert!(msg(set(&paths, &params("nginx", true, Some(1441)))).contains("1-1440"));
        assert!(msg(set(&paths, &params("nginx", false, Some(5)))).contains("enabled = true"));

        let file = paths.config_file();
        std::fs::create_dir_all(file.parent().expect("dir")).expect("mkdir");
        std::fs::write(&file, "[services]\nfront_proxy = false\n").expect("write");
        assert!(msg(set(&paths, &params("nginx", true, None))).contains("front proxy"));
        // Turning it off always works.
        set(&paths, &params("nginx", false, None)).expect("off");
    }

    #[test]
    fn only_services_with_web_ports_alone_are_capable() {
        let m = |ports: &str| {
            javal_env_core::module::Manifest::parse(
                "inbox.toml",
                &format!(
                    "id = \"ge.javal.env.inbox\"\nname = \"Inbox\"\ntool = \"inbox\"\n\
                     category = \"mail\"\nbinaries = [\"inbox\"]\n[[services]]\n\
                     name = \"inbox\"\nbinary = \"inbox\"\nports = [{ports}]\n\
                     [[web]]\nport = 8025\n"
                ),
            )
            .expect("manifest")
        };
        assert!(capable(&m("8025"), "inbox"));
        // SMTP on 1025 would be refused while it sleeps.
        assert!(!capable(&m("1025, 8025"), "inbox"));
        assert!(!capable(&m("8025"), "other"));
        let nginx = crate::modules::catalog(&Paths::under(std::path::Path::new("/nonexistent")))
            .expect("catalog");
        let (m, _) = nginx.service("nginx").expect("nginx");
        assert!(capable(m, "nginx"));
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
        assert_eq!(wakeable(&paths).expect("list"), vec![("nginx".into(), 3)]);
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
