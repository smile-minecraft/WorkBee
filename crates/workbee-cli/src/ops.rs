//! Operator commands that talk to the broker: `broker`, `ps`, `cancel`, `run`, `logs`, `config`.
//!
//! These run on the operator's terminal, outside any ACP or MCP stream, so they may print freely.
//! Read-only views (`ps`, `broker status`, `status`) never start a daemon: they report "not
//! running" instead, so looking at the swarm cannot change it.

use std::io::{IsTerminal, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use serde::Serialize;
use workbee_broker::protocol::{
    BrokerInfoResult, CallerKind, CancelSessionParams, Event, ListSessionsParams, SessionStatus,
    ShutdownParams, ShutdownReason, SpawnSessionParams, SpawnTask, SubscribeEventsParams,
};
use workbee_broker::{BrokerClient, BrokerError, local_caller};
use workbee_core::{PolicyProfile, StopReason};

use crate::context::RuntimeContext;

/// Prints `err` as a `workbee:` diagnostic and returns a failing exit code.
pub fn fail(err: impl std::fmt::Display) -> ExitCode {
    eprintln!("workbee: {err}");
    ExitCode::FAILURE
}

/// Runs `future` on a small current-thread runtime (operator commands are short-lived).
pub fn block_on<F: std::future::Future>(future: F) -> std::io::Result<F::Output> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(future))
}

/// Connects to a running broker without starting one. `Ok(None)` means none is running.
pub async fn connect_existing(
    context: &RuntimeContext,
) -> Result<Option<BrokerClient>, BrokerError> {
    match BrokerClient::connect(&context.runtime()).await {
        Ok(client) => Ok(Some(client)),
        Err(BrokerError::NotRunning) => Ok(None),
        Err(err) => Err(err),
    }
}

fn print_json(value: &impl Serialize) -> ExitCode {
    match serde_json::to_string_pretty(value) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(err) => fail(err),
    }
}

// ---------------------------------------------------------------------------------------------
// broker

/// `workbee broker <action>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerAction {
    Status { json: bool },
    Start,
    Stop { force: bool },
    Restart { force: bool },
}

/// Runs `workbee broker <action>`.
pub fn broker(action: BrokerAction) -> ExitCode {
    let context = match RuntimeContext::load(None) {
        Ok(context) => context,
        Err(err) => return fail(format!("configuration error: {err}")),
    };
    match block_on(broker_async(&context, action)) {
        Ok(code) => code,
        Err(err) => fail(err),
    }
}

async fn broker_async(context: &RuntimeContext, action: BrokerAction) -> ExitCode {
    match action {
        BrokerAction::Status { json } => match connect_existing(context).await {
            Ok(Some(client)) => match client.broker_info().await {
                Ok(info) if json => print_json(&info),
                Ok(info) => {
                    print_broker_info(context, &info);
                    ExitCode::SUCCESS
                }
                Err(err) => fail(err),
            },
            Ok(None) if json => print_json(&serde_json::json!({ "running": false })),
            Ok(None) => {
                println!(
                    "workbee broker: not running (socket {}); clients start it on demand",
                    context.runtime().socket_path().display()
                );
                ExitCode::SUCCESS
            }
            Err(err) => fail(err),
        },
        BrokerAction::Start => start(context).await,
        BrokerAction::Stop { force } => match stop(context, force).await {
            Ok(_) => ExitCode::SUCCESS,
            Err(err) => fail(err),
        },
        BrokerAction::Restart { force } => match stop(context, force).await {
            Ok(_) => start(context).await,
            Err(err) => fail(err),
        },
    }
}

async fn start(context: &RuntimeContext) -> ExitCode {
    let launcher = match context.launcher() {
        Ok(launcher) => launcher,
        Err(err) => return fail(err),
    };
    match launcher.connect_or_spawn().await {
        Ok(client) => match client.broker_info().await {
            Ok(info) => {
                println!(
                    "workbee broker: running (pid {}, v{})",
                    info.pid, info.version
                );
                if info.llm.is_none() {
                    println!(
                        "workbee broker: no [llm] endpoint is configured; sessions will report \
                         runner_unavailable (see `workbee doctor`)"
                    );
                }
                ExitCode::SUCCESS
            }
            Err(err) => fail(err),
        },
        Err(err) => fail(err),
    }
}

