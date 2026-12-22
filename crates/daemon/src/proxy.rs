//! Front proxy: owns `127.0.0.1:80` and `:443`, ends TLS, and forwards
//! each request by its host name: to the web server that serves the site
//! (Nginx or Apache on their internal ports), to an app site's port, or to
//! a module's web page (`[[web]]`). A site's path rules (`[[routes]]`) send
//! some paths to other local ports first. Every target is on 127.0.0.1.
//!
//! It runs only while something runs behind it (a site server or a service
//! with a web page), an app site exists or an on-demand service sleeps, so
//! ports 80/443 stay free otherwise. Routes and certificates are swapped in
//! place when sites change; connections in flight keep the old ones.
//!
//! On-demand services: a request for a sleeping one asks the [`Waker`] to
//! start it and waits a few seconds for its port; a browser that waits
//! longer gets a page that reloads itself. The proxy also counts requests
//! per on-demand service ([`FrontProxy::idle_for`]) so the daemon can stop
//! the ones nobody uses.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::Incoming;
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::{Request, Response, StatusCode, Uri, Version};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioIo};
use javal_env_core::rpc::ProxyRoute;
use javal_env_core::site::{PathRoute, backend_tls as speaks_tls, route_for};
use rustls::ServerConfig;
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

type Body = BoxBody<Bytes, hyper::Error>;

#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    #[error(
        "port {port} is in use by {by}, so the front proxy cannot start; \
         stop that program, or turn the front proxy off with \
         `jve settings --front-proxy off`"
    )]
    PortInUse { port: u16, by: String },
    #[error("front proxy cannot listen on {addr}: {source}")]
    Bind {
        addr: SocketAddr,
        source: std::io::Error,
    },
    #[error("loading certificate {path}: {message}")]
    Cert { path: String, message: String },
}

/// What a host name is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A site with files, served by Nginx or Apache.
    Site,
    /// An app site: the user's own dev server on a port.
    App,
    /// A module's web page (`[[web]]`).
    Web,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Site => "site",
            Kind::App => "app",
            Kind::Web => "web",
        }
    }
}

/// Whether the server or service behind a name runs on demand.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Demand {
    /// Started and stopped by the user only.
    #[default]
    Always,
    /// On demand and running: requests count as activity.
    Awake,
    /// On demand and stopped: the first request starts it.
    Asleep,
}

/// How a start that a [`Waker`] runs is going.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wake {
    Starting,
    /// It runs and listens.
    Ready,
    /// It did not start; says why.
    Failed(String),
}

/// Starts sleeping on-demand services; the daemon provides it.
pub trait Waker: Send + Sync + std::fmt::Debug {
    /// Start `service` unless a start is under way (or failed a moment
    /// ago), and follow that start. Must not block.
    fn wake(&self, service: &str) -> watch::Receiver<Wake>;
    /// The start of `service` under way, if any. Routes say a service is
    /// awake before it listens, so requests then wait for it too.
    fn pending(&self, service: &str) -> Option<watch::Receiver<Wake>>;
    /// Whether `service` was woken a short while ago and still runs. A start
    /// ends after a bounded wait, so a slow service may still refuse
    /// connections then.
    fn just_woke<'a>(&'a self, service: &'a str)
    -> Pin<Box<dyn Future<Output = bool> + Send + 'a>>;
}

/// Where requests for one host name go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backend {
    pub kind: Kind,
    /// What serves it, for messages: `nginx`, `apache`, the service of a
    /// web page, or `app`.
    pub server: String,
    /// Ports for requests that came over HTTP and over HTTPS: a site
    /// server's two internal ports (`site::backend_ports`), or one port
    /// twice. `None` while that server or service is not running (unless
    /// it sleeps on demand: then the ports it will listen on).
    pub ports: Option<(u16, u16)>,
    /// Path rules, tried before the rest.
    pub paths: Vec<PathRoute>,
    pub demand: Demand,
}

impl Backend {
    /// A site server's backend.
    pub fn server(server: &str, ports: Option<(u16, u16)>) -> Self {
        Self {
            kind: Kind::Site,
            server: server.to_owned(),
            ports,
            paths: Vec::new(),
            demand: Demand::Always,
        }
    }

    /// Mark it as on demand: awake when it has ports, otherwise asleep and
    /// woken on `ports`.
    #[must_use]
    pub fn on_demand(mut self, ports: (u16, u16)) -> Self {
        self.demand = if self.ports.is_some() {
            Demand::Awake
        } else {
            self.ports = Some(ports);
            Demand::Asleep
        };
        self
    }
}

/// Host name (lowercase, no port) to backend, plus where other names go.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Routes {
    pub hosts: BTreeMap<String, Backend>,
    /// Names without a site (`localhost`, a typo): the default server's
    /// welcome page.
    pub fallback: Option<Backend>,
}

impl Routes {
    fn lookup(&self, host: &str) -> Option<&Backend> {
        self.hosts.get(host).or(self.fallback.as_ref())
    }

