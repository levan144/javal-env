//! The hooks a plugin implements in its own code (`plugin.wasm`).
//!
//! The daemon asks for a hook and gets checked data back; the sandbox itself
//! is the `javal-env-wasm` crate, behind the `wasm` feature. A build without
//! it refuses plugins that bring code and runs all others.
//!
//! The code is compiled when it is used and dropped afterwards, so a plugin
//! costs nothing while its hooks are not running; `<data>/cache/wasm` keeps
//! the compiled form.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use javal_env_core::module::{ActionDef, CodeHook, Manifest, Origin, ServiceTemplate};
use javal_env_core::paths::Paths;
use javal_env_core::plugin::{self, Secrets, SettingValue};

use crate::installer::InstallError;
use crate::supervisor::AfterStop;

type Result<T> = std::result::Result<T, InstallError>;

/// A checked config file for a service: `{state}/...` and its text, both
/// with path placeholders still in place.
#[derive(Debug, PartialEq, Eq)]
pub struct Generated {
    pub dest: String,
    pub text: String,
}

/// Whether the plugin implements `hook` in its own code.
pub fn has_hook(m: &Manifest, hook: CodeHook) -> bool {
    m.code.as_ref().is_some_and(|c| c.hooks.contains(&hook))
}

/// Before an install: the code in `dir` compiles, asks for nothing the
/// sandbox lacks and exports the hooks the manifest lists. Runs nothing.
pub fn check(paths: &Paths, dir: &Path, m: &Manifest) -> Result<()> {
    match &m.code {
        Some(code) => sandbox::check(paths, dir, &code.hooks),
        None => Ok(()),
    }
}

/// Before settings are saved: the `validate-settings` hook accepts the
/// values in `m`, and `render-files` makes usable files from them. All of it
/// together gets the time of one call, since other changes wait for it.
pub fn check_settings(paths: &Paths, dir: &Path, m: &Manifest) -> Result<()> {
    let render = has_hook(m, CodeHook::RenderFiles);
    let validate = has_hook(m, CodeHook::ValidateSettings);
    if !render && !validate {
        return Ok(());
    }
    let code = sandbox::Code::load(paths, dir, m)?.with(quick());
    if validate {
        code.validate()?;
    }
    if render {
        for t in &m.services {
            check_files(m, t, &code.render(&t.name, None)?)?;
        }
    }
    Ok(())
}

/// The config files the `render-files` hook makes for service `t`, none
/// without the hook. What the code logs goes to `log`.
pub fn render(
    paths: &Paths,
    dir: &Path,
    m: &Manifest,
    t: &ServiceTemplate,
    log: &Path,
) -> Result<Vec<Generated>> {
    if !has_hook(m, CodeHook::RenderFiles) {
        return Ok(Vec::new());
    }
    let files = sandbox::Code::load(paths, dir, m)?
        .with(quick())
        .render(&t.name, Some(log))?;
    check_files(m, t, &files)?;
    Ok(files)
}

/// Time for hooks that only turn settings into an answer.
const QUICK_LIMIT: Duration = Duration::from_secs(5);
const BEFORE_START_LIMIT: Duration = Duration::from_secs(60);
const AFTER_STOP_LIMIT: Duration = Duration::from_secs(10);
/// How long a start waits for the `health` hook to be content.
const HEALTHY_WITHIN: Duration = Duration::from_secs(15);

/// What a hook runs with.
struct Call<'a> {
    limit: Duration,
    /// Its files, programs and ports; `None` for the hooks without access.
    place: Option<Place<'a>>,
}

struct Place<'a> {
    paths: &'a Paths,
    m: &'a Manifest,
    /// The service it is about; none for actions of a plugin without any.
    service: Option<&'a ServiceTemplate>,
    /// Where its programs come from.
    version_dir: Option<&'a Path>,
}

fn quick() -> Call<'static> {
    Call {
        limit: QUICK_LIMIT,
        place: None,
    }
}

