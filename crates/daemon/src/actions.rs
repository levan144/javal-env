//! Module actions (`[[actions]]`): commands a plugin offers the user, such
//! as flushing a cache, run on demand from the app, the CLI or MCP.
//!
//! An action runs a program from the module's tool version (the running
//! service's version when it runs, else the newest installed) with the
//! manifest's arguments, `{input.<key>}` filled from checked inputs. It gets
//! the service's environment and runs in its state folder. There is no
//! shell: each argument is passed as one argument.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

use javal_env_core::module::{ActionDef, Launcher, Manifest, expand_arg, input_tags};
use javal_env_core::paths::Paths;
use javal_env_core::plugin::SettingValue;
use javal_env_core::resolve::find_program;
use javal_env_core::rpc::{ActionInfo, ActionResult, ModuleActions, RunActionParams};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tracing::info;

use crate::installer::InstallError;

type Result<T> = std::result::Result<T, InstallError>;
use crate::process::{Group, prepare_service};
use crate::supervisor::Supervisor;

/// Most output kept from an action (the end of it).
pub const MAX_OUTPUT: usize = 64 * 1024;

/// A module's actions.
pub fn list(paths: &Paths, module: &str) -> Result<ModuleActions> {
    let catalog = crate::modules::catalog(paths)?;
    let m = catalog
        .get(module)
        .map_err(|e| InstallError::NotFound(e.to_string()))?;
    Ok(ModuleActions {
        module: m.id.clone(),
        actions: m.actions.iter().map(|a| info_of(m, a)).collect(),
    })
}

fn info_of(m: &Manifest, a: &ActionDef) -> ActionInfo {
    let text =
        |t: &Option<javal_env_core::module::LocalText>| t.as_ref().map(|l| l.get("en").to_owned());
    ActionInfo {
        id: a.id.clone(),
        label: text(&a.label).unwrap_or_else(|| a.id.clone()),
        description: text(&a.description).unwrap_or_default(),
        inputs: a
            .inputs
            .iter()
            .map(|(k, d)| crate::plugins::setting_info(k, d, None))
            .collect(),
        confirm: text(&a.confirm),
        service: a.service_of(m).map(|s| s.name.clone()),
        requires_running: a.requires_running,
    }
}

/// Check the inputs: each known, each of its type; missing ones take their
/// defaults.
fn check_inputs(
    a: &ActionDef,
    given: &BTreeMap<String, Value>,
) -> Result<BTreeMap<String, SettingValue>> {
    if let Some(k) = given.keys().find(|k| !a.inputs.contains_key(*k)) {
        return Err(InstallError::Invalid(format!(
            "action `{}` has no input `{k}`{}",
            a.id,
            if a.inputs.is_empty() {
                String::new()
            } else {
                format!(
                    " (it has: {})",
                    a.inputs.keys().cloned().collect::<Vec<_>>().join(", ")
                )
            }
        )));
    }
    let mut out = BTreeMap::new();
    for (k, def) in &a.inputs {
        let raw = match given.get(k) {
            Some(v) => crate::plugins::from_json(k, v)?,
            None => def.default.clone(),
        };
        let v = def
            .check(&raw)
            .map_err(|e| InstallError::Invalid(format!("input `{k}`: {e}")))?;
        out.insert(k.clone(), v);
    }
    Ok(out)
}

/// Arguments with inputs, then paths, filled in.
pub fn fill_args(
    a: &ActionDef,
    inputs: &BTreeMap<String, SettingValue>,
    version_dir: &Path,
    state: &Path,
    logs: &Path,
) -> Vec<String> {
    a.args
        .iter()
        .map(|arg| {
            // Inputs go in last-to-first over the original text, so a value
            // that looks like a placeholder is never expanded again.
            let mut out = String::new();
            let mut rest = arg.as_str();
            for key in input_tags(arg) {
                let tag = format!("{{input.{key}}}");
                if let Some(at) = rest.find(&tag) {
                    out.push_str(&expand_arg(&rest[..at], version_dir, state, logs));
                    out.push_str(&inputs.get(key).map(ToString::to_string).unwrap_or_default());
                    rest = &rest[at + tag.len()..];
                }
            }
            out.push_str(&expand_arg(rest, version_dir, state, logs));
            out
        })
        .collect()
}

