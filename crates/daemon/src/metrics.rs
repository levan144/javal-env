//! CPU and memory of running services, sampled only while someone looks.
//!
//! The first `metrics` subscriber starts one sampler task; it reads every
//! service's process group each [`METRICS_INTERVAL_MS`] and stops when the
//! last subscriber leaves, so an idle daemon does no work. Samples are kept
//! in memory for an hour (per service) for `metrics.history`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use javal_env_core::rpc::{METRICS_INTERVAL_MS, MetricSample};
use tokio::sync::broadcast;

use crate::process::Usage;
use crate::sites::pool_of_worker;
use crate::supervisor::Supervisor;

/// Whether this platform can read CPU and memory of a service.
pub const SUPPORTED: bool = cfg!(any(windows, target_os = "linux"));

/// Samples kept per service: one hour.
pub const HISTORY_LEN: usize = (3600 * 1000 / METRICS_INTERVAL_MS) as usize;

#[derive(Debug, Default)]
struct Inner {
    subscribers: usize,
    sampling: bool,
    history: HashMap<String, VecDeque<MetricSample>>,
    /// Last reading per supervised process group (not per pool).
    previous: HashMap<String, (Instant, Usage)>,
}

#[derive(Debug)]
pub struct Metrics {
    inner: StdMutex<Inner>,
    tx: broadcast::Sender<Vec<MetricSample>>,
    interval: Duration,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new(Duration::from_millis(METRICS_INTERVAL_MS))
    }
}

