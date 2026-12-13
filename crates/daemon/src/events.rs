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
    /// `log_lines` earlier lines are sent first for each new log topic.
    pub fn subscribe(
        &mut self,
        state: &Arc<State>,
        topics: &[String],
        log_lines: usize,
    ) -> Result<(), RpcError> {
        let mut new: Vec<&String> = Vec::new();
        for t in topics {
            if !self.tasks.contains_key(t) && !new.contains(&t) {
                new.push(t);
            }
        }
        // Counted before any check, so a huge list costs nothing.
        if self.tasks.len() + new.len() > MAX_TOPICS {
            return Err(invalid(format!(
                "at most {MAX_TOPICS} topics per connection"
            )));
        }
        let mut checked = Vec::new();
        for t in new {
            checked.push((t.clone(), check(state, t)?));
        }
        for (name, kind) in checked {
            let task = self.start(state, kind, log_lines.min(5000));
            self.tasks.insert(name, task);
        }
        Ok(())
    }

    pub fn unsubscribe(&mut self, topics: &[String]) {
        for t in topics {
            self.tasks.remove(t);
        }
    }

    fn start(&self, state: &Arc<State>, kind: Kind, log_lines: usize) -> Task {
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
            Kind::Log { service, path } => {
                // The end is taken now, before the subscribe reply, so a
                // line written after the reply is always followed.
                let reader = LogReader::at_end(&path);
                Task {
                    handle: tokio::spawn(follow_log(service, reader, log_lines, tx)),
                    _metrics: None,
                }
            }
        }
    }
}

enum Kind {
    Services,
    Metrics,
    Log { service: String, path: PathBuf },
}

fn check(state: &State, t: &str) -> Result<Kind, RpcError> {
    if t == topic::SERVICES {
        return Ok(Kind::Services);
    }
    if t == topic::METRICS {
        if !crate::metrics::SUPPORTED {
            return Err(RpcError::new(
                code::INTERNAL_ERROR,
                "CPU and memory readings are not available on this platform yet",
            ));
        }
        return Ok(Kind::Metrics);
    }
    if let Some(service) = t.strip_prefix(topic::LOGS_PREFIX) {
        return match services::check_log_name(&state.paths, service) {
            Ok(()) => Ok(Kind::Log {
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
        let ev = match services::get(&state.paths, &state.supervisor, &service).await {
            Ok(info) => Event::Service { service: info },
            // Gone from the catalog (say, its PHP version was just
            // removed): the client should list services again.
            Err(_) => Event::Lagged {
                of: topic::SERVICES.into(),
            },
        };
        if tx.send(ev).await.is_err() {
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

/// Send new complete lines as they are written, after `backlog` lines
/// that came before the reader's start.
async fn follow_log(
    service: String,
    mut reader: LogReader,
    backlog: usize,
    tx: mpsc::Sender<Event>,
) {
    if backlog > 0 {
        let (path, end) = (reader.path.clone(), reader.pos);
        let lines = tokio::task::spawn_blocking(move || lines_before(&path, end, backlog))
            .await
            .unwrap_or_default();
        let ev = Event::Log {
            service: service.clone(),
            lines,
        };
        if tx.send(ev).await.is_err() {
            return;
        }
    }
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

/// The last `n` complete lines that end at or before byte `end` (reads at
/// most the 256 KiB before it).
fn lines_before(path: &Path, end: u64, n: usize) -> Vec<String> {
    let Ok(mut f) = fs::File::open(path) else {
        return Vec::new();
    };
    let start = end.saturating_sub(LOG_CHUNK);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if f.take(end - start).read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    // Only up to the last newline: a partial last line is sent when it
    // ends, by the follower.
    let cut = buf.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    buf.truncate(cut);
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().collect();
    // Reading began mid-file: the first line may be cut.
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    let skip = lines.len().saturating_sub(n);
    lines[skip..]
        .iter()
        .map(|l| l.trim_end_matches('\r').to_string())
        .collect()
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
    fn backlog_ends_where_following_starts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path().join("svc.log");
        append(&p, "a\nb\r\nc\npart");
        let mut r = LogReader::at_end(&p);
        assert_eq!(lines_before(&p, r.pos, 2), vec!["b", "c"]);
        assert_eq!(lines_before(&p, r.pos, 10), vec!["a", "b", "c"]);
        assert!(lines_before(&dir.path().join("none"), 0, 5).is_empty());
        // The partial line was not in the backlog. The follower starts at
        // the old end, so it sees only the rest; nothing repeats.
        append(&p, "ial\nd\n");
        assert_eq!(r.read_new(), vec!["ial", "d"]);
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