/// The plugin's code, with access to service `t`.
fn load_for<'a>(
    paths: &'a Paths,
    m: &'a Manifest,
    service: Option<&'a ServiceTemplate>,
    version_dir: Option<&'a Path>,
    limit: Duration,
) -> Result<sandbox::Code<'a>> {
    let Origin::Plugin { dir, .. } = &m.origin else {
        return Err(InstallError::Failed(format!("{} is not a plugin", m.name)));
    };
    sandbox::Code::load(paths, dir, m)?.open(Call {
        limit,
        place: Some(Place {
            paths,
            m,
            service,
            version_dir,
        }),
    })
}

/// What the `before-start` hook of a service may do with its ports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preparation {
    /// It has no such hook.
    None,
    /// It cannot reach them: no programs and no connections.
    Files,
    /// It may run a program that listens on them, or connect to one.
    Ports,
}

/// What service `name` does before it starts.
pub fn preparation(paths: &Paths, name: &str) -> Result<Preparation> {
    let catalog = crate::modules::catalog(paths)?;
    let code = catalog
        .service(name)
        .filter(|(m, _)| has_hook(m, CodeHook::BeforeStart))
        .and_then(|(m, _)| m.code.as_ref());
    Ok(match code {
        None => Preparation::None,
        Some(c) if c.programs.is_empty() && !c.connect => Preparation::Files,
        Some(_) => Preparation::Ports,
    })
}

/// Hook `before-start` of service `name`, when its plugin has it.
pub fn before_start(paths: &Paths, name: &str, version_dir: &Path) -> Result<()> {
    let catalog = crate::modules::catalog(paths)?;
    let Some((m, t)) = catalog
        .service(name)
        .filter(|(m, _)| has_hook(m, CodeHook::BeforeStart))
    else {
        return Ok(());
    };
    load_for(paths, m, Some(t), Some(version_dir), BEFORE_START_LIMIT)?
        .before_start(name, &crate::services::log_path(paths, name))
}

/// Hook `after-stop` of service `t`, when the plugin has it, with the
/// settings of now: they may change while the service runs. The service is
/// down either way, so a problem is only logged, also in the service's log.
pub fn after_stop(
    paths: &Paths,
    m: &Manifest,
    t: &ServiceTemplate,
    version_dir: Option<&Path>,
) -> Option<AfterStop> {
    if !has_hook(m, CodeHook::AfterStop) {
        return None;
    }
    let (paths, m, t) = (paths.clone(), m.clone(), t.clone());
    let version_dir = version_dir.map(Path::to_path_buf);
    Some(AfterStop::new(move || {
        let log = crate::services::log_path(&paths, &t.name);
        let done = load_for(
            &paths,
            &m,
            Some(&t),
            version_dir.as_deref(),
            AFTER_STOP_LIMIT,
        )
        .and_then(|code| code.after_stop(&t.name, &log));
        if let Err(e) = done {
            tracing::warn!(service = %t.name, error = %e, "the after-stop hook failed");
            sandbox::note(&log, &format!("after-stop failed: {e}"));
        }
    }))
}

/// Ask the `health` hook of service `name`, when its plugin has one, until
/// it is content, `running` says the service is gone or the time is up.
/// Returns what it still waits for.
pub fn wait_healthy(
    paths: &Paths,
    name: &str,
    version_dir: Option<&Path>,
    running: &dyn Fn() -> bool,
) -> Option<String> {
    let asked = crate::modules::catalog(paths).and_then(|catalog| {
        let Some((m, t)) = catalog
            .service(name)
            .filter(|(m, _)| has_hook(m, CodeHook::Health))
        else {
            return Ok(());
        };
        load_for(paths, m, Some(t), version_dir, HEALTHY_WITHIN)?.wait_healthy(
            name,
            &crate::services::log_path(paths, name),
            running,
        )
    });
    asked.err().map(|e| format!("it is not ready: {e}"))
}

