//! The hooks a plugin implements in its own code (`plugin.wasm`).
//!
//! The daemon asks for a hook and gets checked data back; the sandbox itself
//! is the `javal-env-wasm` crate, behind the `wasm` feature. A build without
//! it refuses plugins that bring code and runs all others.
//!
//! The code is compiled when it is used and dropped afterwards, so a plugin
//! costs nothing while its hooks are not running; `<data>/cache/wasm` keeps
//! the compiled form.

use std::path::Path;

use javal_env_core::module::{CodeHook, Manifest, ServiceTemplate};
use javal_env_core::paths::Paths;
use javal_env_core::plugin::{self, Secrets};

use crate::installer::InstallError;

type Result<T> = std::result::Result<T, InstallError>;

/// A checked config file for a service: `{state}/...` and its text, both
/// with path placeholders still in place.
#[derive(Debug, PartialEq, Eq)]
pub struct Generated {
    pub dest: String,
    pub text: String,
}

fn has_hook(m: &Manifest, hook: CodeHook) -> bool {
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
    let code = sandbox::Code::load(paths, dir, m)?;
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
    let files = sandbox::Code::load(paths, dir, m)?.render(&t.name, Some(log))?;
    check_files(m, t, &files)?;
    Ok(files)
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
    use std::fs;
    use std::io::Write;
    use std::path::Path;
    use std::time::Instant;

    use javal_env_core::module::{CodeHook, Manifest};
    use javal_env_core::paths::Paths;
    use javal_env_core::plugin::{CODE_FILE, MAX_CODE_BYTES, Secrets, SettingValue};
    use javal_env_wasm::{Call, CodeError, LogLine, PluginCode};
    use tracing::{info, warn};

    use super::{Generated, InstallError, Result};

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
            CodeError::Failed(_) => InstallError::Failed(e.to_string()),
        }
    }

    pub fn check(paths: &Paths, dir: &Path, hooks: &[CodeHook]) -> Result<()> {
        let code = load(paths, dir)?;
        hooks
            .iter()
            .try_for_each(|h| code.check_hook(*h).map_err(error))
    }

    /// A plugin's code with its settings, for calls that share one deadline.
    pub struct Code<'a> {
        code: PluginCode,
        m: &'a Manifest,
        settings: Vec<(String, SettingValue)>,
        deadline: Instant,
    }

    impl<'a> Code<'a> {
        /// The time starts here, after compiling.
        pub fn load(paths: &Paths, dir: &Path, m: &'a Manifest) -> Result<Self> {
            let code = load(paths, dir)?.hiding(Secrets::of(m));
            let settings = m.values.iter().map(|(k, v)| (k.clone(), v.clone()));
            Ok(Self {
                code,
                m,
                settings: settings.collect(),
                deadline: javal_env_wasm::deadline(),
            })
        }

        pub fn validate(&self) -> Result<()> {
            let call = self.code.validate_settings(&self.settings, self.deadline);
            finish(self.m, call, None)
        }

        pub fn render(&self, service: &str, log: Option<&Path>) -> Result<Vec<Generated>> {
            let call = self
                .code
                .render_files(service, &self.settings, self.deadline);
            let files = finish(self.m, call, log)?;
            Ok(files
                .into_iter()
                .map(|f| Generated {
                    dest: f.path,
                    text: f.content,
                })
                .collect())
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
}

#[cfg(not(feature = "wasm"))]
mod sandbox {
    use std::path::Path;

    use javal_env_core::module::{CodeHook, Manifest};
    use javal_env_core::paths::Paths;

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
    pub enum Code {}

    impl Code {
        pub fn load(_: &Paths, _: &Path, _: &Manifest) -> Result<Self> {
            missing()
        }

        pub fn validate(&self) -> Result<()> {
            match *self {}
        }

        pub fn render(&self, _: &str, _: Option<&Path>) -> Result<Vec<Generated>> {
            match *self {}
        }
    }
}
