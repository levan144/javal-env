//! Audit log: JSON lines of tool calls, so the user can see what an AI
//! agent did. A call that changes something gets a `started` line before it
//! runs and an `ok` or `failed` line after. Arguments are redacted before
//! they are written.
//!
//! Several servers may share the log (each agent app starts its own), so
//! rotation and appends happen under an OS lock on `<log>.lock`.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::Value;

/// The log is moved to `<name>.1` (replacing the old one) past this size.
pub const MAX_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct Record<'a> {
    /// Unix milliseconds.
    pub at: u128,
    pub tool: &'a str,
    /// Allow level the server runs at.
    pub level: &'a str,
    pub arguments: &'a Value,
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<&'a str>,
    /// Run time; absent on `started` lines.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub millis: Option<u128>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Started,
    Ok,
    Failed,
}

#[derive(Debug, Clone)]
pub struct Audit {
    path: PathBuf,
}

impl Audit {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the log can be opened for appending (creating its folder).
    pub fn check(&self) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map(|_| ())
    }

    /// Append one record, rotating the log first when it is full.
    pub fn write(&self, record: &Record<'_>) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut lock_path = self.path.clone().into_os_string();
        lock_path.push(".lock");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)?;
        // Released when `lock` is dropped (and by the OS if we die).
        lock.lock()?;
        if fs::metadata(&self.path).is_ok_and(|m| m.len() >= MAX_BYTES) {
            let mut old = self.path.clone().into_os_string();
            old.push(".1");
            // On Windows a viewer holding the log blocks the rename; keep
            // appending rather than failing every call.
            if let Err(e) = fs::rename(&self.path, &old) {
                eprintln!(
                    "javal-env mcp: cannot rotate {}: {e}; still appending",
                    self.path.display()
                );
            }
        }
        let mut line = serde_json::to_vec(record).map_err(io::Error::other)?;
        line.push(b'\n');
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        f.write_all(&line)
    }
}

pub fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn appends_lines_and_rotates() {
        let dir = tempfile::tempdir().expect("tmp");
        let audit = Audit::new(dir.path().join("logs").join("mcp-audit.log"));
        let args = json!({"service": "nginx"});
        let rec = Record {
            at: 1,
            tool: "start_service",
            level: "change",
            arguments: &args,
            status: Status::Failed,
            error: Some("port 80 is busy"),
            millis: Some(12),
        };
        audit.write(&rec).expect("write");
        audit.write(&rec).expect("write");
        let text = fs::read_to_string(audit.path()).expect("read");
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).expect("json line"))
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["tool"], "start_service");
        assert_eq!(lines[0]["error"], "port 80 is busy");
        assert_eq!(lines[0]["status"], "failed");

        // Past the limit the old log moves aside.
        fs::write(audit.path(), vec![b'x'; MAX_BYTES as usize]).expect("fill");
        audit.write(&rec).expect("write");
        assert_eq!(
            fs::read_to_string(audit.path())
                .expect("read")
                .lines()
                .count(),
            1
        );
        assert!(dir.path().join("logs").join("mcp-audit.log.1").exists());
    }

    #[test]
    fn concurrent_writers_lose_nothing() {
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("mcp-audit.log");
        // Full, so every writer sees a log to rotate.
        fs::write(&path, vec![b'x'; MAX_BYTES as usize]).expect("fill");
        let args = json!({});
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let audit = Audit::new(path.clone());
                let args = args.clone();
                std::thread::spawn(move || {
                    for _ in 0..20 {
                        let rec = Record {
                            at: 1,
                            tool: "status",
                            level: "read",
                            arguments: &args,
                            status: Status::Ok,
                            error: None,
                            millis: Some(1),
                        };
                        audit.write(&rec).expect("write under contention");
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().expect("writer");
        }
        let mut old = path.clone().into_os_string();
        old.push(".1");
        let rotated = fs::read_to_string(&old).expect("rotated log");
        let current = fs::read_to_string(&path).expect("log");
        let records = |t: &str| t.lines().filter(|l| l.starts_with('{')).count();
        assert_eq!(records(&rotated) + records(&current), 160);
    }
}
