//! Pushed events: what a connection follows after `events.subscribe`.
//!
//! Each followed topic is one task that feeds the connection's outgoing
//! queue. Tasks end when the topic is dropped or the connection closes,
//! so nothing runs for clients that are gone.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use javal_env_core::rpc::RpcError;
use javal_env_core::rpc::{Event, code, topic};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

use crate::State;
use crate::installer::InstallError;
use crate::services;
use crate::sites::pool_of_worker;

/// How often a followed log is checked for new lines.
const LOG_POLL: Duration = Duration::from_millis(500);
/// Most bytes of a log read per check; a flood is sent in pieces.
const LOG_CHUNK: u64 = 256 * 1024;
/// Most topics one connection may follow.
const MAX_TOPICS: usize = 64;

/// The topics of one connection.
#[derive(Debug)]
pub struct Subscriptions {
    tx: mpsc::Sender<Event>,
    tasks: BTreeMap<String, Task>,
}

#[derive(Debug)]
struct Task {
    handle: JoinHandle<()>,
    // Held only to keep the metrics sampler running.
    _metrics: Option<crate::metrics::Subscription>,
}

impl Drop for Task {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn invalid(message: String) -> RpcError {
    RpcError::new(code::INVALID_PARAMS, message)
}

impl Subscriptions {
    pub fn new(tx: mpsc::Sender<Event>) -> Self {
        Self {
            tx,
            tasks: BTreeMap::new(),
        }
    }

    pub fn topics(&self) -> Vec<String> {
        self.tasks.keys().cloned().collect()
    }

    /// Follow `topics`. Either all are valid and followed, or none.
    pub async fn subscribe(
        &mut self,
        state: &Arc<State>,
        topics: &[String],
    ) -> Result<(), RpcError> {
        let mut checked = Vec::new();
        for t in topics {
            if self.tasks.contains_key(t) || checked.iter().any(|(n, _)| n == t) {
                continue;
            }
            checked.push((t.clone(), check(state, t).await?));
        }
        if self.tasks.len() + checked.len() > MAX_TOPICS {
            return Err(invalid(format!(
                "at most {MAX_TOPICS} topics per connection"
            )));
        }
        for (name, kind) in checked {
            let task = self.start(state, kind);
            self.tasks.insert(name, task);
        }
        Ok(())
    }

    pub fn unsubscribe(&mut self, topics: &[String]) {
        for t in topics {
            self.tasks.remove(t);
        }
    }

