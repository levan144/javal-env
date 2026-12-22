//! `javal-env-shim`: copied into the shims folder under each tool's name
//! (`php.exe`, `composer.exe`, `mysql.exe`, ...). It works out which
//! installed version the current folder wants and runs it with the same
//! arguments, stdin/stdout and exit code.
//!
//! Kept free of async runtimes and heavy dependencies so it starts fast.

use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use javal_env_core::module::{Catalog, read_shim_map, shim_map_path};
use javal_env_core::paths::Paths;
use javal_env_core::resolve::resolve_binary;
use javal_env_core::site::{PHP_DIR_ENV, pool_name};
use javal_env_core::version::Version;

const SELF_NAME: &str = "javal-env-shim";
/// Where PHP looks for `php.ini`, and for more files to read after it.
const INI_DIR: &str = "PHPRC";
const INI_SCAN_DIR: &str = "PHP_INI_SCAN_DIR";

fn main() -> ExitCode {
    let mut args = env::args_os();
    let argv0 = args.next().unwrap_or_default();
    let rest: Vec<OsString> = args.collect();

    let tool = match tool_name(&argv0) {
        Some(t) if t != SELF_NAME => t,
        _ => {
            eprintln!(
                "{SELF_NAME}: copy or link this file as the tool name (for example php{}) \
                 in the shims folder; it is not meant to be run directly",
                env::consts::EXE_SUFFIX
            );
            return ExitCode::from(2);
        }
    };

    match run(&tool, rest) {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("javal-env: {msg}");
            ExitCode::from(127)
        }
    }
}

fn tool_name(argv0: &OsString) -> Option<String> {
    Path::new(argv0)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
}

fn run(binary: &str, args: Vec<OsString>) -> Result<ExitCode, String> {
    let paths = Paths::from_env().map_err(|e| e.to_string())?;
    let cwd = env::current_dir().map_err(|e| format!("cannot read current folder: {e}"))?;
    // `mysqld` belongs to the `mysql` tool; the daemon writes this map when
    // it creates shims. Unlisted names are their own tool.
    let map = read_shim_map(&shim_map_path(&paths));
    let tool = match map.get(binary) {
        Some(t) => t.clone(),
        // Map missing or damaged: fall back to the built-in modules.
        None => Catalog::builtin()
            .ok()
            .and_then(|c| c.tool_for_binary(binary).map(str::to_owned))
            .unwrap_or_else(|| binary.to_owned()),
    };
    let resolved = resolve_binary(&paths, &cwd, &tool, binary).map_err(|e| e.to_string())?;
    let env = if tool == "php" {
        php_env(&paths, &resolved.version)
    } else {
        Vec::new()
    };
    platform::exec(&resolved.executable, args, env)
}

/// Let `php` use the settings and extensions its sites have. A `php.ini`
/// that someone else chose with these variables stays; ours is replaced,
/// because a script may start another PHP version. Programs PHP starts
/// itself inherit them.
fn php_env(paths: &Paths, version: &str) -> Vec<(&'static str, PathBuf)> {
    let Some(version) = Version::parse(version) else {
        return Vec::new();
    };
    let dir = paths.service_dir(&pool_name(&version));
    let services = dir.parent().unwrap_or(&dir);
    let free = |name| env::var_os(name).is_none_or(|v| Path::new(&v).starts_with(services));
    if !free(INI_DIR) || !free(INI_SCAN_DIR) || !dir.join("php.ini").is_file() {
        return Vec::new();
    }
    vec![
        (
            PHP_DIR_ENV,
            paths.versions_dir().join("php").join(version.to_string()),
        ),
        (INI_SCAN_DIR, dir.join("conf.d")),
        (INI_DIR, dir),
    ]
}

#[cfg(unix)]
mod platform {
    use std::ffi::OsString;
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, ExitCode};

    /// Replace this process with the real tool, so signals and exit codes
    /// behave exactly as if it was started directly.
    pub fn exec(
        exe: &Path,
        args: Vec<OsString>,
        env: Vec<(&str, PathBuf)>,
    ) -> Result<ExitCode, String> {
        let err = Command::new(exe).args(args).envs(env).exec();
        Err(format!("cannot run {}: {err}", exe.display()))
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use std::process::{Command, ExitCode};

    /// Windows has no exec: run the tool as a child sharing our console and
    /// pass its exit code through. Ctrl+C reaches the child directly, so the
    /// shim ignores it instead of dying first.
    pub fn exec(
        exe: &Path,
        args: Vec<OsString>,
        env: Vec<(&str, PathBuf)>,
    ) -> Result<ExitCode, String> {
        ignore_ctrl_c();
        let status = Command::new(exe)
            .args(args)
            .envs(env)
            .status()
            .map_err(|e| format!("cannot run {}: {e}", exe.display()))?;
        // Exit with the child's full 32-bit code; ExitCode would truncate it.
        std::process::exit(status.code().unwrap_or(1))
    }

    #[allow(unsafe_code)]
    fn ignore_ctrl_c() {
        // SAFETY: passing no handler with TRUE makes this process ignore
        // Ctrl+C; it has no other effect.
        unsafe {
            windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 1);
        }
    }
}
