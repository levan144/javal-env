//! Supervisor end to end with a real child process. The child is this test
//! binary run again with `JAVAL_ENV_TEST_FAKE` set, so the test works the
//! same on Windows and Unix without extra programs.

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use javal_env_daemon::supervisor::{
    AfterStop, RunRecord, ServiceSpec, Status, SuperviseError, Supervisor, live_record, tail,
};

const FAKE_ENV: &str = "JAVAL_ENV_TEST_FAKE";

/// Body of the fake service. A no-op in normal test runs.
#[test]
fn fake_service_main() {
    let Ok(mode) = std::env::var(FAKE_ENV) else {
        return;
    };
    println!("fake up mode={mode}");
    let _ = std::io::stdout().flush();
    if mode == "crash" {
        std::process::exit(3);
    }
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

fn spec(dir: &Path, name: &str, mode: &str, ports: Vec<u16>) -> ServiceSpec {
    ServiceSpec {
        name: name.into(),
        program: std::env::current_exe().expect("test exe"),
        args: vec![
            "--exact".into(),
            "fake_service_main".into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
        ],
        env: vec![(FAKE_ENV.into(), mode.into())],
        cwd: dir.to_path_buf(),
        stop: None,
        ports,
        idle_ports: vec![],
        log: dir.join("logs").join(format!("{name}.log")),
        version_dir: None,
        stop_event: None,
        stop_timeout: None,
        outlive: None,
        after_stop: false,
    }
}

fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(windows)]
    {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .expect("tasklist");
        String::from_utf8_lossy(&out.stdout).contains(&pid.to_string())
    }
}