    pub fn list(&self) -> Vec<ProxyRoute> {
        self.hosts
            .iter()
            .map(|(domain, b)| {
                let mut paths = b.paths.clone();
                paths.sort_by_key(|r| std::cmp::Reverse(r.path.trim_end_matches('/').len()));
                ProxyRoute {
                    domain: domain.clone(),
                    kind: b.kind.as_str().to_owned(),
                    server: b.server.clone(),
                    port: b.ports.map(|p| p.0),
                    paths,
                    sleeping: b.demand == Demand::Asleep,
                }
            })
            .collect()
    }
}

/// What the proxy should serve, worked out from the site files.
#[derive(Debug)]
pub struct Plan {
    pub routes: Routes,
    /// `None` when certificates failed; the reason is in `warnings`.
    pub tls: Option<Arc<ServerConfig>>,
    pub warnings: Vec<String>,
}

/// Routes for every site (to its server's internal ports when that server
/// is in `running`), app site and module web page (when its service is in
/// `services`), and certificates from the local CA, created or renewed as
/// needed. A certificate problem turns HTTPS off, never HTTP. Servers and
/// services in `on_demand` that do not run are woken by the first request.
pub fn plan(
    paths: &javal_env_core::paths::Paths,
    running: &[(String, (u16, u16))],
    services: &[String],
    on_demand: &[String],
) -> Result<Plan, crate::installer::InstallError> {
    let sites = crate::sites::load_sites(paths)?;
    let port_of = |server: &str| running.iter().find(|(s, _)| s == server).map(|(_, p)| *p);
    let mut routes = Routes {
        // Names without a site get the first server's welcome page.
        fallback: running
            .first()
            .map(|(server, ports)| Backend::server(server, Some(*ports))),
        ..Routes::default()
    };
    for s in &sites {
        let mut b = match s.proxy {
            Some(port) => Backend {
                kind: Kind::App,
                server: "app".to_owned(),
                ports: Some((port, port)),
                paths: Vec::new(),
                demand: Demand::Always,
            },
            None => {
                let b = Backend::server(s.server(), port_of(s.server()));
                if on_demand.iter().any(|d| d == s.server()) {
                    b.on_demand(javal_env_core::site::backend_ports(s.server()))
                } else {
                    b
                }
            }
        };
        b.paths = s.routes.clone();
        routes.hosts.insert(s.domain(), b);
    }
    let mut warnings = Vec::new();
    for p in crate::web::pages(paths)? {
        if let Some(problem) = &p.problem {
            warnings.push(format!("{} is not reachable by name: {problem}", p.domain));
            continue;
        }
        let up = services.contains(&p.service);
        let b = Backend {
            kind: Kind::Web,
            server: p.service.clone(),
            ports: up.then_some((p.port, p.port)),
            paths: Vec::new(),
            demand: Demand::Always,
        };
        let b = if on_demand.contains(&p.service) {
            b.on_demand((p.port, p.port))
        } else {
            b
        };
        routes.hosts.insert(p.domain.clone(), b);
    }
    let names = crate::web::local_names(paths)?;
    let tls = crate::tls::ensure(paths, &names)
        .map_err(|e| e.to_string())
        .and_then(|notes| {
            warnings.extend(notes);
            let files: Vec<_> = names
                .iter()
                .map(|(key, domain)| {
                    let (crt, key) = crate::tls::cert_files(paths, key);
                    (domain.clone(), crt, key)
                })
                .collect();
            let refs: Vec<(String, &Path, &Path)> = files
                .iter()
                .map(|(d, c, k)| (d.clone(), c.as_path(), k.as_path()))
                .collect();
            let (crt, key) = crate::tls::default_cert_files(paths);
            tls_config((&crt, &key), &refs).map_err(|e| e.to_string())
        });
    let tls = match tls {
        Ok(t) => Some(t),
        Err(e) => {
            warnings.push(format!("HTTPS is off: {e}"));
            None
        }
    };
    Ok(Plan {
        routes,
        tls,
        warnings,
    })
}

/// Picks a site's certificate by the name the browser asks for (SNI); the
/// `localhost` certificate for anything else.
#[derive(Debug, Default)]
struct SniCerts {
    by_name: BTreeMap<String, Arc<CertifiedKey>>,
    default: Option<Arc<CertifiedKey>>,
}

impl ResolvesServerCert for SniCerts {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        hello
            .server_name()
            .and_then(|n| self.by_name.get(&n.to_ascii_lowercase()))
            .or(self.default.as_ref())
            .cloned()
    }
}