/// Keeps the sampler running while held.
#[derive(Debug)]
pub struct Subscription {
    metrics: Arc<Metrics>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut inner = self.metrics.lock();
        inner.subscribers = inner.subscribers.saturating_sub(1);
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

impl Metrics {
    pub fn new(interval: Duration) -> Self {
        Self {
            inner: StdMutex::new(Inner::default()),
            tx: broadcast::channel(16).0,
            interval,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Follow samples; starts the sampler if it is not running.
    pub fn subscribe(
        self: &Arc<Self>,
        sup: Arc<Supervisor>,
    ) -> (Subscription, broadcast::Receiver<Vec<MetricSample>>) {
        let rx = self.tx.subscribe();
        let start = {
            let mut inner = self.lock();
            inner.subscribers += 1;
            !std::mem::replace(&mut inner.sampling, true)
        };
        if start {
            let me = self.clone();
            tokio::spawn(async move { me.sample_loop(sup).await });
        }
        (
            Subscription {
                metrics: self.clone(),
            },
            rx,
        )
    }

    async fn sample_loop(self: Arc<Self>, sup: Arc<Supervisor>) {
        let mut tick = tokio::time::interval(self.interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            {
                let mut inner = self.lock();
                if inner.subscribers == 0 {
                    // Decided under the lock, so a new subscriber either
                    // sees `sampling` true (and this loop goes on) or false
                    // (and starts a new one).
                    inner.sampling = false;
                    inner.previous.clear();
                    return;
                }
            }
            let readings = sup.usage().await;
            let samples = self.record(Instant::now(), now_ms(), readings);
            let _ = self.tx.send(samples);
        }
    }

    /// Turn raw readings into per-service samples (PHP pool workers
    /// summed into their pool) and add them to the history.
    fn record(&self, at: Instant, at_ms: u64, readings: Vec<(String, Usage)>) -> Vec<MetricSample> {
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get()) as f64;
        let mut inner = self.lock();
        let mut by_service: HashMap<String, MetricSample> = HashMap::new();
        let mut seen = Vec::new();
        for (name, u) in readings {
            let percent = match inner.previous.get(&name) {
                Some((t, prev)) if at > *t => {
                    let wall = at.duration_since(*t).as_secs_f64();
                    (cpu_used(prev, &u).as_secs_f64() / wall / cpus * 100.0).min(100.0)
                }
                // First reading: no rate yet.
                _ => 0.0,
            };
            seen.push(name.clone());
            let service = pool_of_worker(&name).unwrap_or(&name).to_string();
            let s = by_service
                .entry(service.clone())
                .or_insert_with(|| MetricSample {
                    service,
                    at: at_ms,
                    cpu_percent: 0.0,
                    memory_bytes: 0,
                    processes: 0,
                });
            s.cpu_percent += percent as f32;
            s.memory_bytes += u.memory;
            s.processes += u.processes;
            inner.previous.insert(name, (at, u));
        }
        inner.previous.retain(|n, _| seen.contains(n));
        let mut samples: Vec<MetricSample> = by_service.into_values().collect();
        samples.sort_by(|a, b| a.service.cmp(&b.service));
        for s in &samples {
            let h = inner.history.entry(s.service.clone()).or_default();
            if h.len() >= HISTORY_LEN {
                h.pop_front();
            }
            h.push_back(s.clone());
        }
        samples
    }

    /// Kept samples, oldest first; one service or all.
    pub fn history(&self, service: Option<&str>) -> Vec<MetricSample> {
        let inner = self.lock();
        let mut out: Vec<MetricSample> = inner
            .history
            .iter()
            .filter(|(n, _)| service.is_none_or(|s| s == n.as_str()))
            .flat_map(|(_, h)| h.iter().cloned())
            .collect();
        out.sort_by(|a, b| a.at.cmp(&b.at).then_with(|| a.service.cmp(&b.service)));
        out
    }

    #[cfg(test)]
    fn sampling(&self) -> bool {
        self.lock().sampling
    }
}

/// CPU time used between two readings of one process group.
fn cpu_used(prev: &Usage, now: &Usage) -> Duration {
    if now.per_process.is_empty() {
        // Totals that only grow (Windows jobs). A smaller total means a
        // new group: no rate for this tick.
        return now.cpu.checked_sub(prev.cpu).unwrap_or_default();
    }
    // Per process, so one that exited does not hide the others' work. A
    // process not seen before started after the last reading, so all of
    // its time falls in this interval.
    now.per_process
        .iter()
        .map(|(pid, cpu)| {
            let before = prev
                .per_process
                .iter()
                .find(|(p, _)| p == pid)
                .map_or(Duration::ZERO, |(_, c)| *c);
            cpu.checked_sub(before).unwrap_or(*cpu)
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(cpu_ms: u64, memory: u64) -> Usage {
        Usage {
            cpu: Duration::from_millis(cpu_ms),
            memory,
            processes: 1,
            per_process: Vec::new(),
        }
    }

    fn per_pid(list: &[(u32, u64)]) -> Usage {
        Usage {
            cpu: Duration::from_millis(list.iter().map(|(_, c)| c).sum()),
            memory: 1,
            processes: u32::try_from(list.len()).expect("small"),
            per_process: list
                .iter()
                .map(|(p, c)| (*p, Duration::from_millis(*c)))
                .collect(),
        }
    }

    #[test]
    fn exited_process_does_not_zero_the_rate() {
        // Parent 10 kept working (+500 ms), child 11 exited (had 5 s),
        // child 12 is new (200 ms).
        let prev = per_pid(&[(10, 1000), (11, 5000)]);
        let now = per_pid(&[(10, 1500), (12, 200)]);
        assert_eq!(cpu_used(&prev, &now), Duration::from_millis(700));
        // Totals only (Windows): growth counts, a drop counts as zero.
        assert_eq!(
            cpu_used(&usage(1000, 0), &usage(1600, 0)),
            Duration::from_millis(600)
        );
        assert_eq!(cpu_used(&usage(1000, 0), &usage(10, 0)), Duration::ZERO);
    }

    #[test]
    fn cpu_rate_pools_and_history() {
        let m = Metrics::default();
        let t0 = Instant::now();
        let first = m.record(
            t0,
            1,
            vec![
                ("nginx".into(), usage(1000, 10)),
                ("php-8.3-w1".into(), usage(0, 5)),
                ("php-8.3-w2".into(), usage(0, 7)),
            ],
        );
        // No rate on the first reading; pool workers are summed.
        assert_eq!(first.len(), 2);
        let php = first.iter().find(|s| s.service == "php-8.3").expect("pool");
        assert_eq!((php.memory_bytes, php.processes), (12, 2));
        assert!(first.iter().all(|s| s.cpu_percent == 0.0));

        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get()) as f32;
        let t1 = t0 + Duration::from_secs(2);
        let second = m.record(
            t1,
            2,
            vec![
                // One second of CPU in two seconds: half of one core.
                ("nginx".into(), usage(2000, 10)),
                // CPU time went down (a new process): no rate.
                ("php-8.3-w1".into(), usage(0, 5)),
            ],
        );
        let nginx = second.iter().find(|s| s.service == "nginx").expect("nginx");
        assert!((nginx.cpu_percent - 50.0 / cpus).abs() < 0.01, "{nginx:?}");

        assert_eq!(m.history(Some("nginx")).len(), 2);
        let all = m.history(None);
        assert_eq!(all.len(), 4);
        assert!(all.windows(2).all(|w| w[0].at <= w[1].at));
    }

    #[test]
    fn history_is_capped() {
        let m = Metrics::default();
        let t0 = Instant::now();
        for i in 0..(HISTORY_LEN + 5) {
            m.record(
                t0 + Duration::from_secs(i as u64),
                i as u64,
                vec![("nginx".into(), usage(0, 1))],
            );
        }
        let h = m.history(Some("nginx"));
        assert_eq!(h.len(), HISTORY_LEN);
        assert_eq!(h[0].at, 5);
    }

    #[tokio::test]
    async fn sampler_runs_only_while_subscribed() {
        let m = Arc::new(Metrics::new(Duration::from_millis(10)));
        let sup = Arc::new(Supervisor::default());
        let (sub, mut rx) = m.subscribe(sup.clone());
        assert!(m.sampling());
        // Nothing runs, so samples are empty but they keep coming.
        let got = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("a tick")
            .expect("open");
        assert!(got.is_empty());
        drop(sub);
        let deadline = Instant::now() + Duration::from_secs(2);
        while m.sampling() {
            assert!(Instant::now() < deadline, "sampler did not stop");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // And starts again for the next subscriber.
        let (_sub, _rx) = m.subscribe(sup);
        assert!(m.sampling());
    }
}
