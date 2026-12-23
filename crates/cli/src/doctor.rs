//! `jve doctor`: what keeps this computer from serving the user's sites, in
//! one list. It asks what every client can ask, and looks at the terminal
//! it runs in, which the daemon cannot see. It changes and starts nothing.

use std::path::{Path, PathBuf};

use anyhow::bail;
use javal_env_core::config::Config;
use javal_env_core::ipc::{Endpoint, IpcError, connect};
use javal_env_core::launch::DaemonClient;
use javal_env_core::module::{SHIM_MAP_FILE, read_shim_map};
use javal_env_core::paths::Paths;
use javal_env_core::rpc::{
    HostsStatus, ProxyStatus, ServiceInfo, ServicesResult, SiteInfo, SitesResult, StatusResult,
    TlsStatus, method,
};
use javal_env_core::site::SERVERS;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// One thing that was looked at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub ok: bool,
    pub text: String,
    /// What to do about it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

fn ok(text: impl Into<String>) -> Check {
    Check {
        ok: true,
        text: text.into(),
        fix: None,
    }
}

fn bad(text: impl Into<String>, fix: impl Into<String>) -> Check {
    Check {
        ok: false,
        text: text.into(),
        fix: Some(fix.into()),
    }
}

/// A problem whose text says what to do, or that needs a closer look.
fn problem(text: impl Into<String>) -> Check {
    Check {
        ok: false,
        text: text.into(),
        fix: None,
    }
}

pub async fn run(paths: &Paths, endpoint: &Endpoint) -> anyhow::Result<Vec<Check>> {
    let mut list = vec![match Config::load(&paths.config_file()) {
        Ok(_) => ok("settings can be read"),
        Err(e) => problem(e.to_string().trim_end()),
    }];
    let path = std::env::var_os("PATH").unwrap_or_default();
    let folders: Vec<PathBuf> = std::env::split_paths(&path).collect();
    list.push(commands(&paths.shims_dir(), &folders));
    let mut c = match connect(endpoint).await {
        Ok(c) => c,
        Err(IpcError::NotRunning(_)) => {
            list.push(bad("the daemon is not running", "jve daemon start"));
            return Ok(list);
        }
        Err(e) => bail!("cannot reach the daemon: {e}"),
    };
    let status: StatusResult = c.call_as(method::STATUS, Value::Null).await?;
    list.push(daemon_version(&status, javal_env_core::VERSION));
    // Each part on its own: one that cannot be read is a finding, too.
    let mut running = Vec::new();
    match ask::<ServicesResult>(&mut c, method::SERVICES_LIST).await? {
        Ok(r) => {
            list.extend(services(&r.services));
            running = r.services;
        }
        Err(check) => list.push(check),
    }
    let mut served = Vec::new();
    match ask::<SitesResult>(&mut c, method::SITES_LIST).await? {
        Ok(r) => {
            list.extend(sites(&r.sites, &running));
            served = r.sites;
        }
        Err(check) => list.push(check),
    }
    match ask::<ProxyStatus>(&mut c, method::PROXY_STATUS).await? {
        Ok(p) => list.extend(proxy(&p, &served, &running)),
        Err(check) => list.push(check),
    }
    match ask::<HostsStatus>(&mut c, method::HOSTS_STATUS).await? {
        Ok(h) => list.extend(hosts(&h)),
        Err(check) => list.push(check),
    }
    match ask::<TlsStatus>(&mut c, method::TLS_STATUS).await? {
        Ok(t) => list.extend(https(&t)),
        Err(check) => list.push(check),
    }
    Ok(list)
}

async fn ask<T: DeserializeOwned>(
    c: &mut DaemonClient,
    method: &str,
) -> anyhow::Result<Result<T, Check>> {
    match c.call_as(method, Value::Null).await {
        Ok(r) => Ok(Ok(r)),
        Err(IpcError::Rpc(e)) => Ok(Err(problem(e.message))),
        // A daemon of another version, which is a finding of its own.
        Err(IpcError::Json(e)) => Ok(Err(problem(format!("{method}: unexpected reply: {e}")))),
        Err(e) => Err(e.into()),
    }
}

