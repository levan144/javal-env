//! `javal-env-shim`: copied into the shims folder under each tool's name
//! (`php.exe`, `composer.exe`, `mysql.exe`, ...). It works out which
//! installed version the current folder wants and runs it with the same
//! arguments, stdin/stdout and exit code.
//!
//! Kept free of async runtimes and heavy dependencies so it starts fast.

use std::env;
use std::ffi::OsString;
use std::path::Path;
use std::process::ExitCode;

use javal_env_core::paths::Paths;
use javal_env_core::resolve::resolve_command;
use javal_env_core::site::php_env;

const SELF_NAME: &str = "javal-env-shim";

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
    let command = resolve_command(&paths, &cwd, binary).map_err(|e| e.to_string())?;
    let (program, args) = match command.runner {
        // A script is the first argument of the program that runs it.
        Some(runner) => {
            let script = command.target.executable.into_os_string();
            (runner, std::iter::once(script).chain(args).collect())
        }
        None => (command.target, args),
    };
    let env = if program.tool == "php" {
        php_env(&paths, &program.version)
    } else {
        Vec::new()
    };
    platform::exec(&program.executable, args, env)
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
