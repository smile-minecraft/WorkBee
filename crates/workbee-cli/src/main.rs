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

use clap::{Parser, Subcommand, ValueEnum};
use tracing_subscriber::EnvFilter;
use workbee_acp::AcpOverrides;
use workbee_core::PolicyProfile;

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

    /// ACP mode only: profile a session starts with when `session/new` names none.
    ///
    /// Overrides `[acp] default_profile` in config.toml (default `scout`, fail closed).
    #[arg(long, value_enum, env = "WORKBEE_DEFAULT_PROFILE")]
    default_profile: Option<ProfileFlag>,

    /// ACP mode only: highest profile any session of this process may reach.
    ///
    /// Bounds `--default-profile`, `_meta.workbee.profile`, and `session/set_config_option`.
    /// Pass `scout` to register a strictly read-only agent. Overrides `[acp] max_profile` in
    /// config.toml (default `editor`).
    #[arg(long, value_enum, env = "WORKBEE_MAX_PROFILE")]
    max_profile: Option<ProfileFlag>,

    /// ACP mode only: lock `editor` writes to the session `cwd` when no `scopePaths` are given.
    ///
    /// Overrides `[acp] scope_to_cwd` in config.toml; `--scope-to-cwd=false` turns it off.
    #[arg(
        long,
        env = "WORKBEE_SCOPE_TO_CWD",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    scope_to_cwd: Option<bool>,

    /// ACP mode only: keep the `editor` worktree after each turn so the caller can merge it.
    ///
    /// The turn's final message names the worktree, branch, and changed files. Retained
    /// worktrees are reclaimed after `stale_worktree_ttl_mins`. Overrides `[acp] keep_worktree`
    /// in config.toml; `--keep-worktree=false` turns it off.
    #[arg(
        long,
        env = "WORKBEE_KEEP_WORKTREE",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    keep_worktree: Option<bool>,

    #[command(subcommand)]
    command: Option<Commands>,
}

/// Policy profile accepted on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ProfileFlag {
    /// Read-only workspace access and read-only presets.
    Scout,
    /// Read-only workspace access plus allowlisted verification presets.
    Verifier,
    /// Isolated git worktree writes inside `scopePaths`.
    Editor,
}

impl From<ProfileFlag> for PolicyProfile {
    fn from(value: ProfileFlag) -> Self {
        match value {
            ProfileFlag::Scout => PolicyProfile::Scout,
            ProfileFlag::Verifier => PolicyProfile::Verifier,
            ProfileFlag::Editor => PolicyProfile::Editor,
        }
    }
}

impl Cli {
    /// ACP launch flags; each one overrides the matching `[acp]` key of config.toml.
    fn acp_overrides(&self) -> AcpOverrides {
        AcpOverrides {
            default_profile: self.default_profile.map(Into::into),
            max_profile: self.max_profile.map(Into::into),
            scope_to_cwd: self.scope_to_cwd,
            keep_worktree: self.keep_worktree,
        }
    }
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
        None => run_async(serve::run_acp(cli.acp_overrides())),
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

#[cfg(test)]
mod tests {
    use super::*;
    use workbee_acp::AcpDefaults;
    use workbee_core::AcpConfig;

    fn resolve(args: &[&str], config: &AcpConfig) -> Result<AcpDefaults, String> {
        let cli = Cli::try_parse_from(args).map_err(|err| err.to_string())?;
        AcpDefaults::resolve(config, cli.acp_overrides()).map_err(|err| err.to_string())
    }

    #[test]
    fn acp_flags_default_to_fail_closed_scout_with_an_editor_ceiling() {
        let defaults = resolve(&["workbee"], &AcpConfig::default()).expect("defaults");
        assert_eq!(defaults, AcpDefaults::default());
        assert_eq!(defaults.default_profile(), PolicyProfile::Scout);
        assert_eq!(defaults.max_profile(), PolicyProfile::Editor);
        assert!(!defaults.scope_to_cwd());
        assert!(!defaults.keep_worktree());
    }

    #[test]
    fn acp_flags_parse_profiles_scope_lock_and_worktree_retention() {
        let defaults = resolve(
            &[
                "workbee",
                "--default-profile",
                "verifier",
                "--max-profile",
                "verifier",
                "--scope-to-cwd",
                "--keep-worktree",
            ],
            &AcpConfig::default(),
        )
        .expect("defaults");
        assert_eq!(defaults.default_profile(), PolicyProfile::Verifier);
        assert_eq!(defaults.max_profile(), PolicyProfile::Verifier);
        assert!(defaults.scope_to_cwd());
        assert!(defaults.keep_worktree());
    }

    #[test]
    fn config_file_supplies_defaults_that_flags_override() {
        let config = AcpConfig {
            default_profile: PolicyProfile::Editor,
            max_profile: PolicyProfile::Editor,
            scope_to_cwd: true,
            keep_worktree: true,
        };
        let from_config = resolve(&["workbee"], &config).expect("defaults");
        assert_eq!(from_config.default_profile(), PolicyProfile::Editor);
        assert!(from_config.scope_to_cwd());
        assert!(from_config.keep_worktree());

        let overridden = resolve(
            &[
                "workbee",
                "--max-profile",
                "scout",
                "--default-profile",
                "scout",
                "--scope-to-cwd=false",
                "--keep-worktree=false",
            ],
            &config,
        )
        .expect("defaults");
        assert_eq!(overridden.default_profile(), PolicyProfile::Scout);
        assert_eq!(overridden.max_profile(), PolicyProfile::Scout);
        assert!(!overridden.scope_to_cwd());
        assert!(!overridden.keep_worktree());
    }

    #[test]
    fn a_default_profile_above_the_ceiling_is_rejected() {
        let err = resolve(
            &[
                "workbee",
                "--default-profile",
                "editor",
                "--max-profile",
                "scout",
            ],
            &AcpConfig::default(),
        )
        .expect_err("must be rejected");
        assert!(err.contains("--max-profile"), "{err}");

        let config = AcpConfig {
            default_profile: PolicyProfile::Editor,
            ..AcpConfig::default()
        };
        let err = resolve(&["workbee", "--max-profile", "verifier"], &config)
            .expect_err("a flag ceiling also bounds the config default");
        assert!(err.contains("[acp]"), "{err}");
    }

    #[test]
    fn unknown_profiles_are_rejected_by_the_parser() {
        assert!(Cli::try_parse_from(["workbee", "--default-profile", "admin"]).is_err());
    }
}
