//! `workbee`: one executable for agents and for the operator.
//!
//! - no arguments: ACP v1 over stdio ([`serve::run_acp`]),
//! - `mcp`: Orchestrator MCP over stdio ([`serve::run_mcp`]),
//! - `--broker`: the local UDS resource broker daemon ([`broker_daemon::run`]),
//! - operator commands: `status` (TUI), `ps`, `run`, `cancel`, `logs`, `broker`, `config`,
//!   `worktrees`, `transcripts`, `inspect`, `usage`, `init`, `doctor`, `gc`, `completions`.
//!
//! Every client mode reaches the broker through the same self-exec spawner, so the single
//! published binary is enough to run the whole swarm.

mod bench;
mod broker_daemon;
mod connect;
mod context;
mod doctor;
mod files;
mod gc;
mod init;
mod inspect;
mod logging;
mod ops;
mod serve;
mod status;
mod tui;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use workbee_acp::AcpOverrides;
use workbee_core::PolicyProfile;

#[derive(Debug, Parser)]
#[command(
    name = "workbee",
    version,
    about = "Lightweight single-binary Rust ACP/MCP swarm subagent harness",
    long_about = "An ACP v1 agent and Orchestrator MCP server for dispatching concurrent \
                  subagents onto a shared local resource broker, plus the commands to run, \
                  watch and manage that swarm.\n\n\
                  Running `workbee` with no arguments serves ACP v1 over stdin/stdout; `workbee \
                  mcp` serves the four-tool orchestrator surface; both start the broker on demand \
                  by re-executing this same executable with `--broker`. `workbee status` shows \
                  which orchestrator summoned which bees and what each one is working on."
)]
struct Cli {
    /// Run as the local Unix Domain Socket resource broker daemon.
    ///
    /// Clients start this automatically; run it explicitly only to pre-warm the broker or to
    /// supervise it under a process manager.
    #[arg(long)]
    broker: bool,

    /// ACP mode only: whether a session starts read-only when `session/new` names none.
    ///
    /// Overrides `[acp] default_read_only` in config.toml (default `true`, fail-closed).
    /// `--default-read-only=false` starts read-write sessions instead.
    #[arg(
        long,
        env = "WORKBEE_DEFAULT_READ_ONLY",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    default_read_only: Option<bool>,

    /// ACP mode only: refuse read-write sessions from this process entirely.
    ///
    /// A read-write request is rejected, and the `readOnly` config option is not advertised.
    /// Overrides `[acp] require_read_only` in config.toml.
    #[arg(long, env = "WORKBEE_REQUIRE_READ_ONLY")]
    require_read_only: bool,

    /// ACP mode only: deprecated alias of `--default-read-only`.
    ///
    /// `scout` and `verifier` mean read-only, `editor` means read-write. Prefer
    /// `--default-read-only`; this flag keeps existing registrations working.
    #[arg(long, value_enum, env = "WORKBEE_DEFAULT_PROFILE")]
    default_profile: Option<ProfileFlag>,

    /// ACP mode only: deprecated alias of `--require-read-only`.
    ///
    /// Pass `scout` or `verifier` to register a strictly read-only agent. Prefer
    /// `--require-read-only`; this flag keeps existing registrations working.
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

    /// ACP mode only: reuse an existing linked git worktree instead of nesting a second one.
    ///
    /// Applies to `editor` sessions whose `cwd` is a linked worktree (`.git` is a file) on a
    /// feature branch: the turn writes there in place and `tools.publishPr` pushes from it.
    /// Overrides `[acp] reuse_linked_worktree` in config.toml; `--reuse-linked-worktree=false`
    /// turns it off.
    #[arg(
        long,
        env = "WORKBEE_REUSE_LINKED_WORKTREE",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    reuse_linked_worktree: Option<bool>,

