//! On-demand services through the front proxy, on real sockets: a request
//! for a sleeping service wakes it, a slow start gets the page that reloads
//! itself, a failed start says why, and requests count as activity.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use javal_env_daemon::proxy::{Backend, Demand, FrontProxy, Kind, Routes, Wake, Waker};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

fn any_port() -> SocketAddr {
    "127.0.0.1:0".parse().expect("addr")
}

/// A port nothing listens on (yet).
async fn free_port() -> u16 {
    let l = TcpListener::bind(any_port()).await.expect("bind");
    l.local_addr().expect("addr").port()
}

/// Answer every request on `l` with `body`, after `delay`.
fn serve(l: TcpListener, body: &'static str, delay: Duration) {
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let mut seen = Vec::new();
                while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => seen.extend_from_slice(&buf[..n]),
                    }
                }
                tokio::time::sleep(delay).await;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(reply.as_bytes()).await;
            });
        }
    });
}

/// Starts a backend on `port` after `delay`, or fails, as told; counts
/// starts (requests that join a start under way are not starts).
#[derive(Debug)]
struct TestWaker {
    port: u16,
    delay: Duration,
    fail: Option<&'static str>,
    starts: AtomicUsize,
    just_woke: AtomicBool,
    current: Mutex<Option<watch::Receiver<Wake>>>,
}

impl Waker for TestWaker {
    fn just_woke<'a>(
        &'a self,
        _service: &'a str,
    ) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(std::future::ready(self.just_woke.load(Ordering::SeqCst)))
    }

    fn pending(&self, _service: &str) -> Option<watch::Receiver<Wake>> {
        self.current
            .lock()
            .expect("lock")
            .as_ref()
            .filter(|rx| *rx.borrow() == Wake::Starting)
            .cloned()
    }

    fn wake(&self, _service: &str) -> watch::Receiver<Wake> {
        let mut current = self.current.lock().expect("lock");
        if let Some(rx) = current.as_ref() {
            return rx.clone();
        }
        self.starts.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = watch::channel(Wake::Starting);
        match self.fail {
            Some(why) => {
                let _ = tx.send(Wake::Failed(why.into()));
            }
            None => {
                let (port, delay) = (self.port, self.delay);
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    let l = TcpListener::bind(("127.0.0.1", port)).await.expect("bind");
                    serve(l, "awake", Duration::ZERO);
                    let _ = tx.send(Wake::Ready);
                    // Keep the channel open like a real start would.
                    std::future::pending::<()>().await;
                });
            }
        }
        *current = Some(rx.clone());
        rx
    }
}

fn waker(port: u16, delay: Duration, fail: Option<&'static str>) -> Arc<TestWaker> {
    Arc::new(TestWaker {
        port,
        delay,
        fail,
        starts: AtomicUsize::new(0),
        just_woke: AtomicBool::new(false),
        current: Mutex::new(None),
    })
}

fn sleeping(port: u16) -> Routes {
    let mut r = Routes::default();
    let b = Backend {
        kind: Kind::Web,
        server: "mailpit".into(),
        ports: None,
        paths: Vec::new(),
        demand: Demand::Always,
    }
    .on_demand((port, port));
    assert_eq!(b.demand, Demand::Asleep);
    r.hosts.insert("mail.test".into(), b);
    r
}

async fn fetch(addr: SocketAddr, host: &str) -> (String, String) {
    let mut s = TcpStream::connect(addr).await.expect("connect");
    let req = format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.expect("write");
    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut out))
        .await
        .expect("in time")
        .expect("read");
    let text = String::from_utf8_lossy(&out).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    (head.to_owned(), body.to_owned())
}

#[tokio::test]
async fn first_request_wakes_a_sleeping_service() {
    let port = free_port().await;
    let w = waker(port, Duration::from_millis(300), None);
    let proxy = FrontProxy::default();
    proxy.set_waker(w.clone());
    proxy.set_routes(sleeping(port));
    let l = proxy.start(any_port(), any_port()).await.expect("start");

    let (head, body) = fetch(l.http, "mail.test").await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body, "awake");
    assert_eq!(w.starts.load(Ordering::SeqCst), 1, "started once");
    // The request counted as activity.
    let idle = proxy.idle_for("mailpit").expect("tracked");
    assert!(idle < Duration::from_secs(5), "{idle:?}");
    proxy.stop().await;
}

#[tokio::test]
async fn requests_during_a_start_share_it() {
    let port = free_port().await;
    let w = waker(port, Duration::from_millis(300), None);
    let proxy = FrontProxy::default();
    proxy.set_waker(w.clone());
    proxy.set_routes(sleeping(port));
    let addr = proxy
        .start(any_port(), any_port())
        .await
        .expect("start")
        .http;
    let a = tokio::spawn(async move { fetch(addr, "mail.test").await });
    let b = tokio::spawn(async move { fetch(addr, "mail.test").await });
    for r in [a, b] {
        let (head, body) = r.await.expect("join");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert_eq!(body, "awake");
    }
    assert_eq!(w.starts.load(Ordering::SeqCst), 1);
    proxy.stop().await;
}

#[tokio::test]
async fn slow_start_gets_a_page_that_reloads() {
    let port = free_port().await;
    let w = waker(port, Duration::from_secs(60), None);
    let proxy = FrontProxy::default();
    proxy.set_waker(w);
    proxy.set_wake_wait(Duration::from_millis(300));
    proxy.set_routes(sleeping(port));
    let l = proxy.start(any_port(), any_port()).await.expect("start");

    let (head, body) = fetch(l.http, "mail.test").await;
    assert!(head.starts_with("HTTP/1.1 503"), "{head}");
    assert!(
        head.to_ascii_lowercase().contains("retry-after: 2"),
        "{head}"
    );
    assert!(body.contains("http-equiv=\"refresh\""), "{body}");
    assert!(body.contains("Starting mailpit"), "{body}");
    proxy.stop().await;
}

