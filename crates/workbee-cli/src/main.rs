//! `workbee`: one executable, four modes.
//!
//! - no arguments: ACP v1 over stdio ([`serve::run_acp`]),
//! - `mcp`: Orchestrator MCP over stdio ([`serve::run_mcp`]),
//! - `--broker`: the local UDS resource broker daemon ([`broker_daemon::run`]),
//! - `init` / `doctor` / `gc`: operator commands.
//!
//! Every client mode reaches the broker through the same self-exec spawner, so the single
//! published binary is enough to run the whole swarm.

mod broker_daemon;
mod context;
mod doctor;
mod gc;
mod init;
mod serve;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "workbee",
    version,
    about = "Lightweight single-binary Rust ACP/MCP swarm subagent harness",
    long_about = "A headless ACP v1 agent and Orchestrator MCP server for dispatching concurrent \
                  subagents onto a shared local resource broker.\n\n\
                  Running `workbee` with no arguments serves ACP v1 over stdin/stdout; `workbee \
                  mcp` serves the four-tool orchestrator surface; both start the broker on demand \
                  by re-executing this same executable with `--broker`."
)]
struct Cli {
    /// Run as the local Unix Domain Socket resource broker daemon.
    ///
    /// Clients start this automatically; run it explicitly only to pre-warm the broker or to
    /// supervise it under a process manager.
    #[arg(long)]
    broker: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the thin Orchestrator MCP server over stdio.
    Mcp,
    /// Write config.toml and prepare the data directory.
    Init {
        /// Data directory to use instead of `~/.workbee`.
        ///
        /// Validated before anything is written: an unmounted `/Volumes/...` path fails instead of
        /// creating directories on the system disk.
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Replace an existing config.toml instead of refusing to touch it.
        #[arg(long)]
        force: bool,
    },
    /// Diagnose the host: sandbox backend, git, rg, config, and data directory.
    Doctor,
    /// Reclaim stale worktrees, spills, transcripts, and report telemetry rotation state.
    Gc,
}

fn main() -> ExitCode {
    // Logs must never share stdout with ACP or MCP JSON-RPC frames.
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    if cli.broker {
        return run_async(broker_daemon::run());
    }

    match cli.command {
        None => run_async(serve::run_acp()),
        Some(Commands::Mcp) => run_async(serve::run_mcp()),
        Some(Commands::Init { data_dir, force }) => init::run(data_dir, force),
        Some(Commands::Doctor) => doctor::run(),
        Some(Commands::Gc) => gc::run(),
    }
}

/// Runs one async mode on a multi-threaded runtime sized for the swarm ceilings.
fn run_async(mode: impl std::future::Future<Output = ExitCode>) -> ExitCode {
    match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(mode),
        Err(err) => {
            eprintln!("workbee: could not start the async runtime: {err}");
            ExitCode::FAILURE
        }
    }
}