/// Whether `php` and the others mean the installed versions in this
/// terminal: their folder is on `PATH`, before other programs of the same
/// name.
fn commands(shims: &Path, folders: &[PathBuf]) -> Check {
    let Some(at) = folders.iter().position(|f| same(f, shims)) else {
        return bad(
            "`php` and the other commands do not work in this terminal yet",
            format!("add {} to PATH and open a new terminal", shims.display()),
        );
    };
    let names = read_shim_map(&shims.join(SHIM_MAP_FILE));
    let missing: Vec<&str> = names
        .keys()
        .map(String::as_str)
        .filter(|n| program(shims, n).is_none())
        .collect();
    if !missing.is_empty() {
        return bad(
            format!(
                "commands are missing from {}: {}",
                shims.display(),
                missing.join(", ")
            ),
            "jve daemon stop, then jve daemon start makes them again",
        );
    }
    let hidden: Vec<String> = names
        .keys()
        .filter_map(|n| folders[..at].iter().find_map(|f| program(f, n)))
        .map(|p| p.display().to_string())
        .collect();
    if hidden.is_empty() {
        ok("commands use the installed versions")
    } else {
        bad(
            format!("other programs come first on PATH: {}", hidden.join(", ")),
            format!("move {} to the front of PATH", shims.display()),
        )
    }
}