/// Hook `run-action`: what the plugin answers, good or bad.
pub fn run_action(
    paths: &Paths,
    m: &Manifest,
    a: &ActionDef,
    inputs: &BTreeMap<String, SettingValue>,
    version_dir: Option<&Path>,
) -> Result<std::result::Result<String, String>> {
    let service = a.service_of(m);
    let log = service.map(|s| crate::services::log_path(paths, &s.name));
    load_for(paths, m, service, version_dir, a.timeout())?.run_action(
        &a.id,
        service.map(|s| s.name.as_str()),
        inputs,
        log.as_deref(),
    )
}

fn check_files(m: &Manifest, t: &ServiceTemplate, files: &[Generated]) -> Result<()> {
    // The messages quote paths and text the code made, maybe from secrets.
    let refuse = |why: &str| {
        let why = Secrets::of(m).one_line(why, 500);
        Err(InstallError::Invalid(format!("{}: {why}", m.name)))
    };
    for (i, f) in files.iter().enumerate() {
        if let Err(e) = plugin::check_generated(t, &f.dest, &f.text) {
            return refuse(&e.0);
        }
        if let Some(other) = files[..i]
            .iter()
            .find(|o| plugin::paths_clash(&o.dest, &f.dest))
        {
            return refuse(&format!(
                "the plugin's code returned both `{}` and `{}`, which cannot exist together",
                other.dest, f.dest
            ));
        }
    }
    Ok(())
}

#[cfg(feature = "wasm")]
mod sandbox {
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use javal_env_core::module::{
        CodeHook, Launcher, Manifest, Origin, binds_everywhere, expand_arg,
    };
    use javal_env_core::paths::Paths;
    use javal_env_core::plugin::{CODE_FILE, MAX_CODE_BYTES, Secrets, SettingValue};
    use javal_env_core::resolve::find_program;
    use javal_env_wasm::{
        Access, Budget, Call, CodeError, LogLine, PluginCode, ProgramOutput, Programs, Running,
    };
    use tracing::{info, warn};

    use super::{Generated, InstallError, Place, Result};

    fn load(paths: &Paths, dir: &Path) -> Result<PluginCode> {
        let file = dir.join(CODE_FILE);
        let failed =
            |e: std::io::Error| InstallError::Failed(format!("reading {}: {e}", file.display()));
        let size = fs::metadata(&file).map_err(failed)?.len();
        if size > MAX_CODE_BYTES {
            return Err(InstallError::Invalid(format!(
                "{} is larger than {} MiB",
                file.display(),
                MAX_CODE_BYTES / (1024 * 1024)
            )));
        }
        let wasm = fs::read(&file).map_err(failed)?;
        PluginCode::load(&wasm, &paths.code_cache_dir()).map_err(error)
    }

    fn error(e: CodeError) -> InstallError {
        match e {
            CodeError::Invalid(_) | CodeError::Refused(_) => InstallError::Invalid(e.to_string()),
            CodeError::TimedOut(_) | CodeError::Failed(_) => InstallError::Failed(e.to_string()),
        }
    }

    pub fn check(paths: &Paths, dir: &Path, hooks: &[CodeHook]) -> Result<()> {
        let code = load(paths, dir)?;
        hooks
            .iter()
            .try_for_each(|h| code.check_hook(*h).map_err(error))
    }

    /// Pause between two questions to the `health` hook.
    const HEALTH_INTERVAL: Duration = Duration::from_millis(250);

