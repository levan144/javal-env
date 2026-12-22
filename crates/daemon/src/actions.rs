//! Module actions (`[[actions]]`): commands a plugin offers the user, such
//! as flushing a cache, run on demand from the app, the CLI or MCP.
//!
//! An action runs a program from the module's tool version (the running
//! service's version when it runs, else the newest installed) with the
//! manifest's arguments, `{input.<key>}` filled from checked inputs. It gets
//! the service's environment and runs in its state folder. There is no
//! shell: each argument is passed as one argument. Actions with
//! `code = true` run the plugin's own code instead ([`crate::plugin_code`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use javal_env_core::module::{
    ActionDef, Launcher, Manifest, binds_everywhere, expand_arg, input_tags, is_script_safe_arg,
};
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
use crate::supervisor::ServiceSpec;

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
        requires_stopped: a.requires_stopped,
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
            // Left to right: the text between input tags gets its paths
            // expanded, input values are spliced in as they are, so a value
            // that looks like a placeholder is never expanded.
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

/// Folder that actions of a module without services run in.
pub fn module_dir(paths: &Paths, module_id: &str) -> PathBuf {
    paths.data_dir().join("modules").join(module_id)
}

/// Everything needed to start an action, worked out from files.
struct Prepared {
    module: String,
    action: ActionDef,
    program: PathBuf,
    args: Vec<String>,
    env: Vec<(String, String)>,
    cwd: PathBuf,
}

/// Find the module and action, and check what the caller sent.
fn find(
    paths: &Paths,
    p: &RunActionParams,
) -> Result<(Manifest, ActionDef, BTreeMap<String, SettingValue>)> {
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
            "action `{}` asks for confirmation: {} (send `confirmed`, or `--yes` on the \
             command line)",
            a.id,
            a.confirm.as_ref().map(|c| c.get("en")).unwrap_or_default()
        )));
    }
    let inputs = check_inputs(a, &p.inputs)?;
    if a.launcher == Launcher::Script {
        for (k, v) in &inputs {
            if !is_script_safe_arg(&v.to_string()) {
                return Err(InstallError::Invalid(format!(
                    "input `{k}` has a character a script cannot be given safely \
                     (% ! \" ^ & | < > ( ) or control characters)"
                )));
            }
        }
    }
    Ok((m.clone(), a.clone(), inputs))
}

/// The tool version an action uses.
fn version_dir_of(
    paths: &Paths,
    m: &Manifest,
    a: &ActionDef,
    running: Option<ServiceSpec>,
) -> Result<PathBuf> {
    let version = match (running.and_then(|r| r.version_dir), a.service_of(m)) {
        (Some(dir), _) => return Ok(dir),
        // The version the service would run (a database folder may need a
        // particular major).
        (None, Some(t)) => crate::services::service_version(paths, m, t)?,
        (None, None) => crate::services::highest_version(paths, &m.tool)?.ok_or_else(|| {
            InstallError::NotFound(format!(
                "no version of {} is installed; try `jve install {}`",
                m.name, m.tool
            ))
        })?,
    };
    Ok(paths.versions_dir().join(&m.tool).join(version))
}