/// Run an action and wait for it (bounded by its timeout).
pub async fn run(paths: &Paths, sup: &Supervisor, p: RunActionParams) -> Result<ActionResult> {
    let catalog = crate::modules::catalog(paths)?;
    let m = catalog
        .get(&p.module)
        .map_err(|e| InstallError::NotFound(e.to_string()))?;
    let a = m.actions.iter().find(|a| a.id == p.action).ok_or_else(|| {
        InstallError::NotFound(format!(
            "{} has no action `{}`{}",
            m.name,
            p.action,
            if m.actions.is_empty() {
                String::new()
            } else {
                format!(
                    " (it has: {})",
                    m.actions
                        .iter()
                        .map(|a| a.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        ))
    })?;
    if !crate::services::enabled(paths)?.contains(&m.id) {
        return Err(InstallError::Disabled(format!(
            "module {} is off; turn it on with `jve enable {}`",
            m.name,
            m.short_name()
        )));
    }
    if a.confirm.is_some() && !p.confirmed {
        return Err(InstallError::Invalid(format!(
            "action `{}` asks for confirmation: {} (send `confirmed`, or `--yes` on the command line)",
            a.id,
            a.confirm.as_ref().map(|c| c.get("en")).unwrap_or_default()
        )));
    }
    let inputs = check_inputs(a, &p.inputs)?;
    let service = a.service_of(m);
    let running = match service {
        Some(s) => sup.active_spec(&s.name).await,
        None => None,
    };
    if a.requires_running && running.is_none() {
        return Err(InstallError::Invalid(format!(
            "action `{}` needs {} running; start it first",
            a.id,
            service.map_or("its service", |s| s.name.as_str())
        )));
    }
    let version_dir = match running.as_ref().and_then(|r| r.version_dir.clone()) {
        Some(dir) => dir,
        None => {
            let v = crate::services::highest_version(paths, &m.tool)?.ok_or_else(|| {
                InstallError::NotFound(format!(
                    "no version of {} is installed; try `jve install {}`",
                    m.name, m.tool
                ))
            })?;
            paths.versions_dir().join(&m.tool).join(v)
        }
    };
    let program = find_program(&version_dir, &a.binary, a.launcher).ok_or_else(|| {
        InstallError::NotFound(format!(
            "{} has no `{}` {}",
            version_dir.display(),
            a.binary,
            if a.launcher == Launcher::Script {
                "script"
            } else {
                "executable"
            }
        ))
    })?;
    let logs = paths.logs_dir();
    let state = match service {
        Some(s) => crate::services::state_dir(paths, &s.name),
        None => paths.data_dir().join("modules").join(&m.tool),
    };
    std::fs::create_dir_all(&state)
        .map_err(|e| InstallError::Failed(format!("creating {}: {e}", state.display())))?;
    let args = fill_args(a, &inputs, &version_dir, &state, &logs);
    crate::services::check_script_args(&a.id, a.launcher, &args)?;
    let env = service
        .map(|s| crate::services::service_env(s, &version_dir, &state, &logs))
        .unwrap_or_default();

    info!(module = %m.id, action = %a.id, "running action");
    let started = Instant::now();
    let mut cmd = tokio::process::Command::new(&program);
    cmd.args(&args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .current_dir(&state)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    prepare_service(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| InstallError::Failed(format!("starting {}: {e}", program.display())))?;
    // The whole tree, so a script's own children end on timeout too.
    let group = Group::adopt(&child, false)
        .map_err(|e| InstallError::Failed(format!("starting {}: {e}", program.display())))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let work = async {
        let (out, err, status) = tokio::join!(tail(stdout), tail(stderr), child.wait());
        (out, err, status)
    };
    let (out, err, status) = match tokio::time::timeout(a.timeout(), work).await {
        Ok(v) => v,
        Err(_) => {
            group.kill();
            return Err(InstallError::Failed(format!(
                "action `{}` did not finish within {} s and was stopped",
                a.id,
                a.timeout().as_secs()
            )));
        }
    };
    let status = status.map_err(|e| InstallError::Failed(format!("waiting for {}: {e}", a.id)))?;
    let (mut output, mut truncated) = (out.0, out.1 || err.1);
    output.extend_from_slice(&err.0);
    if output.len() > MAX_OUTPUT {
        output.drain(..output.len() - MAX_OUTPUT);
        truncated = true;
    }
    Ok(ActionResult {
        module: m.id.clone(),
        action: a.id.clone(),
        ok: status.success(),
        exit_code: status.code(),
        output: String::from_utf8_lossy(&output).into_owned(),
        truncated,
        millis: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

/// Read a stream to its end, keeping the last [`MAX_OUTPUT`] bytes.
async fn tail<R: tokio::io::AsyncRead + Unpin>(r: Option<R>) -> (Vec<u8>, bool) {
    let Some(mut r) = r else {
        return (Vec::new(), false);
    };
    let mut kept = Vec::new();
    let mut cut = false;
    let mut buf = [0u8; 8192];
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                kept.extend_from_slice(&buf[..n]);
                if kept.len() > MAX_OUTPUT {
                    kept.drain(..kept.len() - MAX_OUTPUT);
                    cut = true;
                }
            }
        }
    }
    (kept, cut)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_fill_once() {
        let m = Manifest::parse(
            "x.toml",
            r#"id = "com.example.kv"
name = "KV"
tool = "kv"
category = "cache"
[[services]]
name = "kv"
binary = "kv"
[[actions]]
id = "set"
binary = "kv-cli"
args = ["--dir={state}", "set", "{input.key}", "v={input.value}!"]
[actions.inputs.key]
type = "string"
default = ""
required = true
[actions.inputs.value]
type = "string"
default = "x"
"#,
        )
        .expect("manifest");
        let a = &m.actions[0];
        let given = BTreeMap::from([
            ("key".to_owned(), Value::String("{state}".into())),
            ("value".to_owned(), Value::String("a b".into())),
        ]);
        // Braces are refused in text inputs, like in settings.
        assert!(check_inputs(a, &given).is_err());
        let given = BTreeMap::from([("key".to_owned(), Value::String("user:1".into()))]);
        let inputs = check_inputs(a, &given).expect("inputs");
        let args = fill_args(
            a,
            &inputs,
            Path::new("/v"),
            Path::new("/state"),
            Path::new("/logs"),
        );
        assert_eq!(args, ["--dir=/state", "set", "user:1", "v=x!"]);
        assert!(
            check_inputs(a, &BTreeMap::new()).is_err(),
            "key is required"
        );
        let unknown = BTreeMap::from([("nope".to_owned(), Value::Bool(true))]);
        assert!(check_inputs(a, &unknown).is_err());
    }
}
