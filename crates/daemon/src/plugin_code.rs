//! The hooks a plugin implements in its own code (`plugin.wasm`).
//!
//! The daemon asks for a hook and gets checked data back; the sandbox itself
//! is the `javal-env-wasm` crate, behind the `wasm` feature. A build without
//! it refuses plugins that bring code and runs all others.
//!
//! The code is compiled when it is used and dropped afterwards, so a plugin
//! costs nothing while its hooks are not running; `<data>/cache/wasm` keeps
//! the compiled form.

use std::collections::BTreeSet;
use std::path::Path;

use javal_env_core::module::{CodeHook, Manifest, ServiceTemplate};
use javal_env_core::paths::Paths;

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
/// values in `m`, and `render-files` makes usable files from them.
pub fn check_settings(paths: &Paths, dir: &Path, m: &Manifest) -> Result<()> {
    if has_hook(m, CodeHook::ValidateSettings) {
        sandbox::validate(paths, dir, m)?;
    }
    for t in &m.services {
        render(paths, dir, m, t, None)?;
    }
    Ok(())
}

/// The config files the `render-files` hook makes for service `t`, none
/// without the hook. What the code logs goes to `log`, or else to the
/// daemon's own log.
pub fn render(
    paths: &Paths,
    dir: &Path,
    m: &Manifest,
    t: &ServiceTemplate,
    log: Option<&Path>,
) -> Result<Vec<Generated>> {
    if !has_hook(m, CodeHook::RenderFiles) {
        return Ok(Vec::new());
    }
    let files = sandbox::render(paths, dir, m, &t.name, log)?;
    // Windows and macOS ignore case, so the same name twice is refused there
    // and here alike.
    let mut seen = BTreeSet::new();
    for f in &files {
        javal_env_core::plugin::check_generated(t, &f.dest, &f.text)?;
        if !seen.insert(f.dest.to_ascii_lowercase()) {
            return Err(InstallError::Invalid(format!(
                "{}: the plugin's code returned `{}` twice",
                m.name, f.dest
            )));
        }
    }
    Ok(files)
}

#[cfg(feature = "wasm")]
mod sandbox {
    use std::fs;
    use std::io::Write;
    use std::path::Path;

    use javal_env_core::module::{CodeHook, Manifest};
    use javal_env_core::paths::Paths;
    use javal_env_core::plugin::{CODE_FILE, MAX_CODE_BYTES, SettingKind, SettingValue};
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

    pub fn validate(paths: &Paths, dir: &Path, m: &Manifest) -> Result<()> {
        let call = load(paths, dir)?.validate_settings(&settings(m));
        finish(m, call, None)
    }

    pub fn render(
        paths: &Paths,
        dir: &Path,
        m: &Manifest,
        service: &str,
        log: Option<&Path>,
    ) -> Result<Vec<Generated>> {
        let call = load(paths, dir)?.render_files(service, &settings(m));
        let files = finish(m, call, log)?;
        Ok(files
            .into_iter()
            .map(|f| Generated {
                dest: f.path,
                text: f.content,
            })
            .collect())
    }

    fn settings(m: &Manifest) -> Vec<(String, SettingValue)> {
        m.values
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Keep what the call logged and turn its error into ours. Both are read
    /// by people and AI clients who may not see secrets, so those are blanked.
    fn finish<T>(m: &Manifest, call: Call<T>, log: Option<&Path>) -> Result<T> {
        let secrets = secrets(m);
        let lines: Vec<LogLine> = call
            .log
            .into_iter()
            .map(|l| LogLine {
                text: blank(&l.text, &secrets),
                ..l
            })
            .collect();
        write_log(m, &lines, log);
        call.result.map_err(|e| {
            let e = match e {
                CodeError::Refused(t) => CodeError::Refused(blank(&t, &secrets)),
                CodeError::Failed(t) => CodeError::Failed(blank(&t, &secrets)),
                CodeError::Invalid(t) => CodeError::Invalid(t),
            };
            match error(e) {
                InstallError::Invalid(t) => InstallError::Invalid(format!("{}: {t}", m.name)),
                InstallError::Failed(t) => InstallError::Failed(format!("{}: {t}", m.name)),
                other => other,
            }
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

    /// Values of secret settings, also inside lists, longest first so that
    /// one secret inside another does not leave a part behind.
    fn secrets(m: &Manifest) -> Vec<String> {
        let mut out = Vec::new();
        for (key, def) in &m.settings {
            match (def.kind, m.values.get(key)) {
                (SettingKind::Secret, Some(SettingValue::Str(s))) => out.push(s.clone()),
                (SettingKind::List, Some(SettingValue::List(items))) => {
                    for (field, d) in &def.fields {
                        if d.kind == SettingKind::Secret {
                            out.extend(
                                items
                                    .iter()
                                    .filter_map(|i| i.get(field))
                                    .map(ToString::to_string),
                            );
                        }
                    }
                }
                _ => {}
            }
        }
        out.retain(|s| !s.is_empty());
        out.sort_by_key(|s| std::cmp::Reverse(s.len()));
        out
    }

    fn blank(text: &str, secrets: &[String]) -> String {
        secrets
            .iter()
            .fold(text.to_owned(), |t, s| t.replace(s, "***"))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn secrets_are_blanked() {
            let secrets = ["hunter22".to_owned(), "hunter".to_owned()];
            assert_eq!(blank("hunter22 is not hunter", &secrets), "*** is not ***");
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

    pub fn validate(_: &Paths, _: &Path, _: &Manifest) -> Result<()> {
        missing()
    }

    pub fn render(
        _: &Paths,
        _: &Path,
        _: &Manifest,
        _: &str,
        _: Option<&Path>,
    ) -> Result<Vec<Generated>> {
        missing()
    }
}