/// Stops the running broker; returns whether one was running.
async fn stop(context: &RuntimeContext, force: bool) -> Result<bool, BrokerError> {
    let Some(client) = connect_existing(context).await? else {
        println!("workbee broker: not running");
        return Ok(false);
    };
    let result = client.shutdown(ShutdownParams { force }).await?;
    if !result.cancelled.is_empty() {
        println!(
            "workbee broker: cancelled {} active session(s)",
            result.cancelled.len()
        );
    }
    // Wait for the socket to disappear so a following `start` cannot reach the old daemon.
    let socket = context.runtime().socket_path();
    let deadline = Instant::now() + Duration::from_secs(10);
    while socket.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    println!("workbee broker: stopped (pid {})", result.pid);
    Ok(true)
}

fn print_broker_info(context: &RuntimeContext, info: &BrokerInfoResult) {
    println!("workbee broker: running");
    println!("  pid: {}   version: {}", info.pid, info.version);
    println!("  started: {}", info.started_at.to_rfc3339());
    println!(
        "  data_dir: {} ({:?})",
        info.data_dir.display(),
        info.data_dir_status
    );
    if let Some(log) = &info.log_file {
        println!("  log: {}", log.display());
    }
    match &info.llm {
        Some(llm) => {
            for endpoint in &llm.endpoints {
                println!(
                    "  llm[{}]: {} @ {} (key {})",
                    profile_name(endpoint.profile),
                    endpoint.model,
                    endpoint.base_url,
                    endpoint.api_key
                );
            }
        }
        None => println!("  llm: not configured (sessions report runner_unavailable)"),
    }
    println!(
        "  sessions: {} active, {} retained   queue: io {}/{}  exec {}/{}  ram free {:.0}%{}",
        info.active_sessions,
        info.retained_sessions,
        info.queue.io.in_use,
        info.queue.io.limit,
        info.queue.exec.in_use,
        info.queue.exec.limit,
        info.ram_free_ratio * 100.0,
        if info.ram_throttled {
            " (throttled)"
        } else {
            ""
        }
    );
    match info.daily_tokens.budget {
        Some(budget) => println!(
            "  tokens today: {} of {} budget",
            info.daily_tokens.used, budget
        ),
        None => println!("  tokens today: {}", info.daily_tokens.used),
    }
    if let Some(idle) = info.idle_timeout_secs {
        println!("  idle exit: after {idle}s without clients or sessions");
    }
    match &info.config_fingerprint {
        Some(fingerprint) if *fingerprint == context.fingerprint() => {
            println!("  config: matches this shell's configuration");
        }
        _ => println!(
            "  config: DIFFERS from this shell's configuration; run `workbee broker restart`"
        ),
    }
}

pub fn profile_name(profile: PolicyProfile) -> &'static str {
    match profile {
        PolicyProfile::Scout => "scout",
        PolicyProfile::Verifier => "verifier",
        PolicyProfile::Editor => "editor",
    }
}

// ---------------------------------------------------------------------------------------------
// ps / cancel

