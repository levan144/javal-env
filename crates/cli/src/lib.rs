//! The `javal-env` command line (also installed as `jve`).

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use javal_env_core::ipc::{Endpoint, IpcError, connect};
use javal_env_core::paths::Paths;
use javal_env_core::resolve::resolve_executable;
use javal_env_core::rpc::{StatusResult, method};
use serde_json::Value;

#[derive(Debug, Parser)]
#[command(
    name = "javal-env",
    version,
    about = "Javal Env: local development environment manager",
    after_help = "`jve` is a short alias for `javal-env`."
)]
struct Cli {
    /// Override the daemon endpoint (pipe name on Windows, socket path elsewhere).
    #[arg(long, global = true, env = "JAVAL_ENV_ENDPOINT")]
    endpoint: Option<String>,

    /// Print machine-readable JSON.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Manage the background daemon.
    Daemon {
        #[command(subcommand)]
        action: DaemonCmd,
    },
    /// Show where Javal Env keeps its files.
    Paths,
    /// Show which executable a tool resolves to in the current folder.
    Which {
        /// Tool name, e.g. `php` or `mysql`.
        tool: String,
    },
}

#[derive(Debug, Subcommand)]
enum DaemonCmd {
    /// Start the daemon in the background if it is not running.
    Start,
    /// Ask the daemon to exit.
    Stop,
    /// Show whether the daemon is running.
    Status,
}

/// Entry point shared by the `javal-env` and `jve` binaries.
pub fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(cli)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> anyhow::Result<ExitCode> {
    let paths = Paths::from_env()?;
    let endpoint = cli
        .endpoint
        .clone()
        .map(Endpoint::new)
        .unwrap_or_else(|| Endpoint::for_paths(&paths));

    match cli.command {
        Cmd::Paths => {
            let rows = [
                ("data", paths.data_dir().to_path_buf()),
                ("config", paths.config_dir().to_path_buf()),
                ("runtime", paths.runtime_dir().to_path_buf()),
                ("versions", paths.versions_dir()),
                ("shims", paths.shims_dir()),
                ("logs", paths.logs_dir()),
            ];
            if cli.json {
                let map: serde_json::Map<String, Value> = rows
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), Value::String(v.display().to_string())))
                    .collect();
                println!("{}", Value::Object(map));
            } else {
                for (k, v) in rows {
                    println!("{k:<9} {}", v.display());
                }
                println!("{:<9} {endpoint}", "endpoint");
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Which { tool } => {
            let cwd = std::env::current_dir()?;
            let r = resolve_executable(&paths, &cwd, &tool)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "tool": r.tool,
                        "version": r.version,
                        "executable": r.executable,
                        "requested_by": r.requested_by,
                    })
                );
            } else {
                println!("{}", r.executable.display());
                let why = r
                    .requested_by
                    .map(|p| format!("requested by {}", p.display()))
                    .unwrap_or_else(|| "highest installed version".into());
                eprintln!("{} {} ({why})", r.tool, r.version);
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Daemon { action } => daemon(action, &endpoint, cli.json).await,
    }
}

async fn daemon(action: DaemonCmd, endpoint: &Endpoint, json: bool) -> anyhow::Result<ExitCode> {
    match action {
        DaemonCmd::Status => match status(endpoint).await {
            Ok(s) => {
                print_status(&s, json);
                Ok(ExitCode::SUCCESS)
            }
            Err(IpcError::NotRunning(_)) => {
                if json {
                    println!("{}", serde_json::json!({ "running": false }));
                } else {
                    println!("daemon is not running");
                }
                Ok(ExitCode::from(3))
            }
            Err(e) => Err(e.into()),
        },
        DaemonCmd::Stop => match connect(endpoint).await {
            Ok(mut c) => {
                c.call(method::SHUTDOWN, Value::Null).await?;
                println!("daemon stopped");
                Ok(ExitCode::SUCCESS)
            }
            Err(IpcError::NotRunning(_)) => {
                println!("daemon is not running");
                Ok(ExitCode::SUCCESS)
            }
            Err(e) => Err(e.into()),
        },
        DaemonCmd::Start => {
            if let Ok(s) = status(endpoint).await {
                println!("daemon already running (pid {})", s.pid);
                return Ok(ExitCode::SUCCESS);
            }
            spawn_daemon(endpoint)?;
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match status(endpoint).await {
                    Ok(s) => {
                        print_status(&s, json);
                        return Ok(ExitCode::SUCCESS);
                    }
                    Err(IpcError::NotRunning(_)) if Instant::now() < deadline => {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Err(e) => bail!("daemon did not start: {e}"),
                }
            }
        }
    }
}

async fn status(endpoint: &Endpoint) -> Result<StatusResult, IpcError> {
    connect(endpoint)
        .await?
        .call_as(method::STATUS, Value::Null)
        .await
}

fn print_status(s: &StatusResult, json: bool) {
    if json {
        println!("{}", serde_json::json!({ "running": true, "status": s }));
    } else {
        println!(
            "daemon running: pid {}, version {}, up {}s\nendpoint {}",
            s.pid, s.version, s.uptime_secs, s.endpoint
        );
    }
}

/// Start `javal-envd` from the folder of the current executable, detached
/// from this console.
fn spawn_daemon(endpoint: &Endpoint) -> anyhow::Result<()> {
    let exe = daemon_path()?;
    let mut cmd = Command::new(&exe);
    cmd.arg("--endpoint")
        .arg(endpoint.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd.spawn()
        .with_context(|| format!("starting {}", exe.display()))?;
    Ok(())
}

fn daemon_path() -> anyhow::Result<PathBuf> {
    let me = std::env::current_exe().context("locating the current executable")?;
    let name = format!("javal-envd{}", std::env::consts::EXE_SUFFIX);
    let candidate = me.with_file_name(&name);
    if candidate.is_file() {
        Ok(candidate)
    } else {
        bail!("{name} not found next to {}", me.display())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }
}