/// Whether both are the same folder, however they are written: Windows does
/// not tell upper case from lower case.
fn same(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// The program a terminal would start for `name` in `folder`.
fn program(folder: &Path, name: &str) -> Option<PathBuf> {
    let endings: &[&str] = if cfg!(windows) {
        &[".com", ".exe", ".bat", ".cmd"]
    } else {
        &[""]
    };
    endings
        .iter()
        .map(|e| folder.join(format!("{name}{e}")))
        .find(|p| p.is_file())
}

fn daemon_version(s: &StatusResult, mine: &str) -> Check {
    if s.version == mine {
        ok(format!("the daemon runs (version {mine})"))
    } else {
        bad(
            format!("the daemon is version {}, this is {mine}", s.version),
            "jve daemon stop, then jve daemon start",
        )
    }
}

fn services(list: &[ServiceInfo]) -> Vec<Check> {
    let mut out: Vec<Check> = list
        .iter()
        .filter(|s| s.module_enabled)
        .filter_map(|s| {
            let why = s.message.as_deref();
            if s.status == "failed" {
                let why = why.unwrap_or("its log says why");
                Some(bad(
                    format!("{} failed: {why}", s.name),
                    format!("jve logs {}", s.name),
                ))
            } else {
                // Should wake up by itself, but cannot.
                let stuck = s.on_demand.as_ref().is_some_and(|d| !d.active);
                (stuck && s.status != "running").then(|| {
                    let why = why.unwrap_or("no version is installed, or the front proxy is off");
                    bad(
                        format!("{} cannot start on demand: {why}", s.name),
                        format!("jve start {}", s.name),
                    )
                })
            }
        })
        .collect();
    if out.is_empty() {
        let running = list.iter().filter(|s| s.status == "running").count();
        out.push(ok(format!("no service has failed ({running} running)")));
    }
    out
}

fn sites(sites: &[SiteInfo], services: &[ServiceInfo]) -> Vec<Check> {
    let mut out: Vec<Check> = sites
        .iter()
        .filter(|s| !s.warnings.is_empty())
        .map(|s| problem(format!("{}: {}", s.domain, s.warnings.join("; "))))
        .collect();
    // One that is not installed is among the warnings above.
    for server in services
        .iter()
        .filter(|s| s.module_enabled && s.version.is_some() && s.status == "stopped")
    {
        let names: Vec<&str> = sites
            .iter()
            .filter(|s| s.proxy.is_none() && s.server == server.name)
            .map(|s| s.domain.as_str())
            .collect();
        if !names.is_empty() {
            out.push(bad(
                format!("{} is stopped and serves {}", server.name, names.join(", ")),
                format!("jve start {}", server.name),
            ));
        }
    }
    if out.is_empty() {
        out.push(ok(format!("sites are complete ({})", sites.len())));
    }
    out
}

/// Ports 80 and 443, which the front proxy answers for all sites.
fn proxy(p: &ProxyStatus, sites: &[SiteInfo], services: &[ServiceInfo]) -> Vec<Check> {
    let mut out: Vec<Check> = p.warnings.iter().map(problem).collect();
    // A sleeping web server is woken by requests to the proxy.
    let awaited = |s: &ServiceInfo| {
        SERVERS.contains(&s.name.as_str()) && matches!(s.status.as_str(), "running" | "sleeping")
    };
    let needed = sites
        .iter()
        .any(|s| s.proxy.is_some() || !s.routes.is_empty())
        || services.iter().any(awaited);
    if p.enabled && !p.running && needed {
        out.push(bad(
            "nothing answers for your sites on ports 80 and 443: the front proxy could not start",
            "close the program that uses port 80, then jve daemon stop and jve daemon start",
        ));
    }
    out
}

fn hosts(h: &HostsStatus) -> Option<Check> {
    // Browsers find `.localhost` on their own.
    let mut wanted = h.wanted.iter().filter(|n| n.ends_with(".test")).peekable();
    if !h.supported || wanted.peek().is_none() {
        return None;
    }
    let missing: Vec<&str> = wanted
        .filter(|n| !h.mapped.contains(n))
        .map(String::as_str)
        .collect();
    Some(if missing.is_empty() {
        ok("site names open in the browser")
    } else {
        let mut text = format!("these names do not open yet: {}", missing.join(", "));
        if h.helper && !h.warnings.is_empty() {
            text += &format!(" ({})", h.warnings.join("; "));
        }
        bad(
            text,
            if h.helper {
                "jve helper sync"
            } else {
                "jve helper install"
            },
        )
    })
}

fn https(t: &TlsStatus) -> Vec<Check> {
    let mut out: Vec<Check> = t.warnings.iter().map(problem).collect();
    match t.trusted {
        Some(true) => out.push(ok("browsers trust the local certificate")),
        // Nothing to trust before the first HTTPS site.
        Some(false) if t.exists => out.push(bad(
            "browsers warn about HTTPS on your sites",
            "jve tls trust",
        )),
        _ => {}
    }
    out
}

/// The list as text.
pub fn text(list: &[Check]) -> String {
    let mut out = String::new();
    for c in list {
        out += &format!("{} {}\n", if c.ok { "ok  " } else { "FIX " }, c.text);
        if let Some(fix) = &c.fix {
            out += &format!("     {fix}\n");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn exe(folder: &Path, name: &str) {
        std::fs::create_dir_all(folder).expect("folder");
        let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        std::fs::write(folder.join(file), "").expect("file");
    }

    #[test]
    fn commands_need_the_first_place_on_path() {
        let tmp = tempfile::tempdir().expect("tmp");
        let (shims, xampp) = (tmp.path().join("shims"), tmp.path().join("xampp"));
        exe(&shims, "php");
        std::fs::write(shims.join(SHIM_MAP_FILE), r#"{"php":{"tool":"php"}}"#).expect("map");
        exe(&xampp, "mysql");
        let c = commands(&shims, std::slice::from_ref(&xampp));
        assert!(!c.ok && c.fix.expect("fix").contains("add "));
        // Another program before them only matters under the same name.
        assert!(commands(&shims, &[xampp.clone(), shims.clone()]).ok);
        exe(&xampp, "php");
        let c = commands(&shims, &[xampp.clone(), shims.clone()]);
        assert!(!c.ok && c.text.contains("xampp"), "{c:?}");
        assert!(commands(&shims, &[shims.clone(), xampp]).ok);
        // Taken away, by a virus scanner for example.
        let map = r#"{"php":{"tool":"php"},"mysql":{"tool":"mariadb"}}"#;
        std::fs::write(shims.join(SHIM_MAP_FILE), map).expect("map");
        let c = commands(&shims, std::slice::from_ref(&shims));
        assert!(!c.ok && c.text.ends_with(": mysql"), "{c:?}");
    }

    fn service(status: &str, extra: Value) -> ServiceInfo {
        let mut v = json!({
            "name": "nginx", "module": "m", "module_enabled": true,
            "status": status, "ports": [80], "log": "",
        });
        for (k, x) in extra.as_object().expect("object") {
            v[k] = x.clone();
        }
        serde_json::from_value(v).expect("service")
    }

    #[test]
    fn failed_and_stuck_services_are_named() {
        let fine = [service("running", json!({})), service("stopped", json!({}))];
        let list = services(&fine);
        assert!(list.len() == 1 && list[0].ok && list[0].text.contains("1 running"));
        let failed = service("failed", json!({"message": "port 80 is in use by httpd"}));
        let asleep = json!({"on_demand": {"idle_minutes": 15, "active": false}});
        let list = services(&[failed, service("stopped", asleep)]);
        assert_eq!(list.len(), 2, "{list:?}");
        assert!(list[0].text.contains("httpd"));
        assert!(list[1].text.contains("on demand"));
        // A module that is off is not a problem.
        let off = service("failed", json!({"module_enabled": false}));
        assert!(services(&[off])[0].ok);
    }

    #[test]
    fn setup_steps_name_their_command() {
        let mut h = HostsStatus {
            supported: true,
            helper: false,
            wanted: vec!["a.test".into()],
            mapped: vec![],
            warnings: vec![],
        };
        let fix = |h: &HostsStatus| hosts(h).expect("check").fix;
        assert_eq!(fix(&h).as_deref(), Some("jve helper install"));
        h.helper = true;
        assert_eq!(fix(&h).as_deref(), Some("jve helper sync"));
        h.mapped = h.wanted.clone();
        assert_eq!(fix(&h), None);
        h.wanted = vec!["a.localhost".into()];
        assert_eq!(hosts(&h), None);
        h.wanted = vec!["b.test".into()];
        h.supported = false;
        assert_eq!(hosts(&h), None);

        let tls = |v: Value| serde_json::from_value::<TlsStatus>(v).expect("tls");
        assert!(https(&tls(json!({"ca_cert": "", "exists": true}))).is_empty());
        let t = tls(json!({"ca_cert": "", "exists": true, "trusted": false}));
        assert!(!https(&t)[0].ok);
        let t = tls(json!({"ca_cert": "", "exists": false, "trusted": false}));
        assert!(https(&t).is_empty());
        let t = tls(json!({"ca_cert": "", "exists": true, "warnings": ["broken key"]}));
        assert_eq!(https(&t)[0].text, "broken key");
    }

    #[test]
    fn sites_need_their_server_and_the_proxy() {
        let site = |v: Value| serde_json::from_value::<SiteInfo>(v).expect("site");
        let shop = [site(
            json!({"name": "shop", "domain": "shop.test", "url": ""}),
        )];
        let app = [site(
            json!({"name": "app", "domain": "app.test", "url": "", "proxy": 3000}),
        )];
        let stopped = [service("stopped", json!({"version": "1.30.9"}))];
        let list = sites(&shop, &stopped);
        assert_eq!(list[0].text, "nginx is stopped and serves shop.test");
        let on = [service("running", json!({"version": "1.30.9"}))];
        assert!(sites(&shop, &on)[0].ok && sites(&app, &stopped)[0].ok);

        let mut p: ProxyStatus =
            serde_json::from_value(json!({"enabled": true, "running": false})).expect("proxy");
        assert!(proxy(&p, &shop, &stopped).is_empty());
        assert_eq!(proxy(&p, &shop, &on).len(), 1);
        assert_eq!(proxy(&p, &app, &stopped).len(), 1);
        let asleep = [service("sleeping", json!({}))];
        assert_eq!(proxy(&p, &shop, &asleep).len(), 1);
        p.running = true;
        p.warnings.push("port 443 is in use by httpd".into());
        assert_eq!(proxy(&p, &shop, &on)[0].text, "port 443 is in use by httpd");
    }

    #[test]
    fn an_older_daemon_needs_a_restart() {
        let s = StatusResult {
            version: "0.1.0".into(),
            pid: 1,
            uptime_secs: 1,
            endpoint: String::new(),
            data_dir: String::new(),
        };
        assert!(daemon_version(&s, "0.1.0").ok);
        let c = daemon_version(&s, "0.2.0");
        assert_eq!(
            text(&[c]),
            "FIX  the daemon is version 0.1.0, this is 0.2.0\n     \
             jve daemon stop, then jve daemon start\n"
        );
    }
}