/// Run an action the plugin's own code does. Blocks until it is done.
fn run_code(
    paths: &Paths,
    m: &Manifest,
    a: &ActionDef,
    inputs: &BTreeMap<String, SettingValue>,
    running: Option<ServiceSpec>,
) -> Result<ActionResult> {
    info!(module = %m.id, action = %a.id, "running action");
    let started = Instant::now();
    // Only programs need an installed version.
    let runs_programs = m.code.as_ref().is_some_and(|c| !c.programs.is_empty());
    let version_dir = if runs_programs {
        Some(version_dir_of(paths, m, a, running)?)
    } else {
        None
    };
    let result = crate::plugin_code::run_action(paths, m, a, inputs, version_dir.as_deref())?;
    let ok = result.is_ok();
    let (Ok(text) | Err(text)) = result;
    let mut output = text.into_bytes();
    let truncated = output.len() > MAX_OUTPUT;
    if truncated {
        output.drain(..output.len() - MAX_OUTPUT);
    }
    Ok(ActionResult {
        module: m.id.clone(),
        action: a.id.clone(),
        ok,
        exit_code: None,
        output: String::from_utf8_lossy(&output).into_owned(),
        truncated,
        millis: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

/// Pick the version, program, folder and arguments.
fn prepare(
    paths: &Paths,
    m: &Manifest,
    a: &ActionDef,
    inputs: &BTreeMap<String, SettingValue>,
    running: Option<ServiceSpec>,
) -> Result<Prepared> {
    let service = a.service_of(m);
    let version_dir = version_dir_of(paths, m, a, running)?;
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
    let cwd = match service {
        Some(s) => crate::services::state_dir(paths, &s.name),
        None => module_dir(paths, &m.id),
    };
    std::fs::create_dir_all(&cwd)
        .map_err(|e| InstallError::Failed(format!("creating {}: {e}", cwd.display())))?;
    let args = fill_args(a, inputs, &version_dir, &cwd, &logs);
    crate::services::check_script_args(&a.id, a.launcher, &args)?;
    if m.is_plugin()
        && let Some(arg) = args.iter().find(|x| binds_everywhere(x))
    {
        return Err(InstallError::Invalid(format!(
            "action `{}`: `{arg}` would listen on every network interface; plugins must use \
             127.0.0.1",
            a.id
        )));
    }
    let env = service
        .map(|s| crate::services::service_env(s, &version_dir, &cwd, &logs))
        .unwrap_or_default();
    Ok(Prepared {
        module: m.id.clone(),
        action: a.clone(),
        program,
        args,
        env,
        cwd,
    })
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| InstallError::Failed(format!("action task failed: {e}")))?
}

/// Run an action and wait for it (bounded by its timeout).
pub(crate) async fn run(state: &crate::State, p: RunActionParams) -> Result<ActionResult> {
    let (paths, sup) = (&state.paths, &state.supervisor);
    let found = {
        let paths = paths.clone();
        blocking(move || find(&paths, &p)).await?
    };
    let (m, a, inputs) = found;
    // A connection must not wake the service while the action needs it
    // stopped. Held until the action is done.
    let _asleep = match a.service_of(&m) {
        Some(s) if a.requires_stopped => Some(crate::ondemand::keep_asleep(state, &s.name).await),
        _ => None,
    };
    let running = match a.service_of(&m) {
        Some(s) => sup.active_spec(&s.name).await,
        None => None,
    };
    if a.requires_running && running.is_none() {
        return Err(InstallError::Invalid(format!(
            "action `{}` needs {} running; start it first",
            a.id,
            a.service_of(&m).map_or("its service", |s| s.name.as_str())
        )));
    }
    if a.requires_stopped && running.is_some() {
        return Err(InstallError::Invalid(format!(
            "action `{}` needs {} stopped; stop it first",
            a.id,
            a.service_of(&m).map_or("its service", |s| s.name.as_str())
        )));
    }
    if a.code {
        let paths = paths.clone();
        return blocking(move || run_code(&paths, &m, &a, &inputs, running)).await;
    }
    let job = {
        let paths = paths.clone();
        blocking(move || prepare(&paths, &m, &a, &inputs, running)).await?
    };
    execute(job).await
}

async fn execute(job: Prepared) -> Result<ActionResult> {
    let a = &job.action;
    info!(module = %job.module, action = %a.id, "running action");
    let started = Instant::now();
    let done = run_program(&job.program, &job.args, &job.env, &job.cwd, a.timeout())
        .await
        .map_err(|e| InstallError::Failed(format!("action `{}`: {e}", a.id)))?;
    let mut output = done.stdout;
    output.extend_from_slice(&done.stderr);
    let mut truncated = done.truncated;
    if output.len() > MAX_OUTPUT {
        output.drain(..output.len() - MAX_OUTPUT);
        truncated = true;
    }
    Ok(ActionResult {
        module: job.module.clone(),
        action: a.id.clone(),
        ok: done.status.success(),
        exit_code: done.status.code(),
        output: String::from_utf8_lossy(&output).into_owned(),
        truncated,
        millis: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

/// How a program ended and the last [`MAX_OUTPUT`] bytes of each stream.
pub(crate) struct Finished {
    pub status: std::process::ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
}

/// Ends a program and its children unless they finished: also when whoever
/// waits for them gives up.
struct EndOnDrop(Option<Group>);

impl Drop for EndOnDrop {
    fn drop(&mut self) {
        if let Some(g) = &self.0 {
            g.kill();
        }
    }
}

/// Run a program without a shell and wait for it, for `limit` at most.
pub(crate) async fn run_program(
    program: &Path,
    args: &[String],
    env: &[(String, String)],
    cwd: &Path,
    limit: std::time::Duration,
) -> std::result::Result<Finished, String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    prepare_service(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("starting {}: {e}", program.display()))?;
    // The whole tree, so a script's own children end on timeout too.
    let group =
        Group::adopt(&child, false).map_err(|e| format!("starting {}: {e}", program.display()))?;
    let mut group = EndOnDrop(Some(group));
    let out = Tail::default();
    let err = Tail::default();
    let readers = [
        child
            .stdout
            .take()
            .map(|r| tokio::spawn(out.clone().fill(r))),
        child
            .stderr
            .take()
            .map(|r| tokio::spawn(err.clone().fill(r))),
    ];
    let status = match tokio::time::timeout(limit, child.wait()).await {
        Ok(status) => status.map_err(|e| format!("waiting for {}: {e}", program.display()))?,
        Err(_) => {
            for r in readers.into_iter().flatten() {
                r.abort();
            }
            return Err(format!(
                "{} did not finish within {} s and was stopped",
                program.file_name().unwrap_or_default().to_string_lossy(),
                limit.as_secs()
            ));
        }
    };
    // A program it left running in the background may hold the pipes open:
    // take what came within a moment and stop reading.
    for r in readers.into_iter().flatten() {
        let abort = r.abort_handle();
        if tokio::time::timeout(PIPE_GRACE, r).await.is_err() {
            abort.abort();
        }
    }
    // What it left running on purpose is not ours to end here.
    let _finished = group.0.take();
    let (stdout, cut_out) = out.take();
    let (stderr, cut_err) = err.take();
    Ok(Finished {
        status,
        stdout,
        stderr,
        truncated: cut_out || cut_err,
    })
}

/// How long to keep reading output after the program exited.
const PIPE_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// The last [`MAX_OUTPUT`] bytes of a stream, shared with its reader task.
#[derive(Clone, Default)]
struct Tail(Arc<Mutex<(Vec<u8>, bool)>>);

impl Tail {
    async fn fill<R: tokio::io::AsyncRead + Unpin>(self, mut r: R) {
        let mut buf = [0u8; 8192];
        while let Ok(n) = r.read(&mut buf).await {
            if n == 0 {
                break;
            }
            let mut kept = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            kept.0.extend_from_slice(&buf[..n]);
            if kept.0.len() > MAX_OUTPUT {
                let extra = kept.0.len() - MAX_OUTPUT;
                kept.0.drain(..extra);
                kept.1 = true;
            }
        }
    }

    fn take(&self) -> (Vec<u8>, bool) {
        let mut kept = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *kept)
    }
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
