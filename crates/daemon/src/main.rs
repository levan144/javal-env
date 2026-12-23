//! `javal-envd`: the Javal Env background daemon.

#![forbid(unsafe_code)]

use anyhow::Context;
use clap::Parser;
use javal_env_core::ipc::{Endpoint, Listener};
use javal_env_core::launch;
use javal_env_core::paths::Paths;
use javal_env_daemon::{State, serve_with};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "javal-envd", version, about = "Javal Env background daemon")]
struct Args {
    /// Override the IPC endpoint (pipe name on Windows, socket path elsewhere).
    #[arg(long, env = "JAVAL_ENV_ENDPOINT")]
    endpoint: Option<String>,

    /// Log filter, e.g. `info` or `javal_env_daemon=debug`.
    #[arg(long, env = "JAVAL_ENV_LOG", default_value = "info")]
    log: String,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_new(&args.log).context("invalid --log filter")?)
        .with_writer(std::io::stderr)
        .init();

    // Two worker threads are plenty for IPC and process supervision and keep
    // idle memory low.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(run(args))
}

async fn run(args: Args) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    for dir in [paths.data_dir().to_path_buf(), paths.logs_dir()] {
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let endpoint = args
        .endpoint
        .map(Endpoint::new)
        .unwrap_or_else(|| Endpoint::for_paths(&paths));

    let mut listener = Listener::bind(&endpoint).await?;
    // Clients can connect from here on and get their answers once the last
    // daemon is gone. Held until this one has stopped its services.
    let mut early = Vec::new();
    let _data = {
        let hold = launch::hold_data(&paths);
        tokio::pin!(hold);
        let slow = tokio::time::sleep(std::time::Duration::from_secs(2));
        tokio::pin!(slow);
        let mut told = false;
        loop {
            tokio::select! {
                held = &mut hold => break held,
                Ok(client) = listener.accept() => early.push(client),
                () = &mut slow, if !told => {
                    told = true;
                    let pid = std::fs::read_to_string(paths.daemon_pid()).unwrap_or_default();
                    tracing::info!(pid, "waiting for the last daemon to stop its services");
                }
            }
        }
    }
    .with_context(|| format!("locking {}", paths.daemon_lock().display()))?;
    // Only the instance that owns the endpoint may clean up.
    javal_env_daemon::installer::sweep_tmp(&paths);
    let shim_exe = std::env::current_exe()
        .ok()
        .map(|me| me.with_file_name(format!("javal-env-shim{}", std::env::consts::EXE_SUFFIX)));
    let shim_exe = shim_exe.filter(|p| p.is_file());
    if shim_exe.is_none() {
        tracing::warn!("javal-env-shim not found next to the daemon; shims will not be created");
    }
    // Bring shims in line with config and installs (also refreshes them
    // after an upgrade of the shim itself).
    if let Err(e) = javal_env_daemon::modules::sync_shims(&paths, shim_exe.as_deref()) {
        tracing::warn!(error = %e, "could not update shims");
    }
    let state = State::new(endpoint.to_string(), paths, shim_exe);

    let signal_state = state.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal_state.request_shutdown();
        }
    });
    // `kill`, logout and service managers send SIGTERM or SIGHUP; stop the
    // services cleanly then too, so none outlive the daemon.
    #[cfg(unix)]
    for kind in [
        tokio::signal::unix::SignalKind::terminate(),
        tokio::signal::unix::SignalKind::hangup(),
    ] {
        let mut sig = tokio::signal::unix::signal(kind)?;
        let signal_state = state.clone();
        tokio::spawn(async move {
            if sig.recv().await.is_some() {
                signal_state.request_shutdown();
            }
        });
    }

    serve_with(listener, early, state).await?;
    Ok(())
}
