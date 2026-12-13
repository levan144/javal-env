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

fn read(path: &Path) -> Result<String, String> {
    match fs::read(path) {
        Ok(bytes) => String::from_utf8(bytes)
            .map_err(|_| format!("{} is not UTF-8 text; leaving it alone", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("reading {}: {e}", path.display())),
    }
}

/// Replace `path` with `text` without ever leaving it half written: the
/// new text goes to a temporary file in the same folder (so it inherits the
/// folder's permissions, like the stock hosts file) and is renamed over the
/// original. The previous content is kept as `hosts.javal-env.bak`.
fn write(path: &Path, old: &str, text: &str) -> Result<(), String> {
    if old == text {
        return Ok(());
    }
    let backup = path.with_extension("javal-env.bak");
    if path.exists() {
        fs::copy(path, &backup).map_err(|e| format!("backing up {}: {e}", path.display()))?;
    }
    let tmp = path.with_extension("javal-env.tmp");
    let written = fs::File::create(&tmp).and_then(|mut f| {
        f.write_all(text.as_bytes())?;
        f.sync_all()
    });
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(format!("writing {}: {e}", tmp.display()));
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("replacing {}: {e}", path.display())
    })
}

/// Replace `owner`'s block with `names`. Returns the names now mapped.
pub fn set_names(path: &Path, owner: &str, names: &[String]) -> Result<Vec<String>, String> {
    let names = hosts::check_names(names).map_err(|e| e.to_string())?;
    let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let old = read(path)?;
    let new = hosts::with_block(&old, owner, &names).map_err(|e: HostsError| e.to_string())?;
    write(path, &old, &new)?;
    Ok(names)
}

/// Remove every Javal Env block (uninstall).
pub fn remove_all(path: &Path) -> Result<(), String> {
    let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let old = read(path)?;
    write(path, &old, &hosts::without_any_block(&old))
}

/// Answer one request from the user `owner` (a SID taken from the pipe).
pub fn handle(req: Request, owner: &str, path: &Path) -> Response {
    let result = match req.method.as_str() {
        method::HELPER_PING => Ok(serde_json::json!({ "version": javal_env_core::VERSION })),
        method::HELPER_GET_HOSTS => read(path)
            .map(|text| HostNames {
                names: hosts::names_of(&text, owner),
            })
            .map_err(|m| RpcError::new(code::INTERNAL_ERROR, m))
            .and_then(to_value),
        method::HELPER_SET_HOSTS => match serde_json::from_value::<HostNames>(req.params) {
            Ok(p) => set_names(path, owner, &p.names)
                .map(|names| HostNames { names })
                .map_err(|m| RpcError::new(code::INVALID_PARAMS, m))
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
}