/// Runs `workbee ps`.
pub fn ps(all: bool, json: bool) -> ExitCode {
    let context = match RuntimeContext::load(None) {
        Ok(context) => context,
        Err(err) => return fail(format!("configuration error: {err}")),
    };
    let listed = block_on(async {
        let outcome: Result<
            Option<(
                Vec<SessionStatus>,
                workbee_broker::protocol::BrokerInfoResult,
            )>,
            BrokerError,
        > = match connect_existing(&context).await? {
            Some(client) => {
                let sessions = client
                    .list_sessions(ListSessionsParams {
                        include_finished: all,
                    })
                    .await?
                    .sessions;
                let info = client.broker_info().await?;
                Ok(Some((sessions, info)))
            }
            None => Ok(None),
        };
        outcome
    });
    let (sessions, info) = match listed {
        Ok(Ok(Some(listed))) => listed,
        Ok(Ok(None)) => {
            if json {
                return print_json(&Vec::<SessionStatus>::new());
            }
            println!("workbee: broker not running; no bees");
            return ExitCode::SUCCESS;
        }
        Ok(Err(err)) => return fail(err),
        Err(err) => return fail(err),
    };
    if json {
        return print_json(&sessions);
    }
    if sessions.is_empty() {
        println!("no {}bees", if all { "" } else { "active " });
    } else {
        println!(
            "{:<30} {:<9} {:<8} {:>7} {:>7} {:>10}  {:<18} {:<14} PROMPT",
            "SESSION", "STATE", "PROFILE", "STEPS", "AGE", "COST", "CALLER", "WORK"
        );
        for session in &sessions {
            println!(
                "{:<30} {:<9} {:<8} {:>7} {:>7} {:>10}  {:<18} {:<14} {}",
                session.session_id,
                crate::status::state_label(session),
                profile_name(session.profile),
                crate::status::steps_progress(session.steps, session.max_steps),
                crate::status::human_duration(session.elapsed_ms),
                session
                    .cost_usd
                    .map(crate::status::human_usd)
                    .unwrap_or_else(|| "-".to_string()),
                clip(
                    &session
                        .caller
                        .as_ref()
                        .map(|caller| caller.display_name())
                        .unwrap_or_else(|| "-".to_string()),
                    18
                ),
                clip(session.work_id.as_deref().unwrap_or("-"), 14),
                clip(session.prompt_preview.as_deref().unwrap_or(""), 60),
            );
        }
    }
    for line in crate::status::fleet_lines(&info) {
        println!("{line}");
    }
    ExitCode::SUCCESS
}

/// Shortens `text` to `max` characters with an ellipsis.
pub fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Runs `workbee cancel`.
pub fn cancel(
    session_ids: Vec<String>,
    batch_ids: Vec<String>,
    cleanup_worktrees: bool,
) -> ExitCode {
    if session_ids.is_empty() && batch_ids.is_empty() {
        return fail("nothing to cancel: pass session ids or --batch <id>".to_string());
    }
    let context = match RuntimeContext::load(None) {
        Ok(context) => context,
        Err(err) => return fail(format!("configuration error: {err}")),
    };
    let result = block_on(async {
        let Some(client) = connect_existing(&context).await? else {
            return Err(BrokerError::NotRunning);
        };
        client
            .cancel_session(CancelSessionParams {
                session_ids,
                batch_ids,
                cleanup_worktrees,
            })
            .await
    });
    match result {
        Ok(Ok(result)) => {
            let mut code = ExitCode::SUCCESS;
            for outcome in result.cancellations {
                let verb = if outcome.cancelled {
                    "cancelled"
                } else {
                    code = ExitCode::FAILURE;
                    "not running"
                };
                print!("{}: {verb}", outcome.session_id);
                if outcome.worktree_removed == Some(true) {
                    print!(", worktree removed");
                }
                if let Some(error) = outcome.error {
                    print!(" ({error})");
                }
                println!();
            }
            code
        }
        Ok(Err(err)) => fail(err),
        Err(err) => fail(err),
    }
}

// ---------------------------------------------------------------------------------------------
// run

/// Options of `workbee run`.
#[derive(Debug, Clone)]
pub struct RunOptions {
    pub prompt: String,
    pub cwd: Option<PathBuf>,
    pub profile: PolicyProfile,
    pub scope_paths: Vec<String>,
    pub work_id: Option<String>,
    pub project_id: Option<String>,
    pub model: Option<String>,
    pub keep_worktree: bool,
    pub max_steps: Option<u32>,
    pub timeout_secs: Option<u64>,
    pub caller: Option<String>,
    pub json: bool,
}