async fn wait_for(sup: &Supervisor, name: &str, want: &str) -> Status {
    for _ in 0..200 {
        let s = sup.status(name).await;
        if s.label() == want {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "{name} never became {want}; now {:?}",
        sup.status(name).await
    );
}

#[tokio::test]
async fn start_logs_stop() {
    let dir = tempfile::tempdir().expect("tmp");
    let sup = Supervisor::new(Duration::from_millis(50), Duration::from_secs(2));
    let s = sup
        .start(spec(dir.path(), "web", "run", vec![]))
        .await
        .expect("start");
    let Status::Running { pid, .. } = s else {
        panic!("not running: {s:?}");
    };
    // Starting again is a no-op.
    assert_eq!(
        sup.start(spec(dir.path(), "web", "run", vec![]))
            .await
            .expect("again"),
        s
    );
    let log = dir.path().join("logs/web.log");
    let mut seen = false;
    for _ in 0..100 {
        if tail(&log, 50)
            .expect("tail")
            .iter()
            .any(|l| l.contains("fake up mode=run"))
        {
            seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(seen, "service output reaches its log");
    sup.stop("web").await;
    assert_eq!(sup.status("web").await, Status::Stopped);
    for _ in 0..40 {
        if !pid_alive(pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!pid_alive(pid), "process {pid} is gone after stop");
}

#[tokio::test]
async fn crashing_service_is_restarted_then_marked_failed() {
    let dir = tempfile::tempdir().expect("tmp");
    let sup = Supervisor::new(Duration::from_millis(10), Duration::from_secs(2));
    sup.start(spec(dir.path(), "bad", "crash", vec![]))
        .await
        .expect("start");
    let Status::Failed { message } = wait_for(&sup, "bad", "failed").await else {
        unreachable!("wait_for checked the label");
    };
    assert!(message.contains("exited 5 times"), "{message}");
    let starts = tail(&dir.path().join("logs/bad.log"), 100)
        .expect("tail")
        .iter()
        .filter(|l| l.contains("fake up"))
        .count();
    assert_eq!(starts, 5, "started once plus four restarts");
}

#[tokio::test]
async fn busy_port_is_refused() {
    let dir = tempfile::tempdir().expect("tmp");
    let busy = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let port = busy.local_addr().expect("addr").port();
    let sup = Supervisor::new(Duration::from_millis(10), Duration::from_secs(2));
    let err = sup
        .start(spec(dir.path(), "web", "run", vec![port]))
        .await
        .expect_err("port busy");
    assert!(matches!(err, SuperviseError::PortInUse { port: p, .. } if p == port));
    assert_eq!(sup.status("web").await, Status::Stopped);
}

#[tokio::test]
async fn stop_all_ends_everything() {
    let dir = tempfile::tempdir().expect("tmp");
    let sup = Supervisor::new(Duration::from_millis(10), Duration::from_secs(2));
    for name in ["a", "b"] {
        sup.start(spec(dir.path(), name, "run", vec![]))
            .await
            .expect("start");
    }
    sup.stop_all(false).await;
    assert!(sup.names().await.is_empty());
    assert_eq!(sup.status("a").await, Status::Stopped);
}

#[tokio::test]
async fn missing_stop_event_falls_back_to_ending_the_process() {
    let dir = tempfile::tempdir().expect("tmp");
    let sup = Supervisor::new(Duration::from_millis(50), Duration::from_secs(5));
    let mut s = spec(dir.path(), "evented", "run", vec![]);
    // Nobody creates this event, so stop must still end the process
    // (signal on Unix, kill on Windows) without waiting out the timeout.
    s.stop_event = Some("JavalEnvTestNoSuchEvent{pid}".into());
    sup.start(s).await.expect("start");
    let pid = match wait_for(&sup, "evented", "running").await {
        Status::Running { pid, .. } => pid,
        other => panic!("{other:?}"),
    };
    let t = std::time::Instant::now();
    sup.stop("evented").await;
    assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
    assert!(!pid_alive(pid));
}

#[tokio::test]
async fn failing_stop_command_falls_back_at_once() {
    let dir = tempfile::tempdir().expect("tmp");
    let sup = Supervisor::new(Duration::from_millis(50), Duration::from_secs(5));
    let mut s = spec(dir.path(), "ctl", "run", vec![]);
    // The test binary with an unknown flag exits non-zero at once, like
    // `pg_ctl stop` without a pid file; the stop must not wait out the 5 s
    // timeout.
    s.stop = Some((s.program.clone(), vec!["--no-such-flag".into()]));
    sup.start(s).await.expect("start");
    let pid = match wait_for(&sup, "ctl", "running").await {
        Status::Running { pid, .. } => pid,
        other => panic!("{other:?}"),
    };
    let t = std::time::Instant::now();
    sup.stop("ctl").await;
    assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
    assert!(!pid_alive(pid));
}

#[tokio::test]
async fn status_changes_are_announced() {
    let dir = tempfile::tempdir().expect("tempdir");
    let sup = Supervisor::new(Duration::from_millis(10), Duration::from_secs(2));
    let mut rx = sup.subscribe();
    sup.start(spec(dir.path(), "ev", "run", vec![]))
        .await
        .expect("start");
    assert_eq!(rx.recv().await.expect("running"), "ev");
    let usage = sup.usage().await;
    if cfg!(any(windows, target_os = "linux")) {
        assert!(
            usage.iter().any(|(n, u)| n == "ev" && u.processes >= 1),
            "{usage:?}"
        );
    }
    sup.stop("ev").await;
    // `stopping`, then `stopped`.
    assert_eq!(rx.recv().await.expect("stopping"), "ev");
    assert_eq!(rx.recv().await.expect("stopped"), "ev");
    assert_eq!(sup.status("ev").await, Status::Stopped);
    assert!(sup.usage().await.is_empty());
}

#[tokio::test]
async fn after_stop_is_called_once_the_service_ended() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (tx, mut called) = tokio::sync::mpsc::unbounded_channel();
    let hook = AfterStop::new(move |spec| {
        let tx = tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            tx.send(spec.name).expect("test is listening");
        })
    });
    let sup = Supervisor::new(Duration::from_millis(10), Duration::from_secs(2)).after_stop(hook);
    let with_hook = |name: &str, mode: &str| ServiceSpec {
        after_stop: true,
        ..spec(dir.path(), name, mode, vec![])
    };
    // It is done before the service counts as stopped.
    sup.start(with_hook("web", "run")).await.expect("start");
    assert!(called.try_recv().is_err());
    sup.stop("web").await;
    assert_eq!(called.try_recv().expect("called"), "web");
    // Once for a service given up on, not for each crash.
    sup.start(with_hook("bad", "crash")).await.expect("start");
    wait_for(&sup, "bad", "failed").await;
    assert_eq!(called.try_recv().expect("called"), "bad");
    // Only for services that ask for it.
    sup.start(spec(dir.path(), "plain", "run", vec![]))
        .await
        .expect("start");
    sup.stop("plain").await;
    assert!(called.try_recv().is_err());
}

fn kill_pid(pid: u32) {
    #[cfg(unix)]
    let status = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status();
    #[cfg(windows)]
    let status = std::process::Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .status();
    assert!(status.expect("kill").success());
}

fn running_pid(s: &Status) -> u32 {
    match s {
        Status::Running { pid, .. } => *pid,
        other => panic!("not running: {other:?}"),
    }
}

#[tokio::test]
async fn outliving_service_survives_the_supervisor_and_is_taken_over() {
    let dir = tempfile::tempdir().expect("tmp");
    let record = dir.path().join("svc").join("run.json");
    let mut db = spec(dir.path(), "db", "run", Vec::new());
    db.outlive = Some(record.clone());

    // First daemon starts it, then exits.
    let first = Supervisor::new(Duration::from_millis(50), Duration::from_secs(2));
    let pid = running_pid(&first.start(db.clone()).await.expect("start"));
    assert!(record.exists(), "run record written at start");
    first.stop_all(true).await;
    assert!(pid_alive(pid), "an outliving service keeps running");
    assert!(first.names().await.is_empty());

    // Second daemon takes it over: same process, no second copy.
    let found: RunRecord = live_record(&record).expect("live record");
    assert_eq!(found.pid, pid);
    assert_eq!(found.spec, db);
    let second = Supervisor::new(Duration::from_millis(50), Duration::from_secs(2));
    let status = second.adopt(found.clone()).await.expect("adopt");
    assert_eq!(running_pid(&status), pid);
    assert_eq!(
        running_pid(&second.start(db.clone()).await.expect("start again")),
        pid,
        "starting an adopted service does nothing"
    );

    // A crash after the takeover is noticed and restarted as usual.
    kill_pid(pid);
    let mut restarted = 0;
    for _ in 0..200 {
        if let Status::Running { pid: p, .. } = second.status("db").await
            && p != pid
        {
            restarted = p;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_ne!(restarted, 0, "restarted after the crash");
    assert_eq!(live_record(&record).expect("new record").pid, restarted);

    // A real stop ends it and drops the record.
    second.stop("db").await;
    assert_eq!(second.status("db").await, Status::Stopped);
    for _ in 0..100 {
        if !pid_alive(restarted) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!pid_alive(restarted));
    assert!(!record.exists(), "no record after a stop");
}

#[tokio::test]
async fn outliving_service_stops_with_the_daemon_unless_kept() {
    let dir = tempfile::tempdir().expect("tmp");
    let record = dir.path().join("run.json");
    let mut db = spec(dir.path(), "db", "run", Vec::new());
    db.outlive = Some(record.clone());
    let sup = Supervisor::new(Duration::from_millis(50), Duration::from_secs(2));
    let pid = running_pid(&sup.start(db).await.expect("start"));
    // The setting is off: exiting stops it like any other service.
    sup.stop_all(false).await;
    for _ in 0..100 {
        if !pid_alive(pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!pid_alive(pid));
    assert!(!record.exists());
}

#[tokio::test]
async fn outliving_service_without_a_record_does_not_start() {
    let dir = tempfile::tempdir().expect("tmp");
    // The record's folder is a file, so the record cannot be written.
    let blocker = dir.path().join("blocked");
    std::fs::write(&blocker, "x").expect("file");
    let mut db = spec(dir.path(), "db", "run", Vec::new());
    db.outlive = Some(blocker.join("run.json"));
    let sup = Supervisor::new(Duration::from_millis(50), Duration::from_secs(2));
    let err = sup.start(db).await.expect_err("no record, no start");
    assert!(matches!(err, SuperviseError::Spawn { .. }), "{err}");
    assert!(err.to_string().contains("run record"), "{err}");
    assert_eq!(sup.status("db").await, Status::Stopped);
}

#[test]
fn older_run_records_still_read() {
    // A record written before newer spec fields existed.
    let json = r#"{"pid": 1, "identity": 2, "since": 3,
        "spec": {"name": "db", "program": "/x/mariadbd", "args": [], "env": [],
                 "cwd": "/x", "stop": null, "ports": [3307], "log": "/x/db.log"}}"#;
    let r: RunRecord = serde_json::from_str(json).expect("parse");
    assert_eq!(r.spec.name, "db");
    assert_eq!(r.spec.outlive, None);
    assert_eq!(r.spec.stop_timeout, None);
}

#[tokio::test]
async fn stale_run_record_is_dropped() {
    let dir = tempfile::tempdir().expect("tmp");
    let record = dir.path().join("run.json");
    let mut db = spec(dir.path(), "db", "run", Vec::new());
    db.outlive = Some(record.clone());
    // A process that has exited: its pid may even be reused by now.
    let mut child = std::process::Command::new(&db.program)
        .arg("--list")
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("spawn");
    let pid = child.id();
    child.wait().expect("wait");
    let stale = RunRecord {
        pid,
        identity: 1,
        since: 0,
        spec: db,
    };
    std::fs::write(&record, serde_json::to_vec(&stale).expect("json")).expect("write");
    assert!(live_record(&record).is_none());
    assert!(!record.exists(), "stale record removed");

    std::fs::write(&record, "not json").expect("write");
    assert!(live_record(&record).is_none());
    assert!(!record.exists());
}