fn load_key(cert: &Path, key: &Path) -> Result<Arc<CertifiedKey>, ProxyError> {
    let bad = |path: &Path, message: String| ProxyError::Cert {
        path: path.display().to_string(),
        message,
    };
    let chain = CertificateDer::pem_file_iter(cert)
        .and_then(|it| it.collect::<Result<Vec<_>, _>>())
        .map_err(|e| bad(cert, e.to_string()))?;
    if chain.is_empty() {
        return Err(bad(cert, "no certificate in the file".into()));
    }
    let der = PrivateKeyDer::from_pem_file(key).map_err(|e| bad(key, e.to_string()))?;
    let signer = rustls::crypto::ring::sign::any_supported_type(&der)
        .map_err(|e| bad(key, e.to_string()))?;
    Ok(Arc::new(CertifiedKey::new(chain, signer)))
}

/// TLS settings from certificate files: `default` for unknown names, and
/// one `(domain, cert, key)` per site.
pub fn tls_config(
    default: (&Path, &Path),
    sites: &[(String, &Path, &Path)],
) -> Result<Arc<ServerConfig>, ProxyError> {
    let mut certs = SniCerts {
        default: Some(load_key(default.0, default.1)?),
        ..SniCerts::default()
    };
    for (domain, cert, key) in sites {
        certs
            .by_name
            .insert(domain.to_ascii_lowercase(), load_key(cert, key)?);
    }
    // ring is deprecated in rustls for lacking post-quantum key exchange,
    // which does not matter on loopback; aws-lc-rs would need CMake and NASM
    // to build on Windows.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| ProxyError::Cert {
            path: "(TLS settings)".into(),
            message: e.to_string(),
        })?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(certs));
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// Requests to one on-demand service.
#[derive(Debug, Default)]
struct Activity {
    /// When the last request started or ended, in ms since `Shared::base`.
    last_ms: AtomicU64,
    /// Requests (and upgraded connections) open now.
    inflight: AtomicUsize,
}

/// One open request to an on-demand service; dropping it ends it.
#[derive(Debug)]
struct Busy {
    activity: Arc<Activity>,
    base: Instant,
}

fn ms_since(base: Instant) -> u64 {
    u64::try_from(base.elapsed().as_millis()).unwrap_or(u64::MAX)
}

impl Busy {
    fn new(activity: Arc<Activity>, base: Instant) -> Self {
        activity.inflight.fetch_add(1, Ordering::SeqCst);
        activity.last_ms.store(ms_since(base), Ordering::SeqCst);
        Self { activity, base }
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.activity
            .last_ms
            .store(ms_since(self.base), Ordering::SeqCst);
        self.activity.inflight.fetch_sub(1, Ordering::SeqCst);
    }
}

/// How long a request for a sleeping service waits for it before the
/// browser gets the page that reloads itself.
const WAKE_WAIT: Duration = Duration::from_secs(10);

/// What the proxy shares with its connections.
#[derive(Debug)]
struct Shared {
    routes: RwLock<Arc<Routes>>,
    tls: RwLock<Option<Arc<ServerConfig>>>,
    client: Client<HttpConnector, Incoming>,
    /// For a site server that speaks TLS on its second port. It keeps no
    /// idle connections: Apache spends a worker on each TLS connection that
    /// has not sent a request yet, and waits for it when it stops.
    tls_client: Client<HttpsConnector<HttpConnector>, Incoming>,
    waker: RwLock<Option<Arc<dyn Waker>>>,
    wake_wait: RwLock<Duration>,
    /// By on-demand service name.
    activity: std::sync::Mutex<HashMap<String, Arc<Activity>>>,
    base: Instant,
}

