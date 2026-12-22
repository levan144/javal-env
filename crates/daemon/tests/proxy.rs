//! Front proxy end to end: real sockets on ephemeral ports, a tiny backend
//! that echoes what it received, plain HTTP, TLS by SNI and an upgrade.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use javal_env_core::site::PathRoute;
use javal_env_daemon::proxy::{Backend, Demand, FrontProxy, Kind, Routes, tls_config};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

fn any_port() -> SocketAddr {
    "127.0.0.1:0".parse().expect("addr")
}

/// A backend that answers every request with the request head it got, and
/// answers `Upgrade: echo` with 101 and then echoes bytes.
async fn echo_backend() -> u16 {
    let l = TcpListener::bind(any_port()).await.expect("bind");
    let port = l.local_addr().expect("addr").port();
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            tokio::spawn(echo(s));
        }
    });
    port
}

/// The same, but it speaks TLS.
async fn echo_backend_tls(config: Arc<rustls::ServerConfig>) -> u16 {
    let l = TcpListener::bind(any_port()).await.expect("bind");
    let port = l.local_addr().expect("addr").port();
    let acceptor = tokio_rustls::TlsAcceptor::from(config);
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                if let Ok(s) = acceptor.accept(s).await {
                    echo(s).await;
                }
            });
        }
    });
    port
}

async fn echo<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(s: S) {
    let mut r = BufReader::new(s);
    loop {
        let mut head = String::new();
        loop {
            let mut line = String::new();
            if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                return;
            }
            if line == "\r\n" {
                break;
            }
            head.push_str(&line);
        }
        if head.to_ascii_lowercase().contains("upgrade: echo") {
            let _ = r
                .get_mut()
                .write_all(
                    b"HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\nUpgrade: echo\r\n\r\n",
                )
                .await;
            let mut buf = [0u8; 64];
            while let Ok(n) = r.read(&mut buf).await {
                if n == 0
                    || r.get_mut().write_all(&buf[..n]).await.is_err()
                    || r.get_mut().flush().await.is_err()
                {
                    return;
                }
            }
            return;
        }
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{head}",
            head.len()
        );
        let s = r.get_mut();
        if s.write_all(reply.as_bytes()).await.is_err() || s.flush().await.is_err() {
            return;
        }
    }
}

/// Send one HTTP/1.1 request; returns status line and body.
async fn get<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    s: &mut S,
    host: &str,
    extra: &str,
) -> (String, String) {
    get_path(s, host, "/a/b?c=1", extra).await
}

async fn get_path<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    s: &mut S,
    host: &str,
    path: &str,
    extra: &str,
) -> (String, String) {
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{extra}Connection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.expect("write");
    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut out))
        .await
        .expect("in time")
        .expect("read");
    let text = String::from_utf8_lossy(&out).into_owned();
    let status = text.lines().next().unwrap_or("").to_owned();
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    (status, body)
}

fn routes(port: u16) -> Routes {
    let mut r = Routes::default();
    r.hosts.insert(
        "shop.test".into(),
        Backend::server("nginx", Some((port, port))),
    );
    r.hosts
        .insert("legacy.test".into(), Backend::server("apache", None));
    r
}

