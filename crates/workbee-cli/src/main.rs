use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "workbee",
    version,
    about = "Lightweight single-binary Rust ACP/MCP swarm subagent harness"
)]
struct Cli {
    /// Run as the local Unix Domain Socket resource broker daemon.
    #[arg(long)]
    broker: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the thin Orchestrator MCP server over stdio.
    Mcp,
    /// Initialize WorkBee configuration and verify the target data directory.
    Init {
        /// Path to the external or local data directory.
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Run environment diagnostics (sandbox backend, git, rg, data_dir mountpoint).
    Doctor,
    /// Run bounded garbage collection on stale worktrees, spills, transcripts, and telemetry.
    Gc,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();

    if cli.broker {
        anyhow::bail!("workbee --broker is not implemented yet");
    }

    match cli.command {
        None => anyhow::bail!("ACP stdio mode is not implemented yet"),
        Some(Commands::Mcp) => anyhow::bail!("workbee mcp mode is not implemented yet"),
        Some(Commands::Init { data_dir: _ }) => {
            anyhow::bail!("workbee init is not implemented yet")
        }
        Some(Commands::Doctor) => anyhow::bail!("workbee doctor is not implemented yet"),
        Some(Commands::Gc) => anyhow::bail!("workbee gc is not implemented yet"),
    }
}