impl Shared {
    fn activity(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Activity>>> {
        self.activity.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Count a request to `service` until the returned guard drops.
    fn track(&self, service: &str) -> Busy {
        let a = self
            .activity()
            .entry(service.to_owned())
            .or_default()
            .clone();
        Busy::new(a, self.base)
    }
}

fn read<T: Clone>(lock: &RwLock<T>) -> T {
    lock.read().unwrap_or_else(|e| e.into_inner()).clone()
}

fn write<T>(lock: &RwLock<T>, value: T) {
    *lock.write().unwrap_or_else(|e| e.into_inner()) = value;
}

/// Listening sockets of a running proxy. Dropping it closes them and every
/// open connection except upgraded ones; [`FrontProxy::stop`] ends those
/// too.
#[derive(Debug)]
struct Running {
    http: SocketAddr,
    https: Option<SocketAddr>,
    tasks: JoinSet<()>,
    /// Set on stop; upgraded connections (WebSocket), which outlive their
    /// request, watch it.
    closing: watch::Sender<bool>,
}

/// Addresses a started proxy listens on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Listening {
    pub http: SocketAddr,
    /// `None` when the HTTPS port was taken.
    pub https: Option<SocketAddr>,
}

#[derive(Debug)]
pub struct FrontProxy {
    shared: Arc<Shared>,
    running: Mutex<Option<Running>>,
}

impl Default for FrontProxy {
    fn default() -> Self {
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(std::time::Duration::from_secs(30))
            .build(connector);
        let tls_client = Client::builder(TokioExecutor::new())
            .pool_max_idle_per_host(0)
            .build(crate::backend_tls::connector());
        Self {
            shared: Arc::new(Shared {
                routes: RwLock::new(Arc::new(Routes::default())),
                tls: RwLock::new(None),
                client,
                tls_client,
                waker: RwLock::new(None),
                wake_wait: RwLock::new(WAKE_WAIT),
                activity: std::sync::Mutex::new(HashMap::new()),
                base: Instant::now(),
            }),
            running: Mutex::new(None),
        }
    }
}

impl FrontProxy {
    /// Listen on `http`, and on `https` when that port is free. When
    /// already running, only tries HTTPS again if its port was taken. A
    /// taken HTTP port is an error; a taken HTTPS port only leaves HTTPS off.
    pub async fn start(
        &self,
        http: SocketAddr,
        https: SocketAddr,
    ) -> Result<Listening, ProxyError> {
        let mut running = self.running.lock().await;
        if let Some(r) = running.as_mut() {
            if r.https.is_none()
                && let Ok(l) = TcpListener::bind(https).await
            {
                r.https = l.local_addr().ok();
                info!(https = ?r.https, "front proxy HTTPS port free again");
                r.tasks.spawn(accept_loop(
                    l,
                    self.shared.clone(),
                    true,
                    r.closing.subscribe(),
                ));
            }
            return Ok(Listening {
                http: r.http,
                https: r.https,
            });
        }
        let bind_err = |addr: SocketAddr, source: std::io::Error| {
            if crate::supervisor::port_taken(&source) {
                ProxyError::PortInUse {
                    port: addr.port(),
                    by: crate::listeners::on(addr.port()),
                }
            } else {
                ProxyError::Bind { addr, source }
            }
        };
        let plain = TcpListener::bind(http)
            .await
            .map_err(|e| bind_err(http, e))?;
        let secure = match TcpListener::bind(https).await {
            Ok(l) => Some(l),
            Err(e) => {
                warn!(error = %bind_err(https, e), "front proxy without HTTPS");
                None
            }
        };
        let http = plain.local_addr().map_err(|e| bind_err(http, e))?;
        let https = secure.as_ref().and_then(|l| l.local_addr().ok());
        let (closing, _) = watch::channel(false);
        let mut tasks = JoinSet::new();
        tasks.spawn(accept_loop(
            plain,
            self.shared.clone(),
            false,
            closing.subscribe(),
        ));
        if let Some(l) = secure {
            tasks.spawn(accept_loop(
                l,
                self.shared.clone(),
                true,
                closing.subscribe(),
            ));
        }
        info!(%http, https = ?https, "front proxy listening");
        *running = Some(Running {
            http,
            https,
            tasks,
            closing,
        });
        Ok(Listening { http, https })
    }

    /// Close the ports and every open connection; returns once the ports
    /// are free.
    pub async fn stop(&self) {
        let taken = self.running.lock().await.take();
        if let Some(mut r) = taken {
            let _ = r.closing.send(true);
            r.tasks.shutdown().await;
            info!("front proxy stopped");
        }
    }

    pub async fn listening(&self) -> Option<Listening> {
        self.running.lock().await.as_ref().map(|r| Listening {
            http: r.http,
            https: r.https,
        })
    }

    /// New routes. Activity of on-demand services that went to sleep is
    /// forgotten (unless a request to them is still open); ones that woke
    /// up count as used now, so they get their full idle time.
    pub fn set_routes(&self, routes: Routes) {
        let awake_in = |r: &Routes| -> HashSet<String> {
            r.hosts
                .values()
                .chain(r.fallback.as_ref())
                .filter(|b| b.demand == Demand::Awake)
                .map(|b| b.server.clone())
                .collect()
        };
        let before = awake_in(&read::<Arc<Routes>>(&self.shared.routes));
        let awake = awake_in(&routes);
        write(&self.shared.routes, Arc::new(routes));
        let now = ms_since(self.shared.base);
        let mut activity = self.shared.activity();
        activity.retain(|name, a| awake.contains(name) || a.inflight.load(Ordering::SeqCst) > 0);
        for name in awake {
            let woke = !before.contains(&name);
            let a = activity.entry(name).or_default();
            // Its idle time starts now, whatever an older entry (a request
            // still open from before it stopped) remembers.
            if woke {
                a.last_ms.store(now, Ordering::SeqCst);
            }
        }
    }

    /// How long nobody used on-demand service `service`: zero while a
    /// request to it is open, `None` when it is not awake behind the proxy.
    pub fn idle_for(&self, service: &str) -> Option<Duration> {
        let a = self.shared.activity().get(service)?.clone();
        if a.inflight.load(Ordering::SeqCst) > 0 {
            return Some(Duration::ZERO);
        }
        let now = ms_since(self.shared.base);
        Some(Duration::from_millis(
            now.saturating_sub(a.last_ms.load(Ordering::SeqCst)),
        ))
    }

