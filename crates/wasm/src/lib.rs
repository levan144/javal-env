//! The sandbox for the code a plugin ships as `plugin.wasm`.
//!
//! A plugin's code is a WebAssembly component that exports the hooks of the
//! [`javal-env:plugin@1`](../wit/plugin.wit) interface. Each call gets a
//! fresh instance that sees nothing of this computer: no files, no network,
//! no environment variables and no programs. It is given the plugin's
//! settings, a log, the clock and random numbers, and hands back a value
//! that the caller checks like any other plugin input. Hooks that do things
//! ([`CodeHook::has_access`]) get exactly what [`Access`] names on top.
//!
//! Limits per call: [`MAX_MEMORY`] in total, a [`Budget`] of real time
//! (waiting included) and capped sizes for everything it returns or logs.
//!
//! Nothing stays around between calls. Compiling is the slow part, so
//! machine code is kept in a cache folder, which Wasmtime keys by content,
//! compiler settings and its own version and trims by size.

mod run;
mod stderr;

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use javal_env_core::module::CodeHook;
use javal_env_core::plugin::{Secrets, SettingValue};
use wasmtime::component::{Component, InstancePre, Linker};
use wasmtime::{Cache, CacheConfig, Config, Engine, Store};

use run::Sandbox;

/// Memory one call may use, over all its linear memories and tables.
pub const MAX_MEMORY: usize = 64 * 1024 * 1024;
/// Longest a call may take that only turns settings into an answer.
pub const TIME_LIMIT: Duration = Duration::from_secs(5);
/// The time for a call, counted from when this is made. Calls that belong
/// together share one, so many of them cannot add up to a long wait.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    limit: Duration,
    deadline: Instant,
}

impl Budget {
    pub fn new(limit: Duration) -> Self {
        Self {
            limit,
            deadline: Instant::now() + limit,
        }
    }

    pub fn left(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }
}

/// What a program that plugin code ran gave back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProgramOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// A program run that is under way. Dropping it must end the program.
pub type Running<'a> = Pin<Box<dyn Future<Output = Result<ProgramOutput, String>> + Send + 'a>>;

/// Runs programs for plugin code. It decides which ones the plugin may run.
pub trait Programs: Send + Sync {
    /// Run `program` and wait for it, for `limit` at most.
    fn run<'a>(&'a self, program: &'a str, args: &'a [String], limit: Duration) -> Running<'a>;
}

/// What a call may touch. The default is nothing.
#[derive(Clone, Default)]
pub struct Access {
    /// Seen as `/state`, to read and write.
    pub state: Option<PathBuf>,
    /// Seen as `/plugin`, read-only.
    pub plugin: Option<PathBuf>,
    /// Ports on 127.0.0.1 it may connect to.
    pub ports: Vec<u16>,
    pub programs: Option<Arc<dyn Programs>>,
}

impl std::fmt::Debug for Access {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Access")
            .field("state", &self.state)
            .field("plugin", &self.plugin)
            .field("ports", &self.ports)
            .finish_non_exhaustive()
    }
}

/// Most files one `render-files` call may return.
pub const MAX_FILES: usize = 200;
/// Most text all returned files may hold together.
pub const MAX_OUTPUT: usize = 4 * 1024 * 1024;
/// Most log lines kept per call; the rest are counted.
pub const MAX_LOG_LINES: usize = 200;

/// Bindings generated from `wit/plugin.wit`.
#[allow(missing_debug_implementations)]
mod bindings {
    wasmtime::component::bindgen!({
        path: "wit",
        world: "plugin",
        imports: { "javal-env:plugin/programs.run": async },
        exports: { default: async },
    });
}

use bindings::exports::javal_env::plugin as hooks;
use bindings::javal_env::plugin::types;

/// Why plugin code did not do its job.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CodeError {
    /// `plugin.wasm` cannot be used at all.
    #[error("plugin.wasm: {0}")]
    Invalid(String),
    /// The plugin answered with an error; the text is the plugin's own.
    #[error("{0}")]
    Refused(String),
    /// It did not finish within its [`Budget`].
    #[error("the plugin's code failed: it took longer than {0:?}")]
    TimedOut(Duration),
    /// It crashed, ran out of memory, or returned too much.
    #[error("the plugin's code failed: {0}")]
    Failed(String),
}

/// How serious a log line is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

impl std::fmt::Display for Level {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        })
    }
}

/// One message the plugin logged: a single line without control characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub level: Level,
    pub text: String,
}

/// A config file the plugin wants written. The path is not checked here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedFile {
    pub path: String,
    pub content: String,
}