    /// ACP mode only: ask the user before an `editor` bee pushes and opens its PR.
    ///
    /// Sends an ACP `session/request_permission` after every local precheck passes; rejecting,
    /// timing out (300s), or disconnecting fails closed (nothing is pushed). Overrides
    /// `[acp] confirm_publish_pr` in config.toml; `--confirm-publish-pr=false` turns it off.
    /// MCP `bee_spawn` bees never confirm, and confirming never widens `allow_publish_pr`.
    #[arg(
        long,
        env = "WORKBEE_CONFIRM_PUBLISH_PR",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    confirm_publish_pr: Option<bool>,

    /// ACP mode only: context token ceiling for this launch (default `[limits].max_context_tokens`).
    ///
    /// Any positive value is accepted (for example `300000` or `1000000`); nothing shrinks it to
    /// a `quick`/`standard` fraction. `[llm.profiles.<profile>].max_context_tokens` narrows it per
    /// profile. The broker daemon still enforces its own `[limits].max_context_tokens`, which
    /// `WORKBEE_MAX_CONTEXT_TOKENS` raises for both processes at once.
    #[arg(long, env = "WORKBEE_MAX_CONTEXT_TOKENS", value_name = "TOKENS")]
    max_context_tokens: Option<usize>,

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

/// Preset family accepted by `workbee init --preset`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum PresetFlag {
    /// A locally detected endpoint (Ollama first, then LM Studio); no key needed.
    Local,
    /// One cloud endpoint from `--llm-base-url` / `--llm-model`.
    Cloud,
    /// A different model per profile (`[llm.profiles.scout|editor|verifier]`).
    PerRole,
    /// Hand-specified endpoint via the `--llm-*` flags.
    Custom,
}

impl From<PresetFlag> for init::InitPreset {
    fn from(value: PresetFlag) -> Self {
        match value {
            PresetFlag::Local => Self::Local,
            PresetFlag::Cloud => Self::Cloud,
            PresetFlag::PerRole => Self::PerRole,
            PresetFlag::Custom => Self::Custom,
        }
    }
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

/// Wire protocol accepted by `workbee init --llm-protocol`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum LlmProtocolFlag {
    /// OpenAI Chat Completions (`openai_chat`).
    #[value(name = "openai_chat")]
    OpenAiChat,
    /// OpenAI Responses API (`openai_responses`).
    #[value(name = "openai_responses")]
    OpenAiResponses,
    /// Anthropic Messages API (`anthropic_messages`).
    #[value(name = "anthropic_messages")]
    AnthropicMessages,
    /// Google Gemini API (`google_gemini`).
    #[value(name = "google_gemini")]
    GoogleGemini,
}

impl From<LlmProtocolFlag> for workbee_core::llm_config::LlmProtocol {
    fn from(value: LlmProtocolFlag) -> Self {
        match value {
            LlmProtocolFlag::OpenAiChat => Self::OpenAiChat,
            LlmProtocolFlag::OpenAiResponses => Self::OpenAiResponses,
            LlmProtocolFlag::AnthropicMessages => Self::AnthropicMessages,
            LlmProtocolFlag::GoogleGemini => Self::GoogleGemini,
        }
    }
}