#[tokio::test]
async fn forwards_by_host_and_sets_forwarded_headers() {
    let backend = echo_backend().await;
    let proxy = FrontProxy::default();
    proxy.set_routes(routes(backend));
    let l = proxy.start(any_port(), any_port()).await.expect("start");
    let again = proxy.start(any_port(), any_port()).await.expect("again");
    assert_eq!(again, l, "a second start changes nothing");

    let mut s = TcpStream::connect(l.http).await.expect("connect");
    let (status, body) = get(
        &mut s,
        "Shop.test",
        "X-Forwarded-For: 6.6.6.6\r\nX-Forwarded-Proto: https\r\n",
    )
    .await;
    assert!(status.contains("200"), "{status}");
    let lower = body.to_ascii_lowercase();
    assert!(body.starts_with("GET /a/b?c=1 HTTP/1.1"), "{body}");
    assert!(lower.contains("host: shop.test"), "{body}");
    assert!(lower.contains("x-forwarded-for: 127.0.0.1"), "{body}");
    assert!(
        !lower.contains("6.6.6.6"),
        "made-up header replaced: {body}"
    );
    assert!(lower.contains("x-forwarded-proto: http\r\n"), "{body}");

    // A site whose server is down: 503 with a hint, not a hang.
    let mut s = TcpStream::connect(l.http).await.expect("connect");
    let (status, body) = get(&mut s, "legacy.test", "").await;
    assert!(status.contains("503"), "{status}");
    assert!(body.contains("jve start apache"), "{body}");

    // Unknown name with no fallback: 404.
    let mut s = TcpStream::connect(l.http).await.expect("connect");
    let (status, _) = get(&mut s, "nope.test", "").await;
    assert!(status.contains("404"), "{status}");

    // A backend that is not there: 502.
    let dead = TcpListener::bind(any_port()).await.expect("bind");
    let dead_port = dead.local_addr().expect("addr").port();
    drop(dead);
    proxy.set_routes(routes(dead_port));
    let mut s = TcpStream::connect(l.http).await.expect("connect");
    let (status, body) = get(&mut s, "shop.test", "").await;
    assert!(status.contains("502"), "{status}");
    assert!(body.contains("jve logs nginx"), "{body}");

    // Stop frees the port.
    proxy.stop().await;
    assert!(proxy.listening().await.is_none());
    TcpListener::bind(l.http).await.expect("port free again");
}

#[tokio::test]
async fn taken_http_port_is_an_error_and_taken_https_port_is_not() {
    let busy = TcpListener::bind(any_port()).await.expect("bind");
    let taken = busy.local_addr().expect("addr");
    let proxy = FrontProxy::default();
    let err = proxy.start(taken, any_port()).await.expect_err("taken");
    assert!(err.to_string().contains("in use"), "{err}");
    let l = proxy
        .start(any_port(), taken)
        .await
        .expect("https optional");
    assert!(l.https.is_none());
    // Once the other program lets go, the next start takes HTTPS too.
    drop(busy);
    let again = proxy.start(any_port(), taken).await.expect("again");
    assert_eq!(again.http, l.http);
    assert_eq!(again.https, Some(taken));
}

#[tokio::test]
async fn upgrades_pass_through() {
    let backend = echo_backend().await;
    let proxy = FrontProxy::default();
    proxy.set_routes(routes(backend));
    let l = proxy.start(any_port(), any_port()).await.expect("start");
    let mut s = TcpStream::connect(l.http).await.expect("connect");
    s.write_all(
        b"GET /ws HTTP/1.1\r\nHost: shop.test\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n",
    )
    .await
    .expect("write");
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        tokio::time::timeout(Duration::from_secs(5), s.read_exact(&mut byte))
            .await
            .expect("in time")
            .expect("read");
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head);
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    s.write_all(b"ping").await.expect("write");
    let mut buf = [0u8; 4];
    tokio::time::timeout(Duration::from_secs(5), s.read_exact(&mut buf))
        .await
        .expect("in time")
        .expect("echo");
    assert_eq!(&buf, b"ping");
    // Stopping the proxy closes upgraded connections as well.
    proxy.stop().await;
    let mut rest = Vec::new();
    let n = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut rest))
        .await
        .expect("closed in time")
        .unwrap_or(0);
    assert_eq!(n, 0);
}

