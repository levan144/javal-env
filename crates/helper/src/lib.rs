//! The helper service's request handling, kept free of Windows APIs so it
//! is tested on every platform.
//!
//! The service runs as LocalSystem because only administrators may write
//! the hosts file. It does exactly one thing: replace the calling user's
//! block of `.test` / `.localhost` names, all pointing at loopback. The
//! caller's identity comes from the pipe (the client process token), never
//! from the request.

#![deny(unsafe_code)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use javal_env_core::hosts::{self, HostsError};
use javal_env_core::rpc::{HostNames, Request, Response, RpcError, code, method};

/// Windows service name.
pub const SERVICE_NAME: &str = "JavalEnvHelper";
pub const SERVICE_DISPLAY_NAME: &str = "Javal Env Helper";
pub const SERVICE_DESCRIPTION: &str =
    "Maps Javal Env site names (.test, .localhost) to 127.0.0.1 in the hosts file.";

/// One writer at a time across all connections.
static WRITE: Mutex<()> = Mutex::new(());

/// The hosts file under a system folder (`C:\Windows\System32`).
pub fn hosts_path(system_dir: &Path) -> PathBuf {
    system_dir.join("drivers").join("etc").join("hosts")
}

/// Why a hosts change failed.
#[derive(Debug, thiserror::Error)]
pub enum HelperError {
    /// The request asked for something the helper never does.
    #[error(transparent)]
    Refused(#[from] HostsError),
    #[error("{} is not UTF-8 text; leaving it alone", .0.display())]
    NotUtf8(PathBuf),
    #[error("{what} {}: {source}", path.display())]
    Io {
        what: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
}

impl HelperError {
    fn io(what: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> Self {
        let path = path.to_path_buf();
        move |source| Self::Io { what, path, source }
    }

    /// JSON-RPC code: the caller's fault or the helper's.
    pub fn code(&self) -> i64 {
        match self {
            Self::Refused(_) => code::INVALID_PARAMS,
            Self::NotUtf8(_) | Self::Io { .. } => code::INTERNAL_ERROR,
        }
    }
}

fn read(path: &Path) -> Result<String, HelperError> {
    match fs::read(path) {
        Ok(bytes) => String::from_utf8(bytes).map_err(|_| HelperError::NotUtf8(path.into())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(HelperError::io("reading", path)(e)),
    }
}

/// Replace `path` with `text` without ever leaving it half written: the
/// new text goes to a temporary file in the same folder (so it inherits the
/// folder's permissions, like the stock hosts file) and is renamed over the
/// original. The previous content is kept as `hosts.javal-env.bak`. A
/// read-only hosts file stays read-only, and a file briefly held open by
/// another program (antivirus) is retried.
fn write(path: &Path, old: &str, text: &str) -> Result<(), HelperError> {
    if old == text {
        return Ok(());
    }
    let backup = path.with_extension("javal-env.bak");
    let read_only = match fs::metadata(path) {
        Ok(m) => {
            // `fs::copy` copies attributes too: a backup taken while the
            // hosts file was read-only would refuse the next copy.
            if backup.exists() {
                let _ = set_read_only(&backup, false);
            }
            fs::copy(path, &backup).map_err(HelperError::io("backing up", path))?;
            let _ = set_read_only(&backup, false);
            m.permissions().readonly()
        }
        Err(_) => false,
    };
    let tmp = path.with_extension("javal-env.tmp");
    let written = fs::File::create(&tmp).and_then(|mut f| {
        f.write_all(text.as_bytes())?;
        f.sync_all()
    });
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(HelperError::io("writing", &tmp)(e));
    }
    if read_only {
        // Replacing a read-only file is refused; put the flag back after.
        let _ = set_read_only(path, false);
    }
    let mut result = fs::rename(&tmp, path);
    for _ in 0..10 {
        match &result {
            Err(e)
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    || e.raw_os_error() == Some(32) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(100));
                result = fs::rename(&tmp, path);
            }
            _ => break,
        }
    }
    if read_only {
        let _ = set_read_only(path, true);
    }
    result.map_err(|e| {
        let _ = fs::remove_file(&tmp);
        HelperError::io("replacing", path)(e)
    })
}

fn set_read_only(path: &Path, on: bool) -> std::io::Result<()> {
    let mut perms = fs::metadata(path)?.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(on);
    fs::set_permissions(path, perms)
}

/// Replace `owner`'s block with `names`. Returns the names now mapped.
pub fn set_names(path: &Path, owner: &str, names: &[String]) -> Result<Vec<String>, HelperError> {
    let names = hosts::check_names(names)?;
    let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let old = read(path)?;
    let new = hosts::with_block(&old, owner, &names)?;
    write(path, &old, &new)?;
    Ok(names)
}

/// Remove every Javal Env block (uninstall).
pub fn remove_all(path: &Path) -> Result<(), HelperError> {
    let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let old = read(path)?;
    write(path, &old, &hosts::without_any_block(&old))
}

/// Answer one request from the user `owner` (a SID taken from the pipe).
pub fn handle(req: Request, owner: &str, path: &Path) -> Response {
    let fail = |e: HelperError| RpcError::new(e.code(), e.to_string());
    let result = match req.method.as_str() {
        method::HELPER_PING => Ok(serde_json::json!({ "version": javal_env_core::VERSION })),
        method::HELPER_GET_HOSTS => read(path)
            .map(|text| HostNames {
                names: hosts::names_of(&text, owner),
            })
            .map_err(fail)
            .and_then(to_value),
        method::HELPER_SET_HOSTS => match serde_json::from_value::<HostNames>(req.params) {
            Ok(p) => set_names(path, owner, &p.names)
                .map(|names| HostNames { names })
                .map_err(fail)
                .and_then(to_value),
            Err(e) => Err(RpcError::new(code::INVALID_PARAMS, e.to_string())),
        },
        other => Err(RpcError::new(
            code::METHOD_NOT_FOUND,
            format!("unknown method `{other}`"),
        )),
    };
    match result {
        Ok(v) => Response::ok(req.id, v),
        Err(e) => Response::err(Some(req.id), e),
    }
}

fn to_value<T: serde::Serialize>(v: T) -> Result<serde_json::Value, RpcError> {
    serde_json::to_value(v).map_err(|e| RpcError::new(code::INTERNAL_ERROR, e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ME: &str = "S-1-5-21-1-2-3-1001";
    const YOU: &str = "S-1-5-21-1-2-3-1002";

    fn call(path: &Path, owner: &str, m: &str, params: serde_json::Value) -> Response {
        handle(Request::new(1, m, params), owner, path)
    }

    #[test]
    fn set_get_and_refuse() {
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("hosts");
        fs::write(&path, "127.0.0.1 localhost\r\n").expect("hosts");

        let r = call(
            &path,
            ME,
            method::HELPER_SET_HOSTS,
            json!({"names": ["Shop.test"]}),
        );
        assert!(r.error.is_none(), "{r:?}");
        let r = call(
            &path,
            YOU,
            method::HELPER_SET_HOSTS,
            json!({"names": ["blog.test"]}),
        );
        assert!(r.error.is_none(), "{r:?}");
        let r = call(&path, ME, method::HELPER_GET_HOSTS, json!(null));
        let got: HostNames = serde_json::from_value(r.result.expect("names")).expect("json");
        assert_eq!(got.names, vec!["shop.test"]);

        let text = fs::read_to_string(&path).expect("read");
        assert!(text.starts_with("127.0.0.1 localhost\r\n"));
        assert!(text.contains("127.0.0.1 blog.test"));
        // The backup holds the content before the last change.
        let backup = fs::read_to_string(path.with_extension("javal-env.bak")).expect("backup");
        assert!(backup.contains("shop.test") && !backup.contains("blog.test"));
        assert!(!path.with_extension("javal-env.tmp").exists());

        // Real websites and injected lines are refused; the file is unchanged.
        for bad in ["google.com", "a.test\n127.0.0.1 google.com"] {
            let r = call(&path, ME, method::HELPER_SET_HOSTS, json!({"names": [bad]}));
            assert_eq!(r.error.expect("refused").code, code::INVALID_PARAMS);
        }
        assert_eq!(fs::read_to_string(&path).expect("read"), text);

        remove_all(&path).expect("remove");
        assert_eq!(
            fs::read_to_string(&path).expect("read"),
            "127.0.0.1 localhost\r\n"
        );
    }

    #[test]
    fn non_utf8_hosts_is_left_alone() {
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("hosts");
        fs::write(&path, [0xff, 0xfe, 0x00]).expect("hosts");
        let r = call(
            &path,
            ME,
            method::HELPER_SET_HOSTS,
            json!({"names": ["a.test"]}),
        );
        assert!(r.error.is_some());
        assert_eq!(fs::read(&path).expect("read"), [0xff, 0xfe, 0x00]);
    }

    #[test]
    fn unknown_method() {
        let dir = tempfile::tempdir().expect("tmp");
        let r = call(&dir.path().join("hosts"), ME, "nope", json!(null));
        assert_eq!(r.error.expect("err").code, code::METHOD_NOT_FOUND);
    }

    #[test]
    fn read_only_hosts_file_is_updated_twice_and_stays_read_only() {
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("hosts");
        fs::write(&path, "127.0.0.1 localhost\r\n").expect("hosts");
        set_read_only(&path, true).expect("read-only");
        set_names(&path, ME, &["a.test".to_owned()]).expect("first write");
        assert!(fs::metadata(&path).expect("meta").permissions().readonly());
        // The backup must not inherit the flag, or this second write fails.
        set_read_only(&path, false).expect("writable");
        set_names(&path, ME, &["b.test".to_owned()]).expect("second write");
        let text = fs::read_to_string(&path).expect("read");
        assert!(
            text.contains("b.test") && !text.contains("a.test"),
            "{text}"
        );
        let backup = path.with_extension("javal-env.bak");
        assert!(
            !fs::metadata(&backup)
                .expect("backup")
                .permissions()
                .readonly()
        );
    }
}