/// Runs `workbee run`: spawns one bee, streams its progress to stderr, prints the result.
pub fn run(options: RunOptions) -> ExitCode {
    let context = match RuntimeContext::load(None) {
        Ok(context) => context,
        Err(err) => return fail(format!("configuration error: {err}")),
    };
    let prompt = if options.prompt == "-" {
        let mut buffer = String::new();
        if let Err(err) = std::io::stdin().read_to_string(&mut buffer) {
            return fail(err);
        }
        buffer
    } else {
        options.prompt.clone()
    };
    if prompt.trim().is_empty() {
        return fail("the prompt is empty");
    }
    let cwd = match options.cwd.clone().map_or_else(std::env::current_dir, Ok) {
        Ok(cwd) => match cwd.canonicalize() {
            Ok(cwd) => cwd,
            Err(err) => return fail(format!("{}: {err}", cwd.display())),
        },
        Err(err) => return fail(err),
    };
    let editor = options.profile == PolicyProfile::Editor;
    let task = SpawnTask {
        project_id: options.project_id.clone(),
        work_id: options.work_id.clone(),
        cwd,
        read_only: Some(options.profile.is_read_only()),
        profile: None,
        scope_paths: options.scope_paths.clone(),
        prompt,
        images: Vec::new(),
        model: options.model.clone(),
        skills: Vec::new(),
        acceptance: Vec::new(),
        use_worktree: None,
        keep_worktree: editor.then_some(options.keep_worktree),
        max_steps: options.max_steps,
        timeout_secs: options.timeout_secs,
        max_context_tokens: None,
        branch_name: None,
        tags: workbee_core::Tags::new(),
        batch_id: None,
        caller: Some(local_caller(
            CallerKind::Cli,
            Some("workbee run".to_string()),
            Some(env!("CARGO_PKG_VERSION").to_string()),
            options.caller.clone(),
        )),
        system_prompt_append: None,
        additional_directories: Vec::new(),
        allow_publish_pr: None,
        output_schema: None,
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => return fail(err),
    };
    match runtime.block_on(run_async(&context, task, options.json)) {
        Ok(None) => ExitCode::from(130),
        Ok(Some(status)) => {
            if status.stop_reason == Some(StopReason::Completed) {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(err) => fail(err),
    }
}

/// How long `workbee run` waits for the broker to acknowledge a Ctrl+C cancel.
const CANCEL_ACK_TIMEOUT: Duration = Duration::from_secs(5);

/// Failure of `workbee run` that the operator has to be able to read.
///
/// A broker that stops mid-run is not an IPC error the user can act on by retrying: it names the
/// reason so the operator learns the shared daemon exited instead of reading a bare "not running".
#[derive(Debug)]
enum RunError {
    /// The broker IPC layer failed.
    Broker(BrokerError),
    /// The broker announced its shutdown while this run was streaming.
    BrokerStopped(&'static str),
}

impl From<BrokerError> for RunError {
    fn from(err: BrokerError) -> Self {
        Self::Broker(err)
    }
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Broker(err) => write!(f, "{err}"),
            Self::BrokerStopped(reason) => write!(
                f,
                "WorkBee broker stopped ({reason}) while this run was streaming; the shared daemon \
                 exited and the session was interrupted (start it again with `workbee broker start`)"
            ),
        }
    }
}

/// Operator-facing label of why the broker stopped while a run was streaming.
fn shutdown_reason_label(reason: ShutdownReason) -> &'static str {
    match reason {
        ShutdownReason::Idle => "idle timeout",
        ShutdownReason::Signal => "signal",
        ShutdownReason::Error => "fatal error",
    }
}