    fn start(&self, state: &Arc<State>, kind: Kind) -> Task {
        let tx = self.tx.clone();
        match kind {
            Kind::Services => {
                let rx = state.supervisor.subscribe();
                let state = state.clone();
                Task {
                    handle: tokio::spawn(forward_services(state, rx, tx)),
                    _metrics: None,
                }
            }
            Kind::Metrics => {
                let (sub, rx) = state.metrics.subscribe(state.supervisor.clone());
                Task {
                    handle: tokio::spawn(forward_metrics(rx, tx)),
                    _metrics: Some(sub),
                }
            }
            Kind::Log { service, path } => Task {
                handle: tokio::spawn(follow_log(service, path, tx)),
                _metrics: None,
            },
        }
    }
}

enum Kind {
    Services,
    Metrics,
    Log { service: String, path: PathBuf },
}

async fn check(state: &State, t: &str) -> Result<Kind, RpcError> {
    if t == topic::SERVICES {
        return Ok(Kind::Services);
    }
    if t == topic::METRICS {
        return Ok(Kind::Metrics);
    }
    if let Some(service) = t.strip_prefix(topic::LOGS_PREFIX) {
        // Same name check as `services.logs`.
        let paths = state.paths.clone();
        let name = service.to_string();
        let known = tokio::task::spawn_blocking(move || services::logs(&paths, &name, 0))
            .await
            .map_err(|e| RpcError::new(code::INTERNAL_ERROR, e.to_string()))?;
        return match known {
            Ok(_) => Ok(Kind::Log {
                service: service.to_string(),
                path: services::log_path(&state.paths, service),
            }),
            Err(e @ InstallError::NotFound(_)) => Err(invalid(e.to_string())),
            Err(e) => Err(RpcError::new(code::INTERNAL_ERROR, e.to_string())),
        };
    }
    Err(invalid(format!(
        "unknown topic `{t}`; use `{}`, `{}` or `{}<service>`",
        topic::SERVICES,
        topic::METRICS,
        topic::LOGS_PREFIX
    )))
}

/// Send the current info of each service whose status changed.
async fn forward_services(
    state: Arc<State>,
    mut rx: broadcast::Receiver<String>,
    tx: mpsc::Sender<Event>,
) {
    loop {
        let name = match rx.recv().await {
            Ok(n) => n,
            Err(broadcast::error::RecvError::Lagged(_)) => {
                if lagged(&tx, topic::SERVICES).await.is_err() {
                    return;
                }
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => return,
        };
        // A PHP pool is reported as one service, not per worker.
        let service = pool_of_worker(&name).unwrap_or(&name).to_string();
        let Ok(info) = services::get(&state.paths, &state.supervisor, &service).await else {
            continue;
        };
        if tx.send(Event::Service { service: info }).await.is_err() {
            return;
        }
    }
}

async fn forward_metrics(
    mut rx: broadcast::Receiver<Vec<javal_env_core::rpc::MetricSample>>,
    tx: mpsc::Sender<Event>,
) {
    loop {
        let ev = match rx.recv().await {
            Ok(samples) => Event::Metrics { samples },
            Err(broadcast::error::RecvError::Lagged(_)) => Event::Lagged {
                of: topic::METRICS.into(),
            },
            Err(broadcast::error::RecvError::Closed) => return,
        };
        if tx.send(ev).await.is_err() {
            return;
        }
    }
}

async fn lagged(tx: &mpsc::Sender<Event>, of: &str) -> Result<(), ()> {
    tx.send(Event::Lagged { of: of.into() })
        .await
        .map_err(|_| ())
}

/// Send new complete lines of `path` as they are written. Starts at the
/// current end: earlier lines come from `services.logs`.
async fn follow_log(service: String, path: PathBuf, tx: mpsc::Sender<Event>) {
    let mut reader = LogReader::at_end(&path);
    let mut tick = tokio::time::interval(LOG_POLL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let (r, lines) = match tokio::task::spawn_blocking(move || {
            let lines = reader.read_new();
            (reader, lines)
        })
        .await
        {
            Ok(v) => v,
            Err(_) => return,
        };
        reader = r;
        if lines.is_empty() {
            continue;
        }
        let ev = Event::Log {
            service: service.clone(),
            lines,
        };
        if tx.send(ev).await.is_err() {
            return;
        }
    }
}

/// Reads what was appended to a log since the last call. Survives the log
/// being created, truncated or rotated.
#[derive(Debug)]
struct LogReader {
    path: PathBuf,
    pos: u64,
    /// Start of a line whose end was not written yet.
    partial: Vec<u8>,
}

impl LogReader {
    fn at_end(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            pos: fs::metadata(path).map(|m| m.len()).unwrap_or(0),
            partial: Vec::new(),
        }
    }

    fn read_new(&mut self) -> Vec<String> {
        let Ok(mut f) = fs::File::open(&self.path) else {
            // Not there (yet, or between rotate and reopen).
            self.pos = 0;
            self.partial.clear();
            return Vec::new();
        };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        if len < self.pos {
            // Rotated or truncated: the new file is read from its start.
            self.pos = 0;
            self.partial.clear();
        }
        if len == self.pos || f.seek(SeekFrom::Start(self.pos)).is_err() {
            return Vec::new();
        }
        let mut buf = Vec::new();
        let Ok(n) = f.take(LOG_CHUNK).read_to_end(&mut buf) else {
            return Vec::new();
        };
        self.pos += n as u64;
        self.partial.extend_from_slice(&buf);
        let Some(last_nl) = self.partial.iter().rposition(|b| *b == b'\n') else {
            // A single line longer than a chunk is sent as it is.
            if self.partial.len() as u64 >= LOG_CHUNK {
                let line = String::from_utf8_lossy(&self.partial).into_owned();
                self.partial.clear();
                return vec![line];
            }
            return Vec::new();
        };
        let rest = self.partial.split_off(last_nl + 1);
        let done = std::mem::replace(&mut self.partial, rest);
        String::from_utf8_lossy(&done)
            .lines()
            .map(|l| l.trim_end_matches('\r').to_string())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn append(p: &Path, s: &str) {
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
            .expect("open");
        f.write_all(s.as_bytes()).expect("write");
    }

    #[test]
    fn log_reader_follows_appends_partials_and_rotation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("svc.log");
        append(&p, "old line\n");
        let mut r = LogReader::at_end(&p);
        assert!(r.read_new().is_empty(), "starts at the end");

        append(&p, "one\r\ntw");
        assert_eq!(r.read_new(), vec!["one"]);
        append(&p, "o\nthree\n");
        assert_eq!(r.read_new(), vec!["two", "three"]);

        // Rotation: the file is replaced by a shorter one.
        fs::rename(&p, dir.path().join("svc.log.1")).expect("rotate");
        assert!(r.read_new().is_empty());
        append(&p, "fresh\n");
        assert_eq!(r.read_new(), vec!["fresh"]);

        // Truncation in place.
        fs::write(&p, "").expect("truncate");
        assert!(r.read_new().is_empty());
        append(&p, "after\n");
        assert_eq!(r.read_new(), vec!["after"]);
    }

    #[test]
    fn log_reader_sends_huge_lines_in_pieces() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("svc.log");
        let mut r = LogReader::at_end(&p);
        let big = "x".repeat(usize::try_from(LOG_CHUNK).expect("fits") + 10);
        append(&p, &big);
        let first = r.read_new();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].len() as u64, LOG_CHUNK);
        append(&p, "\n");
        assert_eq!(r.read_new(), vec!["x".repeat(10)]);
    }
}