    /// Who starts sleeping on-demand services.
    pub fn set_waker(&self, waker: Arc<dyn Waker>) {
        write(&self.shared.waker, Some(waker));
    }

    /// How long a request waits for a sleeping service (tests shorten it).
    pub fn set_wake_wait(&self, wait: Duration) {
        write(&self.shared.wake_wait, wait);
    }

    pub fn routes(&self) -> Arc<Routes> {
        read(&self.shared.routes)
    }

    /// New certificates; `None` refuses TLS handshakes until set again.
    pub fn set_tls(&self, config: Option<Arc<ServerConfig>>) {
        write(&self.shared.tls, config);
    }

    pub fn has_tls(&self) -> bool {
        read(&self.shared.tls).is_some()
    }
}

/// Accept connections until the task is dropped; each connection runs in a
/// task of its own, owned by this one so they end together.
async fn accept_loop(
    listener: TcpListener,
    shared: Arc<Shared>,
    secure: bool,
    closing: watch::Receiver<bool>,
) {
    let mut connections = JoinSet::new();
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                // Out of sockets or similar; do not spin.
                warn!(error = %e, "front proxy accept failed");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            }
        };
        let shared = shared.clone();
        let closing = closing.clone();
        connections.spawn(async move {
            if let Err(e) = serve_connection(stream, peer, shared, secure, closing).await {
                debug!(%peer, error = %e, "front proxy connection ended");
            }
        });
        while connections.try_join_next().is_some() {}
    }
}

async fn serve_connection(
    stream: TcpStream,
    peer: SocketAddr,
    shared: Arc<Shared>,
    secure: bool,
    closing: watch::Receiver<bool>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let _ = stream.set_nodelay(true);
    let builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
    let service_shared = shared.clone();
    let service = hyper::service::service_fn(move |req| {
        let shared = service_shared.clone();
        let closing = closing.clone();
        async move { Ok::<_, Infallible>(handle(&shared, req, peer, secure, closing).await) }
    });
    if secure {
        let Some(config) = read(&shared.tls) else {
            return Err("no certificates loaded".into());
        };
        let tls = tokio_rustls::TlsAcceptor::from(config)
            .accept(stream)
            .await?;
        builder
            .serve_connection_with_upgrades(TokioIo::new(tls), service)
            .await
    } else {
        builder
            .serve_connection_with_upgrades(TokioIo::new(stream), service)
            .await
    }
}

/// Lowercase host name without port, from the URI (HTTP/2) or `Host`.
fn request_host<B>(req: &Request<B>) -> Option<String> {
    let raw = match req.uri().authority() {
        Some(a) => a.host().to_owned(),
        None => {
            let value = req.headers().get(header::HOST)?.to_str().ok()?;
            let authority: hyper::http::uri::Authority = value.parse().ok()?;
            authority.host().to_owned()
        }
    };
    let host = raw.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// The `Host` header to send on: what the browser asked for, port included.
fn host_header<B>(req: &Request<B>) -> Option<HeaderValue> {
    match req.uri().authority() {
        Some(a) => HeaderValue::from_str(a.as_str()).ok(),
        None => req.headers().get(header::HOST).cloned(),
    }
}

/// Headers that belong to one connection, never forwarded (RFC 9110 7.6.1).
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

fn is_upgrade<B>(req: &Request<B>) -> bool {
    req.version() == Version::HTTP_11
        && req.headers().contains_key(header::UPGRADE)
        && req
            .headers()
            .get_all(header::CONNECTION)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .any(|t| t.trim().eq_ignore_ascii_case("upgrade"))
}

/// Remove hop-by-hop headers, including those `Connection` names. With
/// `keep_upgrade`, `Connection: upgrade` and `Upgrade` stay (WebSocket).
fn strip_hop_by_hop(headers: &mut HeaderMap, keep_upgrade: bool) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|t| HeaderName::from_bytes(t.trim().as_bytes()).ok())
        .collect();
    let upgrade = headers.get(header::UPGRADE).cloned();
    for name in named {
        headers.remove(name);
    }
    for name in HOP_BY_HOP {
        headers.remove(*name);
    }
    if keep_upgrade && let Some(u) = upgrade {
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        headers.insert(header::UPGRADE, u);
    }
}

/// HTTP/2 browsers may split `Cookie` into several fields; HTTP/1.1
/// backends need one, joined with `; ` (RFC 9113 8.2.3). PHP behind Apache
/// would otherwise get them joined with `, ` and lose the session.
fn join_cookies(headers: &mut HeaderMap) {
    let values: Vec<&[u8]> = headers
        .get_all(header::COOKIE)
        .iter()
        .map(HeaderValue::as_bytes)
        .collect();
    if values.len() < 2 {
        return;
    }
    let joined = values.join(&b"; "[..]);
    if let Ok(v) = HeaderValue::from_bytes(&joined) {
        headers.insert(header::COOKIE, v);
    }
}