#[tokio::test]
async fn tls_picks_the_site_certificate_by_name() {
    let dir = tempfile::tempdir().expect("tmp");
    let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("params");
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca_key = rcgen::KeyPair::generate().expect("key");
    let ca = ca_params.self_signed(&ca_key).expect("ca");
    let issuer = rcgen::Issuer::new(ca_params, ca_key);
    let mut files = Vec::new();
    for name in ["localhost", "shop.test"] {
        let key = rcgen::KeyPair::generate().expect("key");
        let cert = rcgen::CertificateParams::new(vec![name.to_owned()])
            .expect("params")
            .signed_by(&key, &issuer)
            .expect("sign");
        let crt = dir.path().join(format!("{name}.crt"));
        let k = dir.path().join(format!("{name}.key"));
        std::fs::write(&crt, cert.pem()).expect("crt");
        std::fs::write(&k, key.serialize_pem()).expect("key");
        files.push((crt, k));
    }
    let config = tls_config(
        (&files[0].0, &files[0].1),
        &[(
            "shop.test".into(),
            files[1].0.as_path(),
            files[1].1.as_path(),
        )],
    )
    .expect("tls");

    let backend = echo_backend().await;
    let proxy = FrontProxy::default();
    // Apache's second port speaks TLS, for its rewrite rules; the
    // certificate there is not checked against the site's name.
    let secure = echo_backend_tls(config.clone()).await;
    let mut both = routes(backend);
    both.hosts.insert(
        "legacy.test".into(),
        Backend::server("apache", Some((backend, secure))),
    );
    proxy.set_routes(both);
    proxy.set_tls(Some(config));
    assert!(proxy.has_tls());
    let l = proxy.start(any_port(), any_port()).await.expect("start");
    let https = l.https.expect("https");

    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca.der().clone()).expect("root");
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let client = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client));

    // The site's own certificate verifies for its name.
    let tcp = TcpStream::connect(https).await.expect("connect");
    let name = ServerName::try_from("shop.test").expect("name");
    let mut tls = connector.connect(name, tcp).await.expect("handshake");
    let (status, body) = get(&mut tls, "shop.test", "").await;
    assert!(status.contains("200"), "{status}");
    assert!(
        body.to_ascii_lowercase()
            .contains("x-forwarded-proto: https"),
        "{body}"
    );

    for extra in ["", "Connection: upgrade\r\nUpgrade: echo\r\n"] {
        let tcp = TcpStream::connect(https).await.expect("connect");
        let name = ServerName::try_from("shop.test").expect("name");
        let mut tls = connector.connect(name, tcp).await.expect("handshake");
        if extra.is_empty() {
            let (status, body) = get(&mut tls, "legacy.test", "").await;
            assert!(status.contains("200"), "{status}");
            assert!(body.to_ascii_lowercase().contains("host: legacy.test"));
        } else {
            let req = format!("GET / HTTP/1.1\r\nHost: legacy.test\r\n{extra}\r\nping");
            tls.write_all(req.as_bytes()).await.expect("write");
            let mut seen = String::new();
            while !seen.ends_with("ping") {
                let mut buf = [0u8; 256];
                let n = tls.read(&mut buf).await.expect("read");
                assert!(n > 0, "{seen}");
                seen.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
            assert!(seen.starts_with("HTTP/1.1 101"), "{seen}");
        }
    }
    let mut s = TcpStream::connect(l.http).await.expect("connect");
    let (status, _) = get(&mut s, "legacy.test", "").await;
    assert!(status.contains("200"), "{status}");

    // An Apache that started without certificates has only the plain port.
    let mut one = routes(backend);
    one.hosts.insert(
        "legacy.test".into(),
        Backend::server("apache", Some((backend, backend))),
    );
    proxy.set_routes(one);
    let tcp = TcpStream::connect(https).await.expect("connect");
    let name = ServerName::try_from("shop.test").expect("name");
    let mut tls = connector.connect(name, tcp).await.expect("handshake");
    let (status, _) = get(&mut tls, "legacy.test", "").await;
    assert!(status.contains("200"), "{status}");

    // Unknown names get the localhost certificate, which does not cover them.
    let tcp = TcpStream::connect(https).await.expect("connect");
    let name = ServerName::try_from("other.test").expect("name");
    assert!(connector.connect(name, tcp).await.is_err());

    // Without certificates the handshake is refused, HTTP keeps working.
    proxy.set_tls(None);
    let tcp = TcpStream::connect(https).await.expect("connect");
    let name = ServerName::try_from("shop.test").expect("name");
    assert!(connector.connect(name, tcp).await.is_err());
}

#[test]
fn plan_routes_every_site_and_loads_certificates() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = javal_env_core::paths::Paths::under(tmp.path());
    for (name, server) in [("shop", None), ("legacy", Some("apache"))] {
        javal_env_daemon::sites::add(
            &paths,
            javal_env_core::rpc::SiteAddParams {
                name: name.into(),
                root: tmp.path().display().to_string(),
                domain: None,
                php: None,
                server: server.map(Into::into),
                ..Default::default()
            },
        )
        .expect("site");
    }
    let plan = javal_env_daemon::proxy::plan(&paths, &[("nginx".into(), (18080, 18443))], &[], &[])
        .expect("plan");
    assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    assert!(plan.tls.is_some(), "certificates from the local CA");
    let shop = &plan.routes.hosts["shop.test"];
    assert_eq!(
        (shop.server.as_str(), shop.ports),
        ("nginx", Some((18080, 18443)))
    );
    let legacy = &plan.routes.hosts["legacy.test"];
    assert_eq!((legacy.server.as_str(), legacy.ports), ("apache", None));
    assert_eq!(
        plan.routes.fallback.as_ref().and_then(|b| b.ports),
        Some((18080, 18443))
    );
}

