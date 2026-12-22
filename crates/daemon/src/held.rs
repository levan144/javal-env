//! Ports of sleeping on-demand services. While such a service sleeps the
//! daemon listens on its ports; the first connection wakes the service and
//! is then passed on to it. The ports are let go just before the service
//! starts, so it listens on them itself and later connections never touch
//! the daemon.

use std::collections::HashMap;
use std::io;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::conns::{Seen, Table};
use crate::proxy::{Wake, Waker};

/// How long a waking connection waits for a service that runs but does not
/// listen yet (Elasticsearch takes a while).
const LISTEN_WAIT: Duration = Duration::from_secs(60);

/// More connections than a listener's queue holds.
const MAX_QUEUE: usize = 4096;

fn lock<T>(m: &StdMutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What to do with connections the system accepted but nobody took yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ctl {
    Hold,
    /// The service starts: pass them on to it.
    Start,
    /// The service is no longer on demand: close them.
    Drop,
}

/// The listeners of one sleeping service.
#[derive(Debug)]
struct Held {
    ports: Vec<u16>,
    ctl: watch::Sender<Ctl>,
    tasks: JoinSet<()>,
}

impl Held {
    /// Close the listeners; returns once the ports are free.
    async fn end(mut self, how: Ctl) {
        let _ = self.ctl.send(how);
        while self.tasks.join_next().await.is_some() {}
    }
}

/// When an awake service was last seen in use.
#[derive(Debug)]
struct Use {
    ports: Vec<u16>,
    /// Its data folder, where its Unix sockets are.
    dir: PathBuf,
    last: Instant,
    seen: Seen,
}

#[derive(Debug, Default)]
struct Shared {
    /// Services whose ports are held now, readable without waiting.
    names: StdMutex<HashMap<String, Vec<u16>>>,
    /// Why the ports of a sleeping service could not be held.
    problems: StdMutex<HashMap<String, String>>,
    uses: StdMutex<HashMap<String, Use>>,
}

/// Listens for sleeping services and tracks when awake ones were used.
#[derive(Debug)]
pub struct HeldPorts {
    /// `None` once closed for good (the daemon is stopping).
    held: Mutex<Option<HashMap<String, Held>>>,
    shared: Arc<Shared>,
    waker: Arc<dyn Waker>,
}

impl HeldPorts {
    pub fn new(waker: Arc<dyn Waker>) -> Self {
        Self {
            held: Mutex::new(Some(HashMap::new())),
            shared: Arc::default(),
            waker,
        }
    }

    /// Hold exactly the ports of `sleeping` services and track the `awake`
    /// ones. Returns the services whose ports were taken or could newly not
    /// be, and a line for each that cannot be held.
    pub async fn sync(
        &self,
        sleeping: Vec<(String, Vec<u16>)>,
        awake: Vec<(String, Vec<u16>, PathBuf)>,
    ) -> (Vec<String>, Vec<String>) {
        {
            let mut uses = lock(&self.shared.uses);
            uses.retain(|n, u| awake.iter().any(|(a, p, _)| a == n && *p == u.ports));
            for (name, ports, dir) in awake {
                // It counts as used from the moment it woke.
                uses.entry(name).or_insert_with(|| Use {
                    ports,
                    dir,
                    last: Instant::now(),
                    seen: Seen::default(),
                });
            }
        }
        let mut guard = self.held.lock().await;
        let Some(held) = guard.as_mut() else {
            return (Vec::new(), Vec::new());
        };
        let stale: Vec<String> = held
            .iter()
            .filter(|(n, h)| !sleeping.iter().any(|(s, p)| s == *n && *p == h.ports))
            .map(|(n, _)| n.clone())
            .collect();
        for name in stale {
            self.end(held, &name, Ctl::Drop).await;
        }
        let mut changed = Vec::new();
        let mut problems = HashMap::new();
        for (name, ports) in sleeping {
            if held.contains_key(&name) {
                continue;
            }
            match self.hold(&name, &ports).await {
                Ok(h) => {
                    debug!(service = %name, ?ports, "holding the ports of a sleeping service");
                    changed.push(name.clone());
                    held.insert(name, h);
                }
                Err(why) => {
                    if self.problem(&name).as_ref() != Some(&why) {
                        changed.push(name.clone());
                    }
                    problems.insert(name, why);
                }
            }
        }
        let lines = problems
            .iter()
            .map(|(name, why)| format!("a connection cannot wake {name}: {why}"))
            .collect();
        *lock(&self.shared.problems) = problems;
        (changed, lines)
    }

    /// Listen on all of `ports`, or on none.
    async fn hold(&self, name: &str, ports: &[u16]) -> Result<Held, String> {
        let mut listeners = Vec::new();
        for port in ports {
            let l = TcpListener::bind((Ipv4Addr::LOCALHOST, *port))
                .await
                .map_err(|e| match e.kind() {
                    io::ErrorKind::AddrInUse => match self.holder_of(*port) {
                        Some(other) => format!("port {port} is kept for {other}, which sleeps"),
                        None => format!("port {port} is in use by another program"),
                    },
                    _ => format!("port {port}: {e}"),
                })?;
            listeners.push((*port, l));
        }
        let (ctl, rx) = watch::channel(Ctl::Hold);
        // Known before the first connection can be taken.
        lock(&self.shared.names).insert(name.to_owned(), ports.to_vec());
        let mut tasks = JoinSet::new();
        for (port, l) in listeners {
            let relay = Relay {
                service: name.to_owned(),
                port,
                shared: self.shared.clone(),
                waker: self.waker.clone(),
            };
            tasks.spawn(accept(l, rx.clone(), relay));
        }
        Ok(Held {
            ports: ports.to_vec(),
            ctl,
            tasks,
        })
    }

    async fn end(&self, held: &mut HashMap<String, Held>, name: &str, how: Ctl) {
        if let Some(h) = held.remove(name) {
            h.end(how).await;
            lock(&self.shared.names).remove(name);
        }
    }

    /// Let go of the ports of `name`, which is about to start. Connections
    /// that already came in are passed on to it.
    pub async fn release(&self, name: &str) {
        if let Some(held) = self.held.lock().await.as_mut() {
            self.end(held, name, Ctl::Start).await;
        }
    }

    /// Let go of everything and hold nothing from now on (daemon shutdown).
    pub async fn close(&self) {
        if let Some(held) = self.held.lock().await.take() {
            for h in held.into_values() {
                h.end(Ctl::Drop).await;
            }
        }
        lock(&self.shared.names).clear();
        lock(&self.shared.problems).clear();
    }

    /// Whether the ports of `name` are held now.
    pub fn holds(&self, name: &str) -> bool {
        lock(&self.shared.names).contains_key(name)
    }

    /// The sleeping service that `port` is held for.
    pub fn holder_of(&self, port: u16) -> Option<String> {
        lock(&self.shared.names)
            .iter()
            .find(|(_, ports)| ports.contains(&port))
            .map(|(n, _)| n.clone())
    }

    /// Why no connection can wake `name`, although it is on demand.
    pub fn problem(&self, name: &str) -> Option<String> {
        lock(&self.shared.problems).get(name).cloned()
    }

    /// Whether ports of a sleeping service could not be held.
    pub fn has_problems(&self) -> bool {
        !lock(&self.shared.problems).is_empty()
    }

    /// Awake services tracked now.
    pub fn tracked(&self) -> Vec<String> {
        lock(&self.shared.uses).keys().cloned().collect()
    }

    /// Note which awake services `table` shows in use.
    pub fn look(&self, table: &Table) {
        for u in lock(&self.shared.uses).values_mut() {
            if u.seen.used(&table.tcp, &u.ports) || table.unix_under(&u.dir) {
                u.last = Instant::now();
            }
        }
    }

    /// How long ago an awake service was last seen in use; `None` when it
    /// is not tracked.
    pub fn idle_for(&self, name: &str) -> Option<Duration> {
        lock(&self.shared.uses).get(name).map(|u| u.last.elapsed())
    }
}

/// Take connections on one held port until told to stop.
async fn accept(listener: TcpListener, mut ctl: watch::Receiver<Ctl>, relay: Relay) {
    let how = loop {
        tokio::select! {
            how = async { ctl.wait_for(|c| *c != Ctl::Hold).await.map_or(Ctl::Drop, |c| *c) } => {
                break how;
            }
            conn = listener.accept() => match conn {
                Ok((client, _)) => relay.spawn(client),
                Err(e) => {
                    // Out of file handles, say: do not spin on it.
                    warn!(service = %relay.service, error = %e, "accept on a held port failed");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            },
        }
    };
    if how == Ctl::Start {
        // Closing the listener would reset connections still in its queue.
        match listener.into_std() {
            Ok(l) => {
                // Bounded, in case an error that is not about one connection
                // comes back every time.
                for _ in 0..MAX_QUEUE {
                    let client = match l.accept() {
                        Ok((client, _)) => client
                            .set_nonblocking(true)
                            .and_then(|()| TcpStream::from_std(client)),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        // This client gave up; others may wait behind it.
                        Err(e) => Err(e),
                    };
                    match client {
                        Ok(client) => relay.spawn(client),
                        Err(e) => debug!(error = %e, "a waiting connection was lost"),
                    }
                }
            }
            Err(e) => debug!(error = %e, "waiting connections were lost"),
        }
    }
}

/// Passes connections to one held port on to its service once that runs.
#[derive(Debug, Clone)]
struct Relay {
    service: String,
    port: u16,
    shared: Arc<Shared>,
    waker: Arc<dyn Waker>,
}

impl Relay {
    fn spawn(&self, client: TcpStream) {
        let relay = self.clone();
        tokio::spawn(async move {
            if let Err(e) = relay.run(client).await {
                info!(service = %relay.service, port = relay.port, error = %e,
                    "a connection to a sleeping service was closed");
            }
        });
    }

    async fn run(&self, mut client: TcpStream) -> io::Result<()> {
        let mut progress = self.waker.wake(&self.service);
        let outcome = progress
            .wait_for(|w| *w != Wake::Starting)
            .await
            .map(|w| w.clone())
            .map_err(|_| io::Error::other("its start ended without a result"))?;
        if let Wake::Failed(why) = outcome {
            return Err(io::Error::other(why));
        }
        let mut server = self.connect().await?;
        // Small protocol messages should not wait for each other.
        let _ = (client.set_nodelay(true), server.set_nodelay(true));
        match tokio::io::copy_bidirectional(&mut client, &mut server).await {
            Ok(_) => {}
            // Either end closing hard is an ordinary end here.
            Err(e) => debug!(service = %self.service, error = %e, "passed-on connection ended"),
        }
        Ok(())
    }

    /// Connect to the service, which may run but not listen yet.
    async fn connect(&self) -> io::Result<TcpStream> {
        let deadline = tokio::time::Instant::now() + LISTEN_WAIT;
        loop {
            // It stopped again and the daemon took the port back: connecting
            // would only reach ourselves.
            if lock(&self.shared.names).contains_key(&self.service) {
                return Err(io::Error::other("the service stopped again"));
            }
            match TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).await {
                Ok(s) => return Ok(s),
                Err(e) if tokio::time::Instant::now() >= deadline => return Err(e),
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::conns::Conn;

    /// Reports what the test sends on its channel.
    #[derive(Debug)]
    struct TestWaker(watch::Receiver<Wake>);

    impl Waker for TestWaker {
        fn wake(&self, _service: &str) -> watch::Receiver<Wake> {
            self.0.clone()
        }
        fn pending(&self, _service: &str) -> Option<watch::Receiver<Wake>> {
            None
        }
        fn just_woke<'a>(
            &'a self,
            _service: &'a str,
        ) -> std::pin::Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
            Box::pin(std::future::ready(false))
        }
    }

    fn held() -> (HeldPorts, watch::Sender<Wake>) {
        let (tx, rx) = watch::channel(Wake::Starting);
        (HeldPorts::new(Arc::new(TestWaker(rx))), tx)
    }

    async fn free_port() -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        l.local_addr().expect("addr").port()
    }

    fn db(port: u16) -> Vec<(String, Vec<u16>)> {
        vec![("db".into(), vec![port])]
    }

    async fn read_all(mut s: TcpStream) -> std::io::Result<Vec<u8>> {
        let mut out = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut out))
            .await
            .expect("in time")
            .map(|_| out)
    }

    #[tokio::test]
    async fn connections_from_before_the_start_all_reach_the_service() {
        let (held, wake) = held();
        let port = free_port().await;
        let (changed, problems) = held.sync(db(port), vec![]).await;
        assert_eq!((changed, problems), (vec!["db".to_owned()], vec![]));
        assert_eq!(held.sync(db(port), vec![]).await, (vec![], vec![]));
        assert!(held.holds("db"));
        assert_eq!(held.holder_of(port).as_deref(), Some("db"));
        let mut clients = Vec::new();
        for _ in 0..5 {
            clients.push(TcpStream::connect(("127.0.0.1", port)).await.expect("held"));
        }
        // Right away: some are still in the listener's queue.
        held.release("db").await;
        assert_eq!(held.holder_of(port), None);
        let service = TcpListener::bind(("127.0.0.1", port))
            .await
            .expect("the port is free, with connections still open");
        wake.send(Wake::Ready).expect("send");
        for _ in 0..5 {
            let (mut s, _) = service.accept().await.expect("passed on");
            s.write_all(b"hi").await.expect("write");
        }
        for c in clients {
            assert_eq!(read_all(c).await.expect("read"), b"hi");
        }
    }

    #[tokio::test]
    async fn a_failed_start_closes_the_connection_and_the_port_is_held_again() {
        let (held, wake) = held();
        let port = free_port().await;
        held.sync(db(port), vec![]).await;
        let client = TcpStream::connect(("127.0.0.1", port)).await.expect("held");
        held.release("db").await;
        wake.send(Wake::Failed("broken".into())).expect("send");
        held.sync(db(port), vec![]).await;
        assert_eq!(held.holder_of(port).as_deref(), Some("db"));
        assert!(read_all(client).await.unwrap_or_default().is_empty());
    }

    #[tokio::test]
    async fn all_ports_or_none_are_held() {
        let (held, _wake) = held();
        let taken = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let busy = taken.local_addr().expect("addr").port();
        let port = free_port().await;
        let both = vec![("db".to_owned(), vec![port, busy])];
        let (changed, problems) = held.sync(both.clone(), vec![]).await;
        assert_eq!(changed, vec!["db"]);
        let again = held.sync(both.clone(), vec![]).await;
        assert!(again.0.is_empty(), "nothing new to say");
        assert!(problems[0].contains("another program"), "{problems:?}");
        assert!(held.problem("db").is_some());
        assert_eq!(held.holder_of(port), None);
        // Two sleeping services on one port: the second hears about it.
        drop(taken);
        let mut two = both;
        two.push(("other".into(), vec![port]));
        let (_, problems) = held.sync(two, vec![]).await;
        assert!(problems[0].contains("kept for db"), "{problems:?}");
        assert!(held.problem("db").is_none());
        held.close().await;
        TcpListener::bind(("127.0.0.1", port)).await.expect("free");
        assert_eq!(held.sync(db(port), vec![]).await, (vec![], vec![]));
        assert_eq!(held.holder_of(port), None, "closed for good");
    }

    #[tokio::test]
    async fn use_is_tracked_only_while_awake() {
        let (held, _wake) = held();
        held.sync(vec![], vec![("db".into(), vec![3307], "/data/db".into())])
            .await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        held.look(&Table::default());
        assert!(held.idle_for("db").expect("tracked") >= Duration::from_millis(50));
        held.look(&Table {
            tcp: vec![Conn {
                local: "127.0.0.1:3307".parse().expect("addr"),
                remote: "127.0.0.1:50000".parse().expect("addr"),
                open: true,
            }],
            unix: vec![],
        });
        assert!(held.idle_for("db").expect("tracked") < Duration::from_millis(50));
        tokio::time::sleep(Duration::from_millis(60)).await;
        held.look(&Table {
            tcp: vec![],
            unix: vec!["/data/db/mysqld.sock".into()],
        });
        assert!(held.idle_for("db").expect("tracked") < Duration::from_millis(50));
        held.sync(vec![], vec![]).await;
        assert_eq!(held.idle_for("db"), None);
    }
}