/// Set the forwarded headers. Values from the browser are replaced, never
/// appended: this proxy is the first hop, so anything already there is
/// made up.
fn set_forwarded(headers: &mut HeaderMap, peer: SocketAddr, secure: bool, host: &HeaderValue) {
    for name in [
        "forwarded",
        "x-forwarded-for",
        "x-forwarded-proto",
        "x-forwarded-host",
    ] {
        headers.remove(name);
    }
    headers.remove("x-forwarded-port");
    headers.remove("x-real-ip");
    let ip = HeaderValue::from_str(&peer.ip().to_string()).unwrap_or(HeaderValue::from_static(""));
    headers.insert("x-forwarded-for", ip.clone());
    headers.insert("x-real-ip", ip);
    let (proto, port) = if secure {
        ("https", "443")
    } else {
        ("http", "80")
    };
    headers.insert("x-forwarded-proto", HeaderValue::from_static(proto));
    headers.insert("x-forwarded-port", HeaderValue::from_static(port));
    headers.insert("x-forwarded-host", host.clone());
}

fn page(status: StatusCode, title: &str, text: &str) -> Response<Body> {
    page_with(status, title, text, None)
}

/// An HTML page; with `reload`, the browser loads the address again after
/// that many seconds (and clients are told to retry then).
fn page_with(status: StatusCode, title: &str, text: &str, reload: Option<u32>) -> Response<Body> {
    let escape = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    let refresh = reload.map_or_else(String::new, |s| {
        format!("<meta http-equiv=\"refresh\" content=\"{s}\">")
    });
    let html = format!(
        "<!doctype html><meta charset=\"utf-8\">{refresh}<title>{t}</title>\
         <style>body{{font:16px system-ui,sans-serif;margin:3rem auto;max-width:40rem;\
         padding:0 1rem;color:#222}}code{{background:#f2f2f2;padding:0 .25em}}</style>\
         <h1>{t}</h1><p>{x}</p><p><small>Javal Env front proxy</small></p>\n",
        t = escape(title),
        x = escape(text),
    );
    let mut resp = Response::new(
        Full::new(Bytes::from(html))
            .map_err(|never| match never {})
            .boxed(),
    );
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(s) = reload {
        resp.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(s));
    }
    resp
}

/// Start the sleeping service behind `backend` and wait (bounded) for it.
/// `None` once it runs; otherwise the page to answer with.
async fn wake(shared: &Shared, backend: &Backend, host: &str) -> Option<Response<Body>> {
    let server = &backend.server;
    let Some(waker) = read(&shared.waker) else {
        return Some(page(
            StatusCode::SERVICE_UNAVAILABLE,
            "Service not running",
            &format!("{host} is served by {server}, which is not running."),
        ));
    };
    wait_start(shared, waker.wake(server), backend, host).await
}

/// Wait (bounded) for a start to end. `None` once the service runs;
/// otherwise the page to answer with.
async fn wait_start(
    shared: &Shared,
    mut progress: watch::Receiver<Wake>,
    backend: &Backend,
    host: &str,
) -> Option<Response<Body>> {
    let server = &backend.server;
    let wait = read(&shared.wake_wait);
    let state = tokio::time::timeout(wait, progress.wait_for(|w| *w != Wake::Starting))
        .await
        .map(|r| r.map(|w| w.clone()));
    match state {
        Ok(Ok(Wake::Ready)) => None,
        Ok(Ok(Wake::Failed(why))) => Some(page(
            StatusCode::SERVICE_UNAVAILABLE,
            "Could not start",
            &format!(
                "{host} is served by {server}, which starts on demand but did not start: \
                 {why}. See `jve logs {server}`."
            ),
        )),
        // Still starting (or the waker went away): let the browser retry.
        _ => Some(starting_page(host, server)),
    }
}

/// The page that reloads itself until `server` answers.
fn starting_page(host: &str, server: &str) -> Response<Body> {
    page_with(
        StatusCode::SERVICE_UNAVAILABLE,
        &format!("Starting {server}"),
        &format!(
            "{host} is served by {server}, which was asleep and is starting now. This \
             page reloads by itself."
        ),
        Some(2),
    )
}

/// What a request is forwarded to, for the error page.
#[derive(Debug, Clone, Copy)]
enum Target {
    /// A server or service Javal Env runs.
    Service,
    /// A port the user's own program should listen on.
    Port,
}