/// What a call gave back, and what it logged on the way (also on failure).
#[derive(Debug)]
pub struct Call<T> {
    pub result: Result<T, CodeError>,
    pub log: Vec<LogLine>,
}

/// A plugin's compiled code, ready to be called.
pub struct PluginCode {
    engine: Engine,
    pre: InstancePre<Sandbox>,
    secrets: Secrets,
}

impl std::fmt::Debug for PluginCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginCode").finish_non_exhaustive()
    }
}

impl PluginCode {
    /// Compile `wasm`, or take it from `cache_dir` (an absolute path) when it
    /// was compiled before. Refuses code that asks for anything the sandbox
    /// does not offer. Runs nothing. Blocks, for seconds with large code.
    pub fn load(wasm: &[u8], cache_dir: &Path) -> Result<Self, CodeError> {
        let engine = engine(cache_dir)?;
        let component = Component::from_binary(&engine, wasm).map_err(|e| {
            CodeError::Invalid(format!(
                "not a WebAssembly component this build runs: {e:#}"
            ))
        })?;
        let mut linker = Linker::new(&engine);
        run::link(&mut linker).map_err(setup)?;
        let pre = linker.instantiate_pre(&component).map_err(|e| {
            CodeError::Invalid(format!("asks for something plugins do not get: {e:#}"))
        })?;
        Ok(Self {
            engine,
            pre,
            secrets: Secrets::default(),
        })
    }

    /// Blank these values in everything the code logs and in its errors.
    pub fn hiding(mut self, secrets: Secrets) -> Self {
        self.secrets = secrets;
        self
    }

    /// Check that the code exports a hook under its exact interface.
    pub fn check_hook(&self, hook: CodeHook) -> Result<(), CodeError> {
        match hook {
            CodeHook::RenderFiles => hooks::render::GuestIndices::new(&self.pre).map(|_| ()),
            CodeHook::ValidateSettings => hooks::validate::GuestIndices::new(&self.pre).map(|_| ()),
            CodeHook::BeforeStart => hooks::before_start::GuestIndices::new(&self.pre).map(|_| ()),
            CodeHook::AfterStop => hooks::after_stop::GuestIndices::new(&self.pre).map(|_| ()),
            CodeHook::Health => hooks::health::GuestIndices::new(&self.pre).map(|_| ()),
            CodeHook::RunAction => hooks::actions::GuestIndices::new(&self.pre).map(|_| ()),
        }
        .map_err(|e| no_hook(hook, &e))
    }

    /// Hook `render-files`: the config files for `service`.
    pub fn render_files(
        &self,
        service: &str,
        settings: &[(String, SettingValue)],
        budget: Budget,
    ) -> Call<Vec<GeneratedFile>> {
        let settings = settings_in(settings);
        let mut call = self.call(&Access::default(), budget, async |store| {
            let guest = hooks::render::GuestIndices::new(&self.pre)?;
            let instance = self.pre.instantiate_async(&mut *store).await?;
            guest
                .load(&mut *store, &instance)?
                .call_render_files(&mut *store, service, &settings)
                .await
        });
        call.result = call.result.and_then(check_files);
        Call {
            result: call.result.map(|files| {
                files
                    .into_iter()
                    .map(|f| GeneratedFile {
                        path: f.path,
                        content: f.content,
                    })
                    .collect()
            }),
            log: call.log,
        }
    }

    /// Hook `validate-settings`: whether these settings fit together.
    pub fn validate_settings(
        &self,
        settings: &[(String, SettingValue)],
        budget: Budget,
    ) -> Call<()> {
        let settings = settings_in(settings);
        self.call(&Access::default(), budget, async |store| {
            let guest = hooks::validate::GuestIndices::new(&self.pre)?;
            let instance = self.pre.instantiate_async(&mut *store).await?;
            guest
                .load(&mut *store, &instance)?
                .call_validate_settings(&mut *store, &settings)
                .await
        })
    }

    /// Hook `before-start`: prepare for `service` to start.
    pub fn before_start(
        &self,
        service: &str,
        settings: &[(String, SettingValue)],
        access: &Access,
        budget: Budget,
    ) -> Call<()> {
        let settings = settings_in(settings);
        self.call(access, budget, async |store| {
            let guest = hooks::before_start::GuestIndices::new(&self.pre)?;
            let instance = self.pre.instantiate_async(&mut *store).await?;
            guest
                .load(&mut *store, &instance)?
                .call_before_start(&mut *store, service, &settings)
                .await
        })
    }