/// The start is over, but the service does not listen yet.
#[tokio::test]
async fn a_just_woken_service_that_does_not_answer_gets_the_same_page() {
    let port = free_port().await;
    let w = waker(port, Duration::ZERO, None);
    let proxy = FrontProxy::default();
    proxy.set_waker(w.clone());
    let mut r = sleeping(port);
    for b in r.hosts.values_mut() {
        b.demand = Demand::Awake;
    }
    proxy.set_routes(r);
    let l = proxy.start(any_port(), any_port()).await.expect("start");

    w.just_woke.store(true, Ordering::SeqCst);
    let (head, body) = fetch(l.http, "mail.test").await;
    assert!(head.starts_with("HTTP/1.1 503"), "{head}");
    assert!(body.contains("http-equiv=\"refresh\""), "{body}");
    // Later that is an error, not a slow start.
    w.just_woke.store(false, Ordering::SeqCst);
    let (head, body) = fetch(l.http, "mail.test").await;
    assert!(head.starts_with("HTTP/1.1 502"), "{head}");
    assert!(!body.contains("http-equiv=\"refresh\""), "{body}");
    proxy.stop().await;
}

#[tokio::test]
async fn failed_start_says_why() {
    let port = free_port().await;
    let proxy = FrontProxy::default();
    proxy.set_waker(waker(port, Duration::ZERO, Some("port 8025 is in use")));
    proxy.set_routes(sleeping(port));
    let l = proxy.start(any_port(), any_port()).await.expect("start");

    let (head, body) = fetch(l.http, "mail.test").await;
    assert!(head.starts_with("HTTP/1.1 503"), "{head}");
    assert!(!head.to_ascii_lowercase().contains("retry-after"), "{head}");
    assert!(
        body.contains("did not start: port 8025 is in use"),
        "{body}"
    );
    assert!(body.contains("jve logs mailpit"), "{body}");
    proxy.stop().await;
}

#[tokio::test]
async fn open_requests_keep_a_service_busy() {
    let l = TcpListener::bind(any_port()).await.expect("bind");
    let port = l.local_addr().expect("addr").port();
    serve(l, "slow", Duration::from_millis(600));
    let proxy = FrontProxy::default();
    let mut r = Routes::default();
    r.hosts.insert(
        "shop.test".into(),
        Backend::server("nginx", Some((port, port))).on_demand((port, port)),
    );
    r.hosts.insert(
        "other.test".into(),
        Backend::server("apache", Some((port, port))),
    );
    proxy.set_routes(r);
    // Awake services count from when they woke; others are not tracked.
    assert!(proxy.idle_for("nginx").expect("tracked") < Duration::from_secs(1));
    assert_eq!(proxy.idle_for("apache"), None);
    let addr = proxy
        .start(any_port(), any_port())
        .await
        .expect("start")
        .http;

    let slow = tokio::spawn(async move { fetch(addr, "shop.test").await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(proxy.idle_for("nginx"), Some(Duration::ZERO), "in flight");
    let (head, body) = slow.await.expect("join");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body, "slow");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let idle = proxy.idle_for("nginx").expect("tracked");
    assert!(
        idle >= Duration::from_millis(150) && idle < Duration::from_secs(2),
        "{idle:?}"
    );
    // Asleep again (stopped): forgotten.
    proxy.set_routes(sleeping(port));
    assert_eq!(proxy.idle_for("nginx"), None);
    proxy.stop().await;
}

#[tokio::test]
async fn awake_but_still_starting_waits_too() {
    // The daemon marks a service awake before it listens; requests then
    // wait for the start under way instead of failing.
    let port = free_port().await;
    let w = waker(port, Duration::from_millis(400), None);
    let _ = w.wake("nginx");
    let proxy = FrontProxy::default();
    proxy.set_waker(w);
    let mut r = Routes::default();
    r.hosts.insert(
        "shop.test".into(),
        Backend::server("nginx", Some((port, port))).on_demand((port, port)),
    );
    proxy.set_routes(r);
    let addr = proxy
        .start(any_port(), any_port())
        .await
        .expect("start")
        .http;
    let (head, body) = fetch(addr, "shop.test").await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body, "awake");
    proxy.stop().await;
}

#[tokio::test]
async fn waking_up_restarts_the_idle_clock() {
    let port = free_port().await;
    let proxy = FrontProxy::default();
    proxy.set_waker(waker(port, Duration::ZERO, Some("broken")));
    proxy.set_routes(sleeping(port));
    let addr = proxy
        .start(any_port(), any_port())
        .await
        .expect("start")
        .http;
    // A failed wake leaves an entry behind.
    let (head, _) = fetch(addr, "mail.test").await;
    assert!(head.starts_with("HTTP/1.1 503"), "{head}");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(proxy.idle_for("mailpit").expect("left") >= Duration::from_millis(300));
    // Started by hand later: its idle time starts now.
    let mut r = Routes::default();
    r.hosts.insert(
        "mail.test".into(),
        Backend {
            kind: Kind::Web,
            server: "mailpit".into(),
            ports: Some((port, port)),
            paths: Vec::new(),
            demand: Demand::Always,
        }
        .on_demand((port, port)),
    );
    proxy.set_routes(r);
    assert!(proxy.idle_for("mailpit").expect("awake") < Duration::from_millis(200));
    proxy.stop().await;
}