async fn handle(
    shared: &Shared,
    mut req: Request<Incoming>,
    peer: SocketAddr,
    secure: bool,
    closing: watch::Receiver<bool>,
) -> Response<Body> {
    let (Some(host), Some(host_value)) = (request_host(&req), host_header(&req)) else {
        return page(
            StatusCode::BAD_REQUEST,
            "No host name",
            "The request did not say which site it is for.",
        );
    };
    let routes = read(&shared.routes);
    let Some(backend) = routes.lookup(&host).cloned() else {
        return page(
            StatusCode::NOT_FOUND,
            "No such site",
            &format!("No site uses {host}. Add one with `jve site add`."),
        );
    };
    let rule = route_for(&backend.paths, req.uri().path()).cloned();
    let (port, target) = match (&rule, backend.ports) {
        (Some(r), _) => (r.port, Target::Port),
        (None, Some((http_port, https_port))) => (
            if secure { https_port } else { http_port },
            match backend.kind {
                Kind::App => Target::Port,
                Kind::Site | Kind::Web => Target::Service,
            },
        ),
        (None, None) => {
            let (title, what) = match backend.kind {
                Kind::Web => ("Service not running", "service"),
                _ => ("Web server not running", "web server"),
            };
            return page(
                StatusCode::SERVICE_UNAVAILABLE,
                title,
                &format!(
                    "{host} is served by the {what} {server}, which is not running. Start it \
                     with `jve start {server}`.",
                    server = backend.server
                ),
            );
        }
    };
    // With one port for both, that is the plain one.
    let tls = secure
        && rule.is_none()
        && backend.ports.is_some_and(|(http, https)| http != https)
        && backend.kind == Kind::Site
        && speaks_tls(&backend.server);
    // Requests to an on-demand service keep it awake; path rules go
    // elsewhere, so they do not.
    let on_demand = rule.is_none() && backend.demand != Demand::Always;
    let busy = on_demand.then(|| shared.track(&backend.server));
    if on_demand {
        let answer = match backend.demand {
            Demand::Asleep => wake(shared, &backend, &host).await,
            // Awake in the routes, but maybe not listening yet.
            _ => match read(&shared.waker).and_then(|w| w.pending(&backend.server)) {
                Some(progress) => wait_start(shared, progress, &backend, &host).await,
                None => None,
            },
        };
        if let Some(resp) = answer {
            return resp;
        }
    }
    let upgrade = is_upgrade(&req);
    let path = req
        .uri()
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_owned();
    let scheme = if tls { "https" } else { "http" };
    let Ok(uri) = format!("{scheme}://127.0.0.1:{port}{path}").parse::<Uri>() else {
        return page(
            StatusCode::BAD_REQUEST,
            "Bad address",
            "The request path is not valid.",
        );
    };
    let client_upgrade = upgrade.then(|| hyper::upgrade::on(&mut req));
    let (mut parts, body) = req.into_parts();
    strip_hop_by_hop(&mut parts.headers, upgrade);
    join_cookies(&mut parts.headers);
    parts.headers.insert(header::HOST, host_value.clone());
    set_forwarded(&mut parts.headers, peer, secure, &host_value);
    parts.uri = uri;
    // Backends speak HTTP/1.1 whatever the browser used.
    parts.version = Version::HTTP_11;
    let req = Request::from_parts(parts, body);
    let sent = if tls {
        shared.tls_client.request(req).await
    } else {
        shared.client.request(req).await
    };
    let resp = match sent {
        Ok(r) => r,
        Err(e) => {
            debug!(%host, port, error = %e, "front proxy backend failed");
            if on_demand
                && e.is_connect()
                && let Some(waker) = read(&shared.waker)
                && waker.just_woke(&backend.server).await
            {
                return starting_page(&host, &backend.server);
            }
            return match target {
                Target::Service => page(
                    StatusCode::BAD_GATEWAY,
                    "Server did not answer",
                    &format!(
                        "{host} is served by {server} on port {port}, which did not answer. \
                         See `jve logs {server}`.",
                        server = backend.server
                    ),
                ),
                Target::Port => page(
                    StatusCode::BAD_GATEWAY,
                    "Nothing answered",
                    &format!(
                        "{host}{path} goes to port {port} on 127.0.0.1, where nothing \
                         answered. Start your app there.",
                        path = rule.as_ref().map_or("", |r| r.path.as_str())
                    ),
                ),
            };
        }
    };
    if resp.status() == StatusCode::SWITCHING_PROTOCOLS
        && let Some(client_upgrade) = client_upgrade
    {
        return switch_protocols(resp, client_upgrade, closing, busy);
    }
    let (mut parts, body) = resp.into_parts();
    strip_hop_by_hop(&mut parts.headers, false);
    let body = match busy {
        // The request counts as open until the whole reply is sent.
        Some(busy) => body
            .map_frame(move |f| {
                let _open = &busy;
                f
            })
            .boxed(),
        None => body.boxed(),
    };
    Response::from_parts(parts, body)
}

