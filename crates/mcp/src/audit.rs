//! Audit log: one JSON line per tool call, so the user can see what an AI
//! agent did. Arguments are redacted before they are written.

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
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<&'a str>,
    pub millis: u128,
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

    /// Append one record. A record that cannot be written is reported to
    /// the caller, which fails the tool call: no unlogged actions.
    pub fn write(&self, record: &Record<'_>) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        if fs::metadata(&self.path).is_ok_and(|m| m.len() >= MAX_BYTES) {
            let mut old = self.path.clone().into_os_string();
            old.push(".1");
            fs::rename(&self.path, old)?;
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
            ok: false,
            error: Some("port 80 is busy"),
            millis: 12,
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
}