/// Runs one bee to completion. `Ok(None)` means the user detached with a second Ctrl+C.
async fn run_async(
    context: &RuntimeContext,
    task: SpawnTask,
    json: bool,
) -> Result<Option<SessionStatus>, RunError> {
    let launcher = context
        .launcher()
        .map_err(|err| BrokerError::SpawnFailed(err.to_string()))?;
    let events = launcher.connect_or_spawn().await?;
    events
        .subscribe_events(SubscribeEventsParams::default())
        .await?;
    let control = launcher.connect_or_spawn().await?;
    let spawned = control.spawn_session(SpawnSessionParams { task }).await?;
    let session_id = spawned.session_id.clone();
    let progress = std::io::stderr().is_terminal() || !json;
    eprintln!(
        "workbee run: {session_id} ({}){}",
        profile_name(spawned.effective_limits.profile),
        spawned
            .worktree_path
            .as_ref()
            .map(|path| format!(" in {}", path.display()))
            .unwrap_or_default()
    );

    // One SIGINT stream for the whole run, so a second Ctrl+C pressed while the cancel request is
    // in flight is not lost between `select!` iterations.
    let mut interrupts = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .map_err(|err| BrokerError::SpawnFailed(format!("cannot watch Ctrl+C: {err}")))?;
    let mut cancel_sent = false;
    let detach = |session_id: &str| {
        eprintln!(
            "workbee run: detached; {session_id} keeps winding down in the broker \
             (`workbee ps`, `workbee cancel {session_id}`)"
        );
        None
    };
    let finished = loop {
        tokio::select! {
            _ = interrupts.recv() => {
                if cancel_sent {
                    return Ok(detach(&session_id));
                }
                cancel_sent = true;
                eprintln!("workbee run: cancelling {session_id} (Ctrl+C again to detach)");
                let cancel = control.cancel_session(CancelSessionParams {
                    session_ids: vec![session_id.clone()],
                    cleanup_worktrees: false,
                    batch_ids: Vec::new(),
                });
                tokio::select! {
                    acked = tokio::time::timeout(CANCEL_ACK_TIMEOUT, cancel) => match acked {
                        Ok(result) => {
                            result?;
                        }
                        Err(_) => eprintln!(
                            "workbee run: the broker did not acknowledge the cancel within \
                             {CANCEL_ACK_TIMEOUT:?}; Ctrl+C again to detach"
                        ),
                    },
                    _ = interrupts.recv() => return Ok(detach(&session_id)),
                }
            }
            frame = events.next_event() => {
                match frame?.event {
                    Event::AgentProgress(step) if step.session_id == session_id && progress => {
                        eprintln!("  [{:>2}] {:<12} {}", step.step, step.phase, step.message);
                    }
                    Event::SessionUpdate(status)
                        if status.session_id == session_id && status.state.is_finished() =>
                    {
                        break *status;
                    }
                    Event::BrokerShutdown(shutdown) => {
                        return Err(RunError::BrokerStopped(shutdown_reason_label(shutdown.reason)));
                    }
                    _ => {}
                }
            }
        }
    };

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&finished).map_err(BrokerError::from)?
        );
    } else {
        if let Some(summary) = finished.summary.as_deref() {
            println!("{summary}");
        }
        let tokens = finished
            .telemetry_summary
            .as_ref()
            .map(|t| t.tokens.input + t.tokens.output)
            .unwrap_or(0);
        eprintln!(
            "workbee run: {} after {} steps, {} tokens, {}",
            finished
                .stop_reason
                .map(|reason| format!("{reason:?}").to_lowercase())
                .unwrap_or_else(|| "finished".to_string()),
            finished.steps,
            tokens,
            crate::status::human_duration(finished.elapsed_ms)
        );
        if let (Some(path), Some(branch)) = (&finished.worktree_path, &finished.branch_name) {
            eprintln!(
                "workbee run: changes kept in {} (branch {branch})",
                path.display()
            );
        }
    }
    Ok(Some(finished))
}

// ---------------------------------------------------------------------------------------------
// logs

/// Runs `workbee logs`.
pub fn logs(lines: usize, follow: bool) -> ExitCode {
    let context = match RuntimeContext::load(None) {
        Ok(context) => context,
        Err(err) => return fail(format!("configuration error: {err}")),
    };
    let path = context.layout().broker_log_path();
    match print_tail(&path, lines) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && follow => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            println!(
                "workbee: no broker log yet at {} (the broker has not run with this data_dir)",
                path.display()
            );
            return ExitCode::SUCCESS;
        }
        Err(err) => return fail(format!("{}: {err}", path.display())),
    }
    if follow {
        follow_file(&path);
    }
    ExitCode::SUCCESS
}