/// Hand the browser the backend's `101`, then join the two upgraded
/// connections (WebSocket) until either side closes.
fn switch_protocols(
    mut resp: Response<Incoming>,
    client: hyper::upgrade::OnUpgrade,
    mut closing: watch::Receiver<bool>,
    busy: Option<Busy>,
) -> Response<Body> {
    let backend = hyper::upgrade::on(&mut resp);
    tokio::spawn(async move {
        // An open WebSocket keeps an on-demand service awake.
        let _open = busy;
        let relay = async {
            match tokio::try_join!(client, backend) {
                Ok((c, b)) => {
                    let (mut c, mut b) = (TokioIo::new(c), TokioIo::new(b));
                    if let Err(e) = tokio::io::copy_bidirectional(&mut c, &mut b).await {
                        debug!(error = %e, "upgraded connection ended");
                    }
                }
                Err(e) => debug!(error = %e, "upgrade failed"),
            }
        };
        // Stopping the proxy ends these too.
        tokio::select! {
            () = relay => {}
            _ = closing.wait_for(|c| *c) => {}
        }
    });
    let (parts, _) = resp.into_parts();
    Response::from_parts(
        parts,
        http_body_util::Empty::new()
            .map_err(|never| match never {})
            .boxed(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(uri: &str, host: Option<&str>) -> Request<()> {
        let mut b = Request::builder().uri(uri);
        if let Some(h) = host {
            b = b.header(header::HOST, h);
        }
        b.body(()).expect("request")
    }

    #[test]
    fn host_from_header_or_authority() {
        assert_eq!(
            request_host(&req("/", Some("Shop.Test:8080"))).as_deref(),
            Some("shop.test")
        );
        assert_eq!(
            request_host(&req("https://api.shop.test/x", None)).as_deref(),
            Some("api.shop.test")
        );
        assert_eq!(
            request_host(&req("/", Some("shop.test."))).as_deref(),
            Some("shop.test")
        );
        assert_eq!(request_host(&req("/", None)), None);
        assert_eq!(request_host(&req("/", Some("bad host"))), None);
    }

    #[test]
    fn routes_fall_back_for_unknown_names() {
        let nginx = Backend::server("nginx", Some((18080, 18443)));
        let mut r = Routes::default();
        r.hosts
            .insert("shop.test".into(), Backend::server("apache", None));
        assert_eq!(r.lookup("other.test"), None);
        r.fallback = Some(nginx.clone());
        assert_eq!(r.lookup("other.test"), Some(&nginx));
        assert_eq!(r.lookup("shop.test").map(|b| b.ports), Some(None));
        assert_eq!(r.list().len(), 1);
    }

    #[test]
    fn hop_by_hop_headers_go_and_upgrade_can_stay() {
        let mut h = HeaderMap::new();
        h.insert(
            header::CONNECTION,
            HeaderValue::from_static("keep-alive, X-Secret, Upgrade"),
        );
        h.insert("x-secret", HeaderValue::from_static("1"));
        h.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        h.insert(header::TE, HeaderValue::from_static("trailers"));
        h.insert(header::ACCEPT, HeaderValue::from_static("*/*"));
        let mut plain = h.clone();
        strip_hop_by_hop(&mut plain, false);
        assert_eq!(plain.len(), 1, "{plain:?}");
        assert!(plain.contains_key(header::ACCEPT));
        strip_hop_by_hop(&mut h, true);
        assert_eq!(h.get(header::CONNECTION).expect("conn"), "upgrade");
        assert_eq!(h.get(header::UPGRADE).expect("upgrade"), "websocket");
        assert!(!h.contains_key("x-secret") && !h.contains_key(header::TE));
    }

    #[test]
    fn split_cookies_are_joined() {
        let mut h = HeaderMap::new();
        h.append(header::COOKIE, HeaderValue::from_static("PHPSESSID=abc"));
        h.append(header::COOKIE, HeaderValue::from_static("XSRF=1"));
        join_cookies(&mut h);
        assert_eq!(h.get_all(header::COOKIE).iter().count(), 1);
        assert_eq!(
            h.get(header::COOKIE).expect("cookie"),
            "PHPSESSID=abc; XSRF=1"
        );
        let mut one = HeaderMap::new();
        one.insert(header::COOKIE, HeaderValue::from_static("a=1"));
        join_cookies(&mut one);
        assert_eq!(one.get(header::COOKIE).expect("cookie"), "a=1");
    }

    #[test]
    fn forwarded_headers_are_replaced_not_trusted() {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", HeaderValue::from_static("6.6.6.6"));
        h.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        h.insert("forwarded", HeaderValue::from_static("for=6.6.6.6"));
        let peer: SocketAddr = "127.0.0.1:5000".parse().expect("addr");
        set_forwarded(&mut h, peer, false, &HeaderValue::from_static("shop.test"));
        assert_eq!(h.get("x-forwarded-for").expect("for"), "127.0.0.1");
        assert_eq!(h.get("x-forwarded-proto").expect("proto"), "http");
        assert_eq!(h.get("x-forwarded-port").expect("port"), "80");
        assert_eq!(h.get("x-forwarded-host").expect("host"), "shop.test");
        assert!(!h.contains_key("forwarded"));
    }

    #[test]
    fn pages_escape_names() {
        let p = page(StatusCode::NOT_FOUND, "No such site", "<script>");
        assert_eq!(p.status(), StatusCode::NOT_FOUND);
    }
}