    /// Hook `after-stop`: clean up after `service` ended.
    pub fn after_stop(
        &self,
        service: &str,
        settings: &[(String, SettingValue)],
        access: &Access,
        budget: Budget,
    ) -> Call<()> {
        let settings = settings_in(settings);
        self.call(access, budget, async |store| {
            let guest = hooks::after_stop::GuestIndices::new(&self.pre)?;
            let instance = self.pre.instantiate_async(&mut *store).await?;
            guest
                .load(&mut *store, &instance)?
                .call_after_stop(&mut *store, service, &settings)
                .await
        })
    }

    /// Hook `health`: whether `service` is ready; the error says why not.
    pub fn check_health(
        &self,
        service: &str,
        settings: &[(String, SettingValue)],
        access: &Access,
        budget: Budget,
    ) -> Call<()> {
        let settings = settings_in(settings);
        self.call(access, budget, async |store| {
            let guest = hooks::health::GuestIndices::new(&self.pre)?;
            let instance = self.pre.instantiate_async(&mut *store).await?;
            guest
                .load(&mut *store, &instance)?
                .call_check_health(&mut *store, service, &settings)
                .await
        })
    }

    /// Hook `run-action`: do action `id`. The inner result is the plugin's
    /// own, as it wrote it: the user asked for this text.
    pub fn run_action(
        &self,
        id: &str,
        service: Option<&str>,
        inputs: &[(String, SettingValue)],
        settings: &[(String, SettingValue)],
        access: &Access,
        budget: Budget,
    ) -> Call<Result<String, String>> {
        let (inputs, settings) = (settings_in(inputs), settings_in(settings));
        self.call(access, budget, async |store| {
            let guest = hooks::actions::GuestIndices::new(&self.pre)?;
            let instance = self.pre.instantiate_async(&mut *store).await?;
            guest
                .load(&mut *store, &instance)?
                .call_run_action(&mut *store, id, service, &inputs, &settings)
                .await
                .map(Ok)
        })
    }

    fn call<T: Send>(
        &self,
        access: &Access,
        budget: Budget,
        f: impl AsyncFnOnce(&mut Store<Sandbox>) -> wasmtime::Result<Result<T, String>> + Send,
    ) -> Call<T> {
        run::call(&self.engine, &self.secrets, access, budget, f)
    }
}

fn check_files(files: Vec<types::File>) -> Result<Vec<types::File>, CodeError> {
    if files.len() > MAX_FILES {
        return Err(CodeError::Failed(format!(
            "it returned {} files (at most {MAX_FILES})",
            files.len()
        )));
    }
    let total: usize = files.iter().map(|f| f.content.len()).sum();
    if total > MAX_OUTPUT {
        return Err(CodeError::Failed(format!(
            "its files hold more than {} MiB",
            MAX_OUTPUT / (1024 * 1024)
        )));
    }
    Ok(files)
}

fn setup(e: wasmtime::Error) -> CodeError {
    CodeError::Failed(format!("setting up the sandbox: {e:#}"))
}

fn no_hook(hook: CodeHook, e: &wasmtime::Error) -> CodeError {
    CodeError::Invalid(format!(
        "does not export the `{}` hook its plugin.toml lists: {e:#}",
        hook.name()
    ))
}

fn engine(cache_dir: &Path) -> Result<Engine, CodeError> {
    let mut cache = CacheConfig::new();
    cache.with_directory(cache_dir);
    let mut config = Config::new();
    config
        .cache(Some(Cache::new(cache).map_err(setup)?))
        .epoch_interruption(true);
    Engine::new(&config).map_err(setup)
}

fn settings_in(settings: &[(String, SettingValue)]) -> Vec<types::Setting> {
    settings
        .iter()
        .map(|(key, value)| types::Setting {
            key: key.clone(),
            value: match value {
                SettingValue::Bool(b) => types::Value::Flag(*b),
                SettingValue::Int(i) => types::Value::Number(*i),
                SettingValue::Str(s) => types::Value::Text(s.clone()),
                SettingValue::List(items) => types::Value::Items(
                    items
                        .iter()
                        .map(|item| item.iter().map(|(k, v)| (k.clone(), scalar(v))).collect())
                        .collect(),
                ),
            },
        })
        .collect()
}

fn scalar(v: &SettingValue) -> types::Scalar {
    match v {
        SettingValue::Bool(b) => types::Scalar::Flag(*b),
        SettingValue::Int(i) => types::Scalar::Number(*i),
        SettingValue::Str(s) => types::Scalar::Text(s.clone()),
        // Lists do not nest: `SettingDef` refuses it.
        SettingValue::List(_) => types::Scalar::Text(v.to_string()),
    }
}