    /// A plugin's code with its settings and what it may touch.
    pub struct Code<'a> {
        code: PluginCode,
        m: &'a Manifest,
        settings: Vec<(String, SettingValue)>,
        access: Access,
        budget: Budget,
    }

    impl<'a> Code<'a> {
        pub fn load(paths: &Paths, dir: &Path, m: &'a Manifest) -> Result<Self> {
            Ok(Self {
                code: load(paths, dir)?.hiding(Secrets::of(m)),
                m,
                settings: pairs(&m.values),
                access: Access::default(),
                budget: Budget::new(Duration::ZERO),
            })
        }

        /// Start the time that all following calls share. Compiling is over
        /// by now and does not count.
        pub fn with(mut self, call: super::Call<'_>) -> Self {
            self.budget = Budget::new(call.limit);
            self
        }

        /// [`Code::with`], and open the folders the call may use.
        pub fn open(mut self, call: super::Call<'_>) -> Result<Self> {
            if let Some(place) = &call.place {
                self.access = access(place)?;
            }
            Ok(self.with(call))
        }

        pub fn validate(&self) -> Result<()> {
            let call = self.code.validate_settings(&self.settings, self.budget);
            finish(self.m, call, None)
        }

        pub fn render(&self, service: &str, log: Option<&Path>) -> Result<Vec<Generated>> {
            let call = self.code.render_files(service, &self.settings, self.budget);
            let files = finish(self.m, call, log)?;
            Ok(files
                .into_iter()
                .map(|f| Generated {
                    dest: f.path,
                    text: f.content,
                })
                .collect())
        }

        pub fn before_start(&self, service: &str, log: &Path) -> Result<()> {
            let call = self
                .code
                .before_start(service, &self.settings, &self.access, self.budget);
            finish(self.m, call, Some(log))
        }

        pub fn after_stop(&self, service: &str, log: &Path) -> Result<()> {
            let call = self
                .code
                .after_stop(service, &self.settings, &self.access, self.budget);
            finish(self.m, call, Some(log))
        }

        pub fn wait_healthy(
            &self,
            service: &str,
            log: &Path,
            running: &dyn Fn() -> bool,
        ) -> Result<()> {
            let call = until_ready(self.budget, running, |budget| {
                self.code
                    .check_health(service, &self.settings, &self.access, budget)
            });
            finish(self.m, call, Some(log))
        }

        pub fn run_action(
            &self,
            id: &str,
            service: Option<&str>,
            inputs: &BTreeMap<String, SettingValue>,
            log: Option<&Path>,
        ) -> Result<std::result::Result<String, String>> {
            let call = self.code.run_action(
                id,
                service,
                &pairs(inputs),
                &self.settings,
                &self.access,
                self.budget,
            );
            finish(self.m, call, log)
        }
    }

    /// Ask again until the answer is yes, the code crashes, `running` says the
    /// service is gone or `all` is over. Returns the last useful answer: a
    /// reason from the plugin rather than a try that was cut short.
    fn until_ready(
        all: Budget,
        running: &dyn Fn() -> bool,
        mut ask: impl FnMut(Budget) -> Call<()>,
    ) -> Call<()> {
        let mut last: Option<Call<()>> = None;
        loop {
            let call = ask(Budget::new(all.left().min(javal_env_wasm::TIME_LIMIT)));
            match call.result {
                Err(CodeError::Refused(_)) => last = Some(call),
                Err(CodeError::TimedOut(_)) if last.is_some() => {}
                Err(CodeError::TimedOut(_)) => last = Some(call),
                // Ready, or crashed: that will not get better.
                _ => return call,
            }
            if all.left() <= HEALTH_INTERVAL || !running() {
                return last.expect("set above in every case");
            }
            std::thread::sleep(HEALTH_INTERVAL);
        }
    }

    fn pairs(values: &BTreeMap<String, SettingValue>) -> Vec<(String, SettingValue)> {
        values.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    /// The service's folder, the plugin's own, and what `[code]` asks for.
    fn access(p: &Place<'_>) -> Result<Access> {
        let state = match p.service {
            Some(t) => crate::services::state_dir(p.paths, &t.name),
            None => crate::actions::module_dir(p.paths, &p.m.id),
        };
        fs::create_dir_all(&state)
            .map_err(|e| InstallError::Failed(format!("creating {}: {e}", state.display())))?;
        let code = p.m.code.as_ref();
        let ports = if code.is_some_and(|c| c.connect) {
            p.m.services.iter().flat_map(|s| s.ports.clone()).collect()
        } else {
            Vec::new()
        };
        let allowed = code.map(|c| c.programs.clone()).unwrap_or_default();
        let logs = p.paths.logs_dir();
        let env = match (p.service, p.version_dir) {
            (Some(t), Some(v)) => crate::services::service_env(t, v, &state, &logs),
            _ => Vec::new(),
        };
        let programs = Runner {
            allowed,
            version_dir: p.version_dir.map(Path::to_path_buf),
            state: state.clone(),
            logs,
            env,
        };
        Ok(Access {
            state: Some(state),
            plugin: match &p.m.origin {
                Origin::Plugin { dir, .. } => Some(dir.clone()),
                Origin::Builtin => None,
            },
            ports,
            programs: Some(Arc::new(programs)),
        })
    }

    /// Runs the programs `[code]` lists, from the service's tool version,
    /// under the rules actions follow.
    struct Runner {
        allowed: Vec<String>,
        version_dir: Option<PathBuf>,
        state: PathBuf,
        logs: PathBuf,
        env: Vec<(String, String)>,
    }

    impl Runner {
        fn command(
            &self,
            name: &str,
            args: &[String],
        ) -> std::result::Result<(PathBuf, Vec<String>), String> {
            if !self.allowed.iter().any(|a| a == name) {
                return Err(format!(
                    "`{name}` is not one of the `programs` that [code] lists"
                ));
            }
            let dir = self
                .version_dir
                .as_deref()
                .ok_or("no version is installed")?;
            let find = |l| find_program(dir, name, l).map(|p| (p, l));
            let (program, launcher) = find(Launcher::Exe)
                .or_else(|| find(Launcher::Script))
                .ok_or_else(|| format!("{} has no program `{name}`", dir.display()))?;
            let args: Vec<String> = args
                .iter()
                .map(|a| expand_arg(a, dir, &self.state, &self.logs))
                .collect();
            crate::services::check_script_args(name, launcher, &args).map_err(|e| e.to_string())?;
            if let Some(a) = args.iter().find(|a| binds_everywhere(a)) {
                return Err(format!(
                    "`{a}` would listen on every network interface; use 127.0.0.1"
                ));
            }
            if args.iter().any(|a| a.contains('\0')) {
                return Err("an argument holds a zero byte".to_owned());
            }
            Ok((program, args))
        }
    }

    impl Programs for Runner {
        fn run<'a>(&'a self, name: &'a str, args: &'a [String], limit: Duration) -> Running<'a> {
            Box::pin(async move {
                let (program, args) = self.command(name, args)?;
                let done =
                    crate::actions::run_program(&program, &args, &self.env, &self.state, limit)
                        .await?;
                Ok(ProgramOutput {
                    exit_code: done.status.code(),
                    stdout: String::from_utf8_lossy(&done.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&done.stderr).into_owned(),
                })
            })
        }
    }

    /// Add a line to a service's log.
    pub fn note(log: &Path, text: &str) {
        let added = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .and_then(|mut f| writeln!(f, "[plugin] {text}"));
        if let Err(e) = added {
            warn!(path = %log.display(), error = %e, "could not write to a service log");
        }
    }

    /// Keep what the call logged and turn its error into ours. Secrets are
    /// already blanked in both: AI clients that may not see them read these.
    fn finish<T>(m: &Manifest, call: Call<T>, log: Option<&Path>) -> Result<T> {
        write_log(m, &call.log, log);
        call.result.map_err(|e| match error(e) {
            InstallError::Invalid(t) => InstallError::Invalid(format!("{}: {t}", m.name)),
            InstallError::Failed(t) => InstallError::Failed(format!("{}: {t}", m.name)),
            other => other,
        })
    }

    fn write_log(m: &Manifest, lines: &[LogLine], log: Option<&Path>) {
        let Some(path) = log else {
            for l in lines {
                info!(plugin = %m.id, level = %l.level, "{}", l.text);
            }
            return;
        };
        if lines.is_empty() {
            return;
        }
        let text: String = lines
            .iter()
            .map(|l| format!("[plugin] {}: {}\n", l.level, l.text))
            .collect();
        let written = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut f| f.write_all(text.as_bytes()));
        if let Err(e) = written {
            warn!(plugin = %m.id, path = %path.display(), error = %e, "could not log what plugin code said");
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn answer(result: std::result::Result<(), CodeError>) -> Call<()> {
            Call {
                result,
                log: Vec::new(),
            }
        }

        #[test]
        fn readiness_is_asked_for_until_there_is_an_answer() {
            let loading = || Err(CodeError::Refused("still loading".to_owned()));
            let cut_off = || Err(CodeError::TimedOut(Duration::from_secs(5)));
            let ask = |millis, running: bool, answers: &dyn Fn(usize) -> Call<()>| {
                let mut asked = 0;
                let all = Budget::new(Duration::from_millis(millis));
                let call = until_ready(all, &|| running, |_| {
                    asked += 1;
                    answers(asked)
                });
                (call.result, asked)
            };
            // One slow answer does not end it.
            let slow_first = |n| answer(if n == 1 { cut_off() } else { Ok(()) });
            assert_eq!(ask(5000, true, &slow_first), (Ok(()), 2));
            // The plugin's reason is kept over a last try that was cut short.
            let slow_last = |n| answer(if n == 1 { loading() } else { cut_off() });
            assert_eq!(ask(600, true, &slow_last).0, loading());
            // No use asking about a service that is gone, or a broken plugin.
            assert_eq!(ask(5000, false, &|_| answer(loading())), (loading(), 1));
            let crash = || Err(CodeError::Failed("oops".to_owned()));
            assert_eq!(ask(5000, true, &|_| answer(crash())), (crash(), 1));
        }
    }
}