fn print_tail(path: &Path, lines: usize) -> std::io::Result<()> {
    let raw = std::fs::read_to_string(path)?;
    let all: Vec<&str> = raw.lines().collect();
    let start = all.len().saturating_sub(lines);
    let mut out = std::io::stdout().lock();
    for line in &all[start..] {
        writeln!(out, "{line}")?;
    }
    Ok(())
}

/// Follows `path` like `tail -F`, reopening it after rotation.
fn follow_file(path: &Path) -> ! {
    let mut follower = LogFollower::at_end(path);
    let mut stdout = std::io::stdout();
    loop {
        std::thread::sleep(Duration::from_millis(300));
        follower.poll(&mut stdout);
    }
}

/// `tail -F` for the broker log: copies new bytes as they are, and follows rotation by inode.
///
/// Bytes are passed through undecoded, so a multi-byte character split across two writes, or a
/// non-UTF-8 panic message, can never stall the follower.
struct LogFollower {
    path: PathBuf,
    file: Option<std::fs::File>,
}

impl LogFollower {
    /// Starts at the current end of `path` (or waits for it to appear).
    fn at_end(path: &Path) -> Self {
        let file = std::fs::File::open(path).ok().and_then(|mut file| {
            file.seek(SeekFrom::End(0)).ok()?;
            Some(file)
        });
        Self {
            path: path.to_path_buf(),
            file,
        }
    }

    /// Writes everything appended since the last poll to `out`.
    fn poll(&mut self, out: &mut impl Write) {
        if let Some(file) = self.file.as_mut() {
            // Truncated in place: start again from the top.
            if let (Ok(meta), Ok(position)) = (file.metadata(), file.stream_position())
                && meta.len() < position
            {
                let _ = file.seek(SeekFrom::Start(0));
            }
            copy_new_bytes(file, out);
        }
        let on_disk = std::fs::metadata(&self.path)
            .ok()
            .map(|meta| file_id(&meta));
        let open = self
            .file
            .as_ref()
            .and_then(|file| file.metadata().ok())
            .map(|meta| file_id(&meta));
        if on_disk.is_some() && on_disk != open {
            // Rotated (the old file, already drained above, became `broker.log.1`) or created:
            // read the new file from its first byte.
            self.file = std::fs::File::open(&self.path).ok();
            if let Some(file) = self.file.as_mut() {
                copy_new_bytes(file, out);
            }
        }
    }
}

fn file_id(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

fn copy_new_bytes(file: &mut std::fs::File, out: &mut impl Write) {
    let mut chunk = Vec::new();
    if file.read_to_end(&mut chunk).is_ok() && !chunk.is_empty() {
        let _ = out.write_all(&chunk);
        let _ = out.flush();
    }
}

// ---------------------------------------------------------------------------------------------
// config

/// `workbee config <action>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigAction {
    Show { json: bool },
    Path,
    Validate,
}