#[tokio::test]
async fn status_and_setting_through_rpc() {
    use javal_env_core::rpc::{ProxyStatus, Request, Settings, method};
    use javal_env_daemon::{State, dispatch};
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = javal_env_core::paths::Paths::under(tmp.path());
    let state = State::new("test".into(), paths, None);
    let call = |m: &'static str, p: serde_json::Value| {
        let state = state.clone();
        async move {
            dispatch(Request::new(1, m, p), &state)
                .await
                .result
                .expect("result")
        }
    };
    let st: ProxyStatus =
        serde_json::from_value(call(method::PROXY_STATUS, serde_json::Value::Null).await)
            .expect("status");
    assert!(st.enabled && !st.running && st.routes.is_empty());
    let s: Settings = serde_json::from_value(
        call(
            method::SETTINGS_SET,
            serde_json::json!({"front_proxy": false}),
        )
        .await,
    )
    .expect("settings");
    assert!(!s.front_proxy);
    let st: ProxyStatus =
        serde_json::from_value(call(method::PROXY_STATUS, serde_json::Value::Null).await)
            .expect("status");
    assert!(!st.enabled);
}

#[tokio::test]
async fn path_rules_app_sites_and_web_pages() {
    let live = echo_backend().await;
    let dead = {
        let l = TcpListener::bind(any_port()).await.expect("bind");
        l.local_addr().expect("addr").port()
    };
    let mut r = Routes::default();
    // A PHP site whose server is down, with a WebSocket server beside it.
    let mut shop = Backend::server("nginx", None);
    shop.paths = vec![PathRoute {
        path: "/socket".into(),
        port: live,
    }];
    r.hosts.insert("shop.test".into(), shop);
    r.hosts.insert(
        "api.test".into(),
        Backend {
            kind: Kind::App,
            server: "app".into(),
            ports: Some((dead, dead)),
            paths: Vec::new(),
            demand: Demand::Always,
        },
    );
    r.hosts.insert(
        "ui.test".into(),
        Backend {
            kind: Kind::App,
            server: "app".into(),
            ports: Some((live, live)),
            paths: Vec::new(),
            demand: Demand::Always,
        },
    );
    r.hosts.insert(
        "mailpit.test".into(),
        Backend {
            kind: Kind::Web,
            server: "mailpit".into(),
            ports: None,
            paths: Vec::new(),
            demand: Demand::Always,
        },
    );
    let listed = r.list();
    let shop_route = listed
        .iter()
        .find(|x| x.domain == "shop.test")
        .expect("shop");
    assert_eq!(
        (shop_route.kind.as_str(), shop_route.paths.len()),
        ("site", 1)
    );
    let proxy = FrontProxy::default();
    proxy.set_routes(r);
    let l = proxy.start(any_port(), any_port()).await.expect("start");
    let fetch = |host: &'static str, path: &'static str| async move {
        let mut s = TcpStream::connect(l.http).await.expect("connect");
        get_path(&mut s, host, path, "").await
    };

    let (status, body) = fetch("shop.test", "/socket/x?y=1").await;
    assert!(status.contains("200"), "{status}");
    assert!(
        body.starts_with("GET /socket/x?y=1 HTTP/1.1"),
        "path kept: {body}"
    );
    assert!(
        body.to_ascii_lowercase().contains("host: shop.test"),
        "{body}"
    );
    let (status, body) = fetch("shop.test", "/sockets").await;
    assert!(status.contains("503"), "not under the rule: {status}");
    assert!(body.contains("jve start nginx"), "{body}");

    let (status, body) = fetch("ui.test", "/").await;
    assert!(status.contains("200"), "{status}");
    assert!(body.starts_with("GET / HTTP/1.1"), "{body}");
    let (status, body) = fetch("api.test", "/").await;
    assert!(status.contains("502"), "{status}");
    assert!(body.contains(&format!("port {dead}")), "{body}");
    assert!(body.contains("Start your app"), "{body}");

    let (status, body) = fetch("mailpit.test", "/").await;
    assert!(status.contains("503"), "{status}");
    assert!(body.contains("service mailpit"), "{body}");
    assert!(body.contains("jve start mailpit"), "{body}");
    proxy.stop().await;
}