#[cfg(not(feature = "wasm"))]
mod sandbox {
    use std::collections::BTreeMap;
    use std::path::Path;

    use javal_env_core::module::{CodeHook, Manifest};
    use javal_env_core::paths::Paths;
    use javal_env_core::plugin::SettingValue;

    use super::{Generated, InstallError, Result};

    fn missing<T>() -> Result<T> {
        Err(InstallError::Invalid(
            "the plugin brings its own code, which this build of Javal Env cannot run".to_owned(),
        ))
    }

    pub fn check(_: &Paths, _: &Path, _: &[CodeHook]) -> Result<()> {
        missing()
    }

    /// Never made: loading always fails.
    pub struct Code<'a>(#[allow(dead_code)] &'a ());

    impl Code<'_> {
        pub fn load(_: &Paths, _: &Path, _: &Manifest) -> Result<Self> {
            missing()
        }

        pub fn with(self, call: super::Call<'_>) -> Self {
            let _ = (call.limit, call.place);
            self
        }

        pub fn open(self, call: super::Call<'_>) -> Result<Self> {
            if let Some(p) = &call.place {
                let _ = (p.paths, p.m, p.service, p.version_dir);
            }
            Ok(self.with(call))
        }

        pub fn validate(&self) -> Result<()> {
            missing()
        }

        pub fn render(&self, _: &str, _: Option<&Path>) -> Result<Vec<Generated>> {
            missing()
        }

        pub fn before_start(&self, _: &str, _: &Path) -> Result<()> {
            missing()
        }

        pub fn after_stop(&self, _: &str, _: &Path) -> Result<()> {
            missing()
        }

        pub fn wait_healthy(&self, _: &str, _: &Path, _: &dyn Fn() -> bool) -> Result<()> {
            missing()
        }

        pub fn run_action(
            &self,
            _: &str,
            _: Option<&str>,
            _: &BTreeMap<String, SettingValue>,
            _: Option<&Path>,
        ) -> Result<std::result::Result<String, String>> {
            missing()
        }
    }

    pub fn note(_: &Path, _: &str) {}
}