/// Runs `workbee config <action>`.
pub fn config(action: ConfigAction) -> ExitCode {
    let context = RuntimeContext::load(None);
    match action {
        ConfigAction::Path => {
            let env = workbee_core::EnvOverrides::from_process_env();
            match workbee_core::WorkbeeConfig::load_with_env(&env) {
                Ok(loaded) => match loaded.config_path {
                    Some(path) => {
                        println!("{}", path.display());
                        ExitCode::SUCCESS
                    }
                    None => fail("no configuration path could be resolved"),
                },
                Err(err) => fail(err),
            }
        }
        ConfigAction::Validate => match context {
            Ok(context) => {
                println!(
                    "workbee: {} is valid",
                    context
                        .config_path()
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| "the built-in configuration".to_string())
                );
                if !context.config().llm.is_enabled() {
                    println!("workbee: note: [llm] base_url is not set, so no session can run");
                }
                // Advisories only: a stored key beside a named source is legal and the stored key
                // wins, but the user should not have to discover that from a failing request.
                for warning in context.config().llm.api_key_warnings() {
                    println!("workbee: note: {warning}");
                }
                if let Some(managed) = &context.managed_dir() {
                    match workbee_core::managed::inspect_managed_dir_at(
                        Some(managed.to_path_buf()),
                        context.config().rules.rules_max_tokens,
                    ) {
                        Ok(report) => println!("workbee: managed: {}", report.describe()),
                        Err(err) => println!(
                            "workbee: note: managed directory {} could not be read: {err}",
                            managed.display()
                        ),
                    }
                }
                ExitCode::SUCCESS
            }
            Err(err) => fail(err),
        },
        ConfigAction::Show { json } => {
            let context = match context {
                Ok(context) => context,
                Err(err) => return fail(err),
            };
            // Every rendering of `[llm]` goes through `redacted()`, so a stored key is printed as
            // its masked form and never as the token itself. MCP `env` values are masked the same
            // way: `managed/mcp.json` may hold a downstream API token.
            let redacted = context.config().llm.redacted();
            let mut shown = context.config().clone();
            shown.llm = redacted;
            shown.mcp = context.config().mcp.redacted();
            if json {
                return print_json(&serde_json::json!({
                    "configPath": context.config_path(),
                    "configExists": context.config_path().is_some_and(Path::exists),
                    "envOverrides": context.env_overrides(),
                    "dataDir": context.layout().data_dir(),
                    "managedDir": context.managed_dir(),
                    "fingerprint": context.fingerprint(),
                    "config": shown,
                }));
            }
            let body = match toml::to_string_pretty(&shown) {
                Ok(body) => body,
                Err(err) => return fail(err),
            };
            match context.config_path() {
                Some(path) if path.exists() => println!("# source: {}", path.display()),
                Some(path) => println!(
                    "# source: built-in defaults ({} does not exist)",
                    path.display()
                ),
                None => println!("# source: built-in defaults"),
            }
            if !context.env_overrides().is_empty() {
                println!(
                    "# overridden by environment: {}",
                    context.env_overrides().join(", ")
                );
            }
            println!(
                "# data_dir in use: {}",
                context.layout().data_dir().display()
            );
            println!("# fingerprint: {}", context.fingerprint());
            if let Some(managed) = context.managed_dir() {
                match workbee_core::managed::inspect_managed_dir_at(
                    Some(managed.to_path_buf()),
                    context.config().rules.rules_max_tokens,
                ) {
                    Ok(report) => println!("# managed: {}", report.describe()),
                    Err(err) => {
                        println!("# managed: {} could not be read: {err}", managed.display())
                    }
                }
            }
            for warning in context.config().llm.api_key_warnings() {
                println!("# note: {warning}");
            }
            print!("{body}");
            ExitCode::SUCCESS
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_follower_passes_bytes_through_and_follows_rotation() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("broker.log");
        std::fs::write(&path, b"before start\n").expect("seed");
        let mut follower = LogFollower::at_end(&path);
        let mut out = Vec::new();

        let append = |bytes: &[u8]| {
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .expect("open");
            file.write_all(bytes).expect("append");
        };
        // A character split across two writes and an invalid byte both pass straight through.
        let snowman = "\u{2603}".as_bytes();
        append(&snowman[..1]);
        follower.poll(&mut out);
        append(&snowman[1..]);
        append(b" \xff\n");
        follower.poll(&mut out);

        // Lines written just before rotation are drained from the old file, then the new file is
        // read from its first byte even when it is already longer than the old offset.
        append(b"last old line\n");
        std::fs::rename(&path, tmp.path().join("broker.log.1")).expect("rotate");
        std::fs::write(&path, b"first new line, longer than anything before it\n").expect("new");
        follower.poll(&mut out);

        let mut expected = snowman.to_vec();
        expected.extend_from_slice(
            b" \xff\nlast old line\nfirst new line, longer than anything before it\n",
        );
        assert_eq!(out, expected);
    }
}
