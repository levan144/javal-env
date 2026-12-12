//! `javal-envd`: the Javal Env background daemon.

#![forbid(unsafe_code)]

use std::path::PathBuf;

use anyhow::Context;
use clap::Parser;
use javal_env_core::ipc::{Endpoint, Listener};
use javal_env_core::paths::Paths;
use javal_env_daemon::{State, serve};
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

    let listener = Listener::bind(&endpoint).await?;
    let state = State::new(
        endpoint.to_string(),
        display(paths.data_dir().to_path_buf()),
    );

    let signal_state = state.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal_state.request_shutdown();
        }
    });

    serve(listener, state).await?;
    Ok(())
}

fn display(p: PathBuf) -> String {
    p.to_string_lossy().into_owned()
}