#[test]
fn plan_includes_app_sites_rules_and_web_pages() {
    let tmp = tempfile::tempdir().expect("tmp");
    let paths = javal_env_core::paths::Paths::under(tmp.path());
    javal_env_daemon::sites::add(
        &paths,
        javal_env_core::rpc::SiteAddParams {
            name: "api".into(),
            proxy: Some(3000),
            ..Default::default()
        },
    )
    .expect("app site");
    javal_env_daemon::sites::add(
        &paths,
        javal_env_core::rpc::SiteAddParams {
            name: "shop".into(),
            root: tmp.path().display().to_string(),
            routes: Some(vec![PathRoute {
                path: "/socket".into(),
                port: 6001,
            }]),
            ..Default::default()
        },
    )
    .expect("site");
    // A plugin with a web page, turned on.
    let dir = javal_env_core::plugin::plugin_dir(&paths, "com.example.inbox");
    std::fs::create_dir_all(&dir).expect("dir");
    std::fs::write(
        dir.join("plugin.toml"),
        "api = 1\nid = \"com.example.inbox\"\nname = \"Inbox\"\nversion = \"1.0.0\"\n\
         tool = \"inbox\"\ncategory = \"mail\"\n[[services]]\nname = \"inbox\"\n\
         binary = \"inbox\"\nports = [8025]\n[[web]]\nport = 8025\n",
    )
    .expect("plugin");
    std::fs::write(
        paths.config_file(),
        "[modules]\nenabled = [\"com.example.inbox\"]\n",
    )
    .expect("config");

    let plan =
        javal_env_daemon::proxy::plan(&paths, &[], &["inbox".to_owned()], &[]).expect("plan");
    assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    let api = &plan.routes.hosts["api.test"];
    assert_eq!((api.kind, api.ports), (Kind::App, Some((3000, 3000))));
    let shop = &plan.routes.hosts["shop.test"];
    assert_eq!((shop.kind, shop.ports), (Kind::Site, None));
    assert_eq!(shop.paths[0].port, 6001);
    let inbox = &plan.routes.hosts["inbox.test"];
    assert_eq!((inbox.kind, inbox.ports), (Kind::Web, Some((8025, 8025))));
    assert!(plan.routes.fallback.is_none());
    // Every name has a certificate, the page's under its own key.
    let (crt, _) = javal_env_daemon::tls::cert_files(&paths, "_web-inbox.test");
    assert!(crt.is_file(), "{}", crt.display());
    let stopped = javal_env_daemon::proxy::plan(&paths, &[], &[], &[]).expect("plan");
    assert_eq!(stopped.routes.hosts["inbox.test"].ports, None);

    // On demand: asleep on the ports they will use, awake once running.
    let ondemand = ["inbox".to_owned(), "nginx".to_owned()];
    let asleep = javal_env_daemon::proxy::plan(&paths, &[], &[], &ondemand).expect("plan");
    let inbox = &asleep.routes.hosts["inbox.test"];
    assert_eq!(
        (inbox.ports, inbox.demand),
        (Some((8025, 8025)), Demand::Asleep)
    );
    let shop = &asleep.routes.hosts["shop.test"];
    assert_eq!(
        (shop.ports, shop.demand),
        (
            Some(javal_env_core::site::backend_ports("nginx")),
            Demand::Asleep
        )
    );
    assert_eq!(asleep.routes.hosts["api.test"].demand, Demand::Always);
    assert!(
        asleep
            .routes
            .list()
            .iter()
            .any(|r| r.domain == "shop.test" && r.sleeping)
    );
    let awake = javal_env_daemon::proxy::plan(
        &paths,
        &[("nginx".to_owned(), (18080, 18443))],
        &["inbox".to_owned()],
        &ondemand,
    )
    .expect("plan");
    assert_eq!(awake.routes.hosts["inbox.test"].demand, Demand::Awake);
    assert_eq!(awake.routes.hosts["shop.test"].demand, Demand::Awake);
    assert!(awake.routes.list().iter().all(|r| !r.sleeping));
}