impl Cli {
    /// ACP launch flags; each one overrides the matching `[acp]` key of config.toml.
    fn acp_overrides(&self) -> AcpOverrides {
        AcpOverrides {
            default_read_only: self.default_read_only,
            require_read_only: self.require_read_only.then_some(true),
            default_profile: self.default_profile.map(Into::into),
            max_profile: self.max_profile.map(Into::into),
            scope_to_cwd: self.scope_to_cwd,
            keep_worktree: self.keep_worktree,
            reuse_linked_worktree: self.reuse_linked_worktree,
            confirm_publish_pr: self.confirm_publish_pr,
            max_context_tokens: self.max_context_tokens,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Run the thin Orchestrator MCP server over stdio.
    Mcp,
    /// Show the swarm: which orchestrator summoned which bees, and what each works on.
    ///
    /// Opens an interactive tree (broker → caller → work → bee) on a terminal; prints a text tree
    /// otherwise. Never starts a broker.
    Status {
        /// Include finished bees still retained by the broker.
        #[arg(long, short)]
        all: bool,
        /// Print the text tree instead of opening the TUI.
        #[arg(long, conflicts_with_all = ["json", "mermaid", "html"])]
        text: bool,
        /// Print the snapshot as JSON.
        #[arg(long, conflicts_with_all = ["mermaid", "html"])]
        json: bool,
        /// Print a Mermaid flowchart.
        #[arg(long, conflicts_with = "html")]
        mermaid: bool,
        /// Write an HTML page that renders the Mermaid diagram (default `<data_dir>/status.html`).
        #[arg(long, value_name = "PATH", num_args = 0..=1)]
        html: Option<Option<PathBuf>>,
        /// Open the HTML page in the browser (implies `--html`).
        #[arg(long)]
        open: bool,
    },
    /// List bees in a table.
    Ps {
        /// Include finished bees still retained by the broker.
        #[arg(long, short)]
        all: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run one bee from the terminal and print its result.
    Run {
        /// Task for the bee; `-` reads it from stdin.
        prompt: String,
        /// Repository the bee works on (default: the current directory).
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Policy profile.
        #[arg(long, value_enum, default_value = "editor")]
        profile: ProfileFlag,
        /// Glob the editor may write (repeatable).
        #[arg(long = "scope", value_name = "GLOB")]
        scope_paths: Vec<String>,
        /// External work id recorded in telemetry.
        #[arg(long)]
        work_id: Option<String>,
        /// External project id recorded in telemetry.
        #[arg(long)]
        project_id: Option<String>,
        /// Model override.
        #[arg(long)]
        model: Option<String>,
        /// Keep the editor worktree so the changes can be reviewed and merged.
        #[arg(long)]
        keep_worktree: bool,
        /// Step ceiling (clamped to config.toml).
        #[arg(long)]
        max_steps: Option<u32>,
        /// Timeout in seconds (clamped to config.toml).
        #[arg(long)]
        timeout: Option<u64>,
        /// Label shown as the caller in `workbee status`.
        #[arg(long)]
        caller: Option<String>,
        /// Print the final session status as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Cancel running bees.
    Cancel {
        /// Session ids (`sess_...`).
        session_ids: Vec<String>,
        /// Batch ids whose live sessions are all cancelled.
        #[arg(long = "batch")]
        batch_ids: Vec<String>,
        /// Also remove their worktrees.
        #[arg(long)]
        cleanup: bool,
    },
    /// Print the broker log (`<data_dir>/logs/broker.log`).
    Logs {
        /// Number of trailing lines.
        #[arg(short = 'n', long, default_value_t = 100)]
        lines: usize,
        /// Keep printing new lines.
        #[arg(short, long)]
        follow: bool,
    },
    /// Inspect or control the broker daemon.
    Broker {
        #[command(subcommand)]
        action: BrokerCommand,
    },
    /// Show, locate or validate config.toml.
    Config {
        #[command(subcommand)]
        action: ConfigCommand,
    },
    /// Manage worktrees kept by editor bees.
    Worktrees {
        #[command(subcommand)]
        action: WorktreeCommand,
    },
    /// Read persisted session transcripts.
    Transcripts {
        #[command(subcommand)]
        action: TranscriptCommand,
    },
    /// Profile one session step by step: tokens, cache hits, tool latency, and spills.
    ///
    /// Reads the session's transcript and telemetry records directly; never starts a broker.
    Inspect {
        /// Broker session id (`sess_...`).
        session_id: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Tokens and estimated cost per day and model, from telemetry.jsonl.
    Usage {
        /// Days to include, counting today.
        #[arg(long, default_value_t = 7)]
        days: u32,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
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
        /// OpenAI-compatible base URL for `[llm] base_url`.
        #[arg(long)]
        llm_base_url: Option<String>,
        /// Model for `[llm] model`.
        #[arg(long)]
        llm_model: Option<String>,
        /// Environment variable holding the API key (`[llm] api_key_env`).
        #[arg(long)]
        llm_api_key_env: Option<String>,
        /// File holding the API key (`[llm] api_key_file`; the file is never read by init).
        #[arg(long)]
        llm_api_key_file: Option<PathBuf>,
        /// Wire protocol for `[llm] protocol`.
        #[arg(long, value_enum)]
        llm_protocol: Option<LlmProtocolFlag>,
        /// Never prompt: write the configuration as given, even without an LLM endpoint.
        ///
        /// Without this flag, a run without `--llm-base-url` prompts on a terminal and
        /// fails with a named remedy when no terminal is attached.
        #[arg(long, short = 'y')]
        yes: bool,
        /// Print a structured JSON result instead of the human summary (never includes a key).
        #[arg(long)]
        json: bool,
        /// Preset family: `local` (detected Ollama/LM Studio, no key), `cloud` (one endpoint
        /// from `--llm-*`), `per-role` (a different model per `[llm.profiles.*]`), or `custom`
        /// (the `--llm-*` flags as given). Preset runs probe the local endpoints first.
        #[arg(long, value_enum)]
        preset: Option<PresetFlag>,
        /// Scout model for `--preset per-role` (falls back to `--llm-model`, then detection).
        #[arg(long)]
        llm_scout_model: Option<String>,
        /// Editor model for `--preset per-role` (falls back to `--llm-model`, then detection).
        #[arg(long)]
        llm_editor_model: Option<String>,
        /// Verifier model for `--preset per-role` (falls back to `--llm-model`, then detection).
        #[arg(long)]
        llm_verifier_model: Option<String>,
        /// Skip the pre-write smoke test that requires one successful `execute_code` round-trip
        /// against the selected endpoint.
        #[arg(long)]
        skip_smoke_test: bool,
    },
    /// Connect a main agent (Claude Code, Codex CLI, Cursor) to this WorkBee.
    ///
    /// Prints the MCP configuration each detected agent needs; `--write` backs up and updates
    /// the target files, `--remove` takes the `workbee` entry back out.
    Connect {
        /// Write the `workbee` MCP entry into each detected agent's configuration (with a
        /// backup of the previous file). Without this flag nothing is written.
        #[arg(long, conflicts_with = "remove")]
        write: bool,
        /// Remove the `workbee` entry from each detected agent's configuration.
        #[arg(long)]
        remove: bool,
        /// Also install the dispatch-guide skill template into each detected agent's skill
        /// directory (`--write` only; without `--write` the paths are only printed).
        #[arg(long)]
        install_skill: bool,
        /// Print the Windows-side bridge config instead of the local report: MCP and ACP
        /// JSON entries whose command is `wsl.exe` launching this binary (by absolute
        /// path) inside the given distro. Without a value the distro comes from
        /// `WSL_DISTRO_NAME`, and when that is unset the entries omit `-d` so Windows
        /// uses its default distro. Print-only; never writes a file.
        #[arg(long = "wsl", value_name = "DISTRO", num_args = 0..=1, require_equals = false, conflicts_with_all = ["write", "remove", "install_skill"])]
        wsl: Option<Option<String>>,
    },
    /// Diagnose the host: sandbox, git, rg, config, data directory, LLM endpoint, broker.
    Doctor {
        /// Print JSON.
        #[arg(long)]
        json: bool,
        /// Skip the network probe of the LLM endpoint.
        #[arg(long)]
        offline: bool,
    },
    /// Reclaim stale worktrees, spills, transcripts, and report telemetry rotation state.
    Gc {
        /// Report what would be removed without removing anything.
        #[arg(long)]
        dry_run: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Benchmark one model across roles in an isolated fixture repo.
    Bench {
        /// Model override forwarded to every case.
        #[arg(long)]
        model: Option<String>,
        /// Profile override applied to every case (default: per-case role).
        #[arg(long, value_enum)]
        profile: Option<ProfileFlag>,
        /// Comma-separated cases (codemode,scout,editor,compliance), repeatable.
        #[arg(long = "cases", value_delimiter = ',')]
        cases: Vec<String>,
        /// Print the structured JSON report instead of the terminal table.
        #[arg(long)]
        json: bool,
        /// Also write the JSON report to this path.
        #[arg(long)]
        output: Option<PathBuf>,
        /// Per-case timeout in seconds (0 = no explicit per-case timeout).
        #[arg(long = "timeout-secs", default_value_t = 0)]
        timeout_secs: u64,
        /// Keep the generated fixture directory after the run.
        #[arg(long)]
        keep: bool,
    },
    /// Print a shell completion script.
    Completions {
        /// Target shell.
        shell: clap_complete::Shell,
    },
}

#[derive(Debug, Subcommand)]
enum BrokerCommand {
    /// Show pid, version, endpoints, queue, budget, and whether its config matches yours.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Start the daemon if it is not running.
    Start,
    /// Stop the daemon; refuses while bees run unless `--force` cancels them.
    Stop {
        #[arg(long)]
        force: bool,
    },
    /// Stop and start again, picking up config.toml changes.
    Restart {
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Print the effective configuration, its source and environment overrides.
    Show {
        #[arg(long)]
        json: bool,
    },
    /// Print the config.toml path.
    Path,
    /// Parse and validate config.toml; exits non-zero on errors.
    Validate,
}

#[derive(Debug, Subcommand)]
enum WorktreeCommand {
    /// List kept worktrees.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show what a bee changed, including uncommitted edits.
    Diff {
        session_id: String,
        /// Only print the diffstat.
        #[arg(long)]
        stat: bool,
    },
    /// Remove a kept worktree (refused while the bee is still running).
    Drop { session_id: String },
}

#[derive(Debug, Subcommand)]
enum TranscriptCommand {
    /// List persisted transcripts.
    List,
    /// Print one session's transcript.
    Show {
        session_id: String,
        /// Print the system prefix and untruncated tool output.
        #[arg(long)]
        full: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if cli.broker {
        // The daemon opens `<data_dir>/logs/broker.log` once it knows the data directory.
        return run_async(broker_daemon::run());
    }
    // Logs must never share stdout with ACP or MCP JSON-RPC frames.
    logging::init_stderr();

    match cli.command {
        None => run_async(serve::run_acp(cli.acp_overrides())),
        Some(Commands::Mcp) => run_async(serve::run_mcp()),
        Some(Commands::Status {
            all,
            text,
            json,
            mermaid,
            html,
            open,
        }) => {
            let format = if json {
                status::StatusFormat::Json
            } else if mermaid {
                status::StatusFormat::Mermaid
            } else if html.is_some() || open {
                status::StatusFormat::Html {
                    path: html.flatten(),
                    open,
                }
            } else if text {
                status::StatusFormat::Text
            } else {
                status::StatusFormat::Auto
            };
            status::run(format, all)
        }
        Some(Commands::Ps { all, json }) => ops::ps(all, json),
        Some(Commands::Run {
            prompt,
            cwd,
            profile,
            scope_paths,
            work_id,
            project_id,
            model,
            keep_worktree,
            max_steps,
            timeout,
            caller,
            json,
        }) => ops::run(ops::RunOptions {
            prompt,
            cwd,
            profile: profile.into(),
            scope_paths,
            work_id,
            project_id,
            model,
            keep_worktree,
            max_steps,
            timeout_secs: timeout,
            caller,
            json,
        }),
        Some(Commands::Cancel {
            session_ids,
            batch_ids,
            cleanup,
        }) => ops::cancel(session_ids, batch_ids, cleanup),
        Some(Commands::Logs { lines, follow }) => ops::logs(lines, follow),
        Some(Commands::Broker { action }) => ops::broker(match action {
            BrokerCommand::Status { json } => ops::BrokerAction::Status { json },
            BrokerCommand::Start => ops::BrokerAction::Start,
            BrokerCommand::Stop { force } => ops::BrokerAction::Stop { force },
            BrokerCommand::Restart { force } => ops::BrokerAction::Restart { force },
        }),
        Some(Commands::Config { action }) => ops::config(match action {
            ConfigCommand::Show { json } => ops::ConfigAction::Show { json },
            ConfigCommand::Path => ops::ConfigAction::Path,
            ConfigCommand::Validate => ops::ConfigAction::Validate,
        }),
        Some(Commands::Worktrees { action }) => files::worktrees(match action {
            WorktreeCommand::List { json } => files::WorktreeAction::List { json },
            WorktreeCommand::Diff { session_id, stat } => {
                files::WorktreeAction::Diff { session_id, stat }
            }
            WorktreeCommand::Drop { session_id } => files::WorktreeAction::Drop { session_id },
        }),
        Some(Commands::Transcripts { action }) => files::transcripts(match action {
            TranscriptCommand::List => files::TranscriptAction::List,
            TranscriptCommand::Show { session_id, full } => {
                files::TranscriptAction::Show { session_id, full }
            }
        }),
        Some(Commands::Inspect { session_id, json }) => inspect::run(session_id, json),
        Some(Commands::Usage { days, json }) => files::usage(days, json),
        Some(Commands::Init {
            data_dir,
            force,
            llm_base_url,
            llm_model,
            llm_api_key_env,
            llm_api_key_file,
            llm_protocol,
            yes,
            json,
            preset,
            llm_scout_model,
            llm_editor_model,
            llm_verifier_model,
            skip_smoke_test,
        }) => init::run(
            data_dir,
            force,
            init::LlmSetup {
                base_url: llm_base_url,
                model: llm_model,
                api_key_env: llm_api_key_env,
                api_key_file: llm_api_key_file,
                protocol: llm_protocol.map(Into::into),
                preset: preset.map(Into::into),
                profiles: init::ProfileModels {
                    scout: llm_scout_model,
                    editor: llm_editor_model,
                    verifier: llm_verifier_model,
                },
                skip_smoke_test,
                json,
            },
            !yes,
        ),
        Some(Commands::Connect {
            write,
            remove,
            install_skill,
            wsl,
        }) => connect::run(connect::ConnectOptions {
            write,
            remove,
            install_skill,
            wsl_distro: wsl,
        }),
        Some(Commands::Doctor { json, offline }) => doctor::run(json, offline),
        Some(Commands::Gc { dry_run, json }) => gc::run(dry_run, json),
        Some(Commands::Bench {
            model,
            profile,
            cases,
            json,
            output,
            timeout_secs,
            keep,
        }) => match bench::parse_cases(&cases) {
            Ok(parsed) => bench::run(bench::BenchOptions {
                model,
                profile: profile.map(PolicyProfile::from),
                cases: parsed,
                json,
                output,
                timeout_secs,
                keep,
            }),
            Err(err) => {
                eprintln!("workbee bench: {err}");
                ExitCode::FAILURE
            }
        },
        Some(Commands::Completions { shell }) => {
            clap_complete::generate(
                shell,
                &mut Cli::command(),
                "workbee",
                &mut std::io::stdout(),
            );
            ExitCode::SUCCESS
        }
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
    fn acp_flags_default_to_a_read_only_session_with_worktree_retention_and_cwd_scope() {
        let defaults = resolve(&["workbee"], &AcpConfig::default()).expect("defaults");
        assert_eq!(defaults, AcpDefaults::default());
        assert!(defaults.default_read_only());
        assert!(
            !defaults.require_read_only(),
            "a client may still opt into a read-write session by default"
        );
        assert_eq!(defaults.default_profile(), PolicyProfile::Scout);
        assert_eq!(defaults.max_profile(), PolicyProfile::Editor);
        assert!(defaults.scope_to_cwd());
        assert!(defaults.keep_worktree());
        assert!(defaults.reuse_linked_worktree());
    }

    #[test]
    fn acp_flags_parse_deprecated_profile_aliases_scope_lock_and_worktree_retention() {
        let defaults = resolve(
            &[
                "workbee",
                "--default-profile",
                "verifier",
                "--max-profile",
                "verifier",
                "--scope-to-cwd",
                "--keep-worktree",
                "--reuse-linked-worktree",
            ],
            &AcpConfig::default(),
        )
        .expect("defaults");
        // The deprecated `--default-profile`/`--max-profile` aliases fold into read-only.
        assert!(defaults.default_read_only());
        assert!(defaults.require_read_only());
        assert_eq!(defaults.default_profile(), PolicyProfile::Scout);
        assert_eq!(defaults.max_profile(), PolicyProfile::Scout);
        assert!(defaults.scope_to_cwd());
        assert!(defaults.keep_worktree());
        assert!(defaults.reuse_linked_worktree());
    }

    #[test]
    fn config_file_supplies_defaults_that_flags_override() {
        let config = AcpConfig {
            default_read_only: false,
            require_read_only: false,
            scope_to_cwd: true,
            keep_worktree: true,
            reuse_linked_worktree: true,
            ..Default::default()
        };
        let from_config = resolve(&["workbee"], &config).expect("defaults");
        assert_eq!(from_config.default_profile(), PolicyProfile::Editor);
        assert!(from_config.scope_to_cwd());
        assert!(from_config.keep_worktree());
        assert!(from_config.reuse_linked_worktree());

        let overridden = resolve(
            &[
                "workbee",
                "--require-read-only",
                "--default-read-only",
                "--scope-to-cwd=false",
                "--keep-worktree=false",
                "--reuse-linked-worktree=false",
            ],
            &config,
        )
        .expect("defaults");
        assert!(overridden.default_read_only());
        assert!(overridden.require_read_only());
        assert_eq!(overridden.default_profile(), PolicyProfile::Scout);
        assert_eq!(overridden.max_profile(), PolicyProfile::Scout);
        assert!(!overridden.scope_to_cwd());
        assert!(!overridden.keep_worktree());
        assert!(!overridden.reuse_linked_worktree());
    }

    #[test]
    fn a_read_write_default_under_require_read_only_is_rejected() {
        let err = resolve(
            &[
                "workbee",
                "--default-read-only=false",
                "--require-read-only",
            ],
            &AcpConfig::default(),
        )
        .expect_err("must be rejected");
        assert!(err.contains("read-only"), "{err}");

        // The deprecated pair is refused the same way.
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
        assert!(err.contains("read-only"), "{err}");

        let config = AcpConfig {
            default_read_only: false,
            ..AcpConfig::default()
        };
        let err = resolve(&["workbee", "--require-read-only"], &config)
            .expect_err("a flag ceiling also bounds the config default");
        assert!(err.contains("read-only"), "{err}");
        assert!(err.contains("[acp]"), "{err}");
    }

    #[test]
    fn read_only_flags_and_legacy_profile_flags_select_the_same_mode() {
        let read_only = resolve(&["workbee", "--default-read-only"], &AcpConfig::default())
            .expect("explicit read-only");
        assert!(read_only.default_read_only());

        let read_write = resolve(
            &["workbee", "--default-read-only=false"],
            &AcpConfig::default(),
        )
        .expect("explicit read-write");
        assert!(!read_write.default_read_only());
        assert!(!read_write.require_read_only());

        // The default is fail-closed read-only.
        let defaulted = resolve(&["workbee"], &AcpConfig::default()).expect("defaults");
        assert!(defaulted.default_read_only());
        assert!(!defaulted.require_read_only());

        // The deprecated alias still selects the same switch.
        let legacy = resolve(
            &["workbee", "--default-profile", "editor"],
            &AcpConfig::default(),
        )
        .expect("legacy alias");
        assert!(!legacy.default_read_only());

        let legacy_ceiling = resolve(
            &["workbee", "--max-profile", "scout"],
            &AcpConfig::default(),
        )
        .expect("legacy ceiling");
        assert!(legacy_ceiling.require_read_only());
    }

    #[test]
    fn unknown_profiles_are_rejected_by_the_parser() {
        assert!(Cli::try_parse_from(["workbee", "--default-profile", "admin"]).is_err());
    }
}
