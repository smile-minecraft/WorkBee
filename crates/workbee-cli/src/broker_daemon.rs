//! `workbee --broker`: the local UDS resource broker daemon.
//!
//! This is the runtime the standalone `workbee-broker` binary used to host, reconstructed from
//! `workbee-broker`'s public API so a single published executable can serve every mode:
//!
//! 1. resolve `config.toml` + `data_dir` (mount-checked) and create the layout,
//! 2. bind the socket and serve IPC with the scheduler, RAM gate, read cache and event channel,
//! 3. hold the shared `broker.lock` while serving so no client can mistake a live daemon for a
//!    stale one and start a second.
//!
//! The runtime directory comes from `WORKBEE_RUNTIME_DIR`, which the client-side self-exec
//! spawner sets before launching this process.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use workbee_broker::broker::runtime_paths_from_env;
use workbee_broker::protocol::{EventFrame, SessionOutcome};
use workbee_broker::{
    AgentLoopConfig, AgentLoopRunner, Broker, BrokerConfig, BrokerError, DynSessionRunner,
    PublishConfirmations, RamGate, ReadCache, RuntimePaths, Scheduler, SessionMeter, SessionRunner,
    SessionTask, SingleInstanceLock, SysinfoProbe,
};
use workbee_core::{StorageLayout, WorkbeeConfig};

/// Budget spent waiting for a launcher to release the lock it holds during its start handshake.
const LOCK_HANDOVER_TIMEOUT: Duration = Duration::from_secs(5);

/// Poll interval of the lock handover.
const LOCK_HANDOVER_POLL: Duration = Duration::from_millis(20);

/// Runner used when no LLM endpoint is configured.
///
/// It reports `runner_unavailable` instead of inventing a result, so an unconfigured host cannot
/// look like a healthy swarm.
#[derive(Debug)]
struct UnconfiguredAgentLoop;

impl SessionRunner for UnconfiguredAgentLoop {
    async fn run(
        &self,
        _task: SessionTask,
        _meter: Arc<SessionMeter>,
    ) -> Result<SessionOutcome, BrokerError> {
        Err(BrokerError::RunnerUnavailable)
    }
}

/// Runs the daemon until shutdown and returns the process exit code.
pub async fn run() -> ExitCode {
    match serve().await {
        Ok(()) => ExitCode::SUCCESS,
        // Two clients racing to start the daemon is the normal, correct outcome of the
        // `broker.lock` protocol: the loser is not an error and must not fail the wrapper.
        Err(DaemonError::AlreadyRunning) => {
            eprintln!("workbee: another broker is already serving this runtime directory");
            ExitCode::SUCCESS
        }
        Err(DaemonError::Broker(err)) => {
            eprintln!("workbee: broker failed: {err}");
            ExitCode::FAILURE
        }
        Err(DaemonError::Core(err)) => {
            eprintln!("workbee: configuration error: {err}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Debug)]
enum DaemonError {
    AlreadyRunning,
    Broker(BrokerError),
    Core(workbee_core::CoreError),
}

impl From<BrokerError> for DaemonError {
    fn from(err: BrokerError) -> Self {
        match err {
            BrokerError::AlreadyRunning => Self::AlreadyRunning,
            other => Self::Broker(other),
        }
    }
}

impl From<workbee_core::CoreError> for DaemonError {
    fn from(err: workbee_core::CoreError) -> Self {
        Self::Core(err)
    }
}

async fn serve() -> Result<(), DaemonError> {
    // `ENV_WORKBEE_RUNTIME_DIR` is honoured here: the self-exec spawner of every client mode sets
    // it, and this is the same resolution the launcher used to pick the socket it waits for.
    let runtime = runtime_paths_from_env();
    let _ = std::fs::remove_file(runtime.startup_error_path());

    let context = crate::context::RuntimeContext::load(None).inspect_err(|err| {
        record_startup_error(&runtime, &format!("configuration error: {err}"))
    })?;
    let layout = context.layout().clone();
    layout
        .ensure_dirs()
        .inspect_err(|err| record_startup_error(&runtime, &format!("data directory: {err}")))?;

    let settings = &context.config().broker;
    let log_path = layout.broker_log_path();
    if let Err(err) = crate::logging::init_file(
        &log_path,
        settings.log_max_mb.saturating_mul(1024 * 1024),
        &settings.log_level,
    ) {
        crate::logging::init_stderr();
        tracing::warn!(error = %err, path = %log_path.display(), "cannot open the broker log");
    }
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        pid = std::process::id(),
        config = ?context.config_path(),
        env_overrides = ?context.env_overrides(),
        llm_enabled = context.config().llm.is_enabled(),
        "workbee broker starting"
    );

    let config = BrokerConfig::new(layout.clone())
        .with_workbee_config(context.config())
        .with_runtime(runtime.clone())
        .with_config_fingerprint(context.fingerprint())
        .with_log_file(log_path);

    let events = tokio::sync::broadcast::channel(256).0;
    let scheduler = Arc::new(Scheduler::new(
        config.limits.max_io_concurrency,
        config.limits.max_exec_concurrency,
        Arc::new(RamGate::new(
            Arc::new(SysinfoProbe::default()),
            config.limits.min_free_ram_ratio,
        )),
    ));
    let cache = Arc::new(ReadCache::new(config.cache_bytes));
    // One registry shared by the broker and the Agent Loop runner: the broker routes the ACP
    // client's answer here, and the runner's `tools.publishPr` waits on the same instance.
    let publish_confirmations = workbee_broker::agent::confirmations::shared();

    let broker = Broker::builder(config)
        .runner(build_runner(
            context.config(),
            &layout,
            context.managed_dir().map(Path::to_path_buf),
            Arc::clone(&scheduler),
            Arc::clone(&cache),
            events.clone(),
            Arc::clone(&publish_confirmations),
        ))
        .publish_confirmations(publish_confirmations)
        .scheduler(scheduler)
        .cache(cache)
        .event_sender(events)
        .build()?;
    let stop = broker.shutdown_token();
    spawn_signal_handler(stop.clone(), Arc::clone(&broker));

    // Serve first: `Broker::run` owns the socket bind, and the socket is what a client can
    // actually observe. The lock is taken right after the socket is live, which is also the
    // moment the launcher that started this process releases its own hold on it.
    let served = {
        let broker = Arc::clone(&broker);
        tokio::spawn(async move { broker.run().await })
    };
    let _lock = hold_single_instance_lock(&runtime).await;

    match served.await {
        Ok(result) => result.map_err(DaemonError::from),
        Err(err) => Err(DaemonError::Broker(BrokerError::TaskJoin(err.to_string()))),
    }
}

/// Leaves the reason a daemon could not start where its launcher looks after a timeout.
fn record_startup_error(runtime: &RuntimePaths, reason: &str) {
    let _ = runtime.ensure_dir();
    let _ = std::fs::write(runtime.startup_error_path(), reason);
}

/// Holds `broker.lock` for the daemon's lifetime.
///
/// A launcher keeps the lock from `try_spawn` until its first successful connection, so the daemon
/// cannot take it before the socket is live without deadlocking its own parent. The socket remains
/// the authority on "only one broker": `Broker::run` refuses to bind when a live broker already
/// listens. The lock is the second half of that guarantee, because a client holding it is allowed
/// to remove a socket it believes is stale.
async fn hold_single_instance_lock(runtime: &RuntimePaths) -> Option<SingleInstanceLock> {
    let deadline = Instant::now() + LOCK_HANDOVER_TIMEOUT;
    loop {
        match SingleInstanceLock::try_acquire(runtime.lock_path()) {
            Ok(Some(lock)) => return Some(lock),
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(error = %err, "could not acquire the broker single-instance lock");
                return None;
            }
        }
        if Instant::now() >= deadline {
            tracing::warn!(
                timeout = ?LOCK_HANDOVER_TIMEOUT,
                "another process still holds the broker lock; serving without it"
            );
            return None;
        }
        tokio::time::sleep(LOCK_HANDOVER_POLL).await;
    }
}

/// Wires the real Agent Loop when `[llm]` (or `WORKBEE_LLM_BASE_URL`) configures an endpoint, and
/// reports `runner_unavailable` otherwise instead of pretending a session ran.
fn build_runner(
    config: &WorkbeeConfig,
    layout: &StorageLayout,
    managed_dir: Option<PathBuf>,
    scheduler: Arc<Scheduler>,
    cache: Arc<ReadCache>,
    events: tokio::sync::broadcast::Sender<EventFrame>,
    publish_confirmations: Arc<PublishConfirmations>,
) -> Arc<dyn DynSessionRunner> {
    if config.llm.is_enabled() {
        let loop_config =
            AgentLoopConfig::new(config.clone(), layout.clone()).with_managed_dir(managed_dir);
        Arc::new(AgentLoopRunner::new(
            loop_config,
            scheduler,
            cache,
            events,
            publish_confirmations,
        ))
    } else {
        Arc::new(UnconfiguredAgentLoop)
    }
}

/// Stops the daemon on `SIGTERM`/`SIGINT` and survives `SIGHUP`.
///
/// The broker is shared by every client on a runtime directory and outlives the client that
/// happened to spawn it, so a hangup aimed at a terminal session is not an instruction to stop
/// serving other clients. `SIGHUP` therefore gets a no-op handler instead of the default action,
/// which would kill the daemon and every prompt running on it. The stop signals are recorded on the
/// broker so the shutdown line names the signal, not just the fact that it stopped.
fn spawn_signal_handler(stop: CancellationToken, broker: Arc<Broker>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        tokio::spawn(async move {
            let mut terminate = match signal(SignalKind::terminate()) {
                Ok(signal) => signal,
                Err(err) => {
                    tracing::warn!(error = %err, "SIGTERM handler is unavailable");
                    let _ = tokio::signal::ctrl_c().await;
                    broker.record_shutdown_signal("SIGINT");
                    stop.cancel();
                    return;
                }
            };
            // The default action for `SIGHUP` terminates the process; the channel exists only to
            // install a handler that ignores it.
            let mut hangup = match signal(SignalKind::hangup()) {
                Ok(signal) => Some(signal),
                Err(err) => {
                    tracing::warn!(error = %err, "SIGHUP cannot be ignored by this process");
                    None
                }
            };
            // Registering `ctrl_c` up front keeps `SIGINT` and `SIGTERM` race-free: once both streams
            // exist, whichever arrives first is observed instead of hitting the default action.
            let interrupt = tokio::signal::ctrl_c();
            tokio::pin!(interrupt);
            let shutdown_signal = loop {
                tokio::select! {
                    _ = &mut interrupt => break "SIGINT",
                    _ = terminate.recv() => break "SIGTERM",
                    () = recv_hangup(&mut hangup) => {
                        tracing::info!(
                            "ignoring SIGHUP: this broker serves every client and must outlive the \
                             terminal session that launched it"
                        );
                    }
                }
            };
            broker.record_shutdown_signal(shutdown_signal);
            tracing::info!(signal = shutdown_signal, "broker shutdown requested");
            stop.cancel();
        });
    }
    #[cfg(not(unix))]
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        broker.record_shutdown_signal("SIGINT");
        stop.cancel();
    });
}

/// Waits for the next `SIGHUP`, or forever when the handler could not be installed.
#[cfg(unix)]
async fn recv_hangup(hangup: &mut Option<tokio::signal::unix::Signal>) {
    match hangup {
        Some(signal) => {
            signal.recv().await;
        }
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Short-path tempdir for Unix-socket-length-sensitive tests: prefers `/tmp` (keeps UDS
    /// paths under the limit outside the sandbox), falls back to the default temp dir when
    /// `/tmp` is not writable (inside a sandbox).
    fn short_tempdir() -> std::io::Result<tempfile::TempDir> {
        match tempfile::tempdir_in("/tmp") {
            Ok(dir) => Ok(dir),
            Err(_) => tempfile::tempdir(),
        }
    }

    fn task() -> SessionTask {
        SessionTask {
            session_id: "sess_test".to_string(),
            working_dir: std::path::PathBuf::from("/"),
            repo_root: std::path::PathBuf::from("/"),
            prompt: "noop".to_string(),
            images: Vec::new(),
            model: None,
            project_id: None,
            work_id: None,
            tags: std::collections::BTreeMap::new(),
            scope_paths: Vec::new(),
            limits: workbee_broker::protocol::EffectiveLimits {
                profile: workbee_core::PolicyProfile::Scout,
                max_steps: 1,
                timeout_secs: 1,
                max_context_tokens: 1,
                skills: Vec::new(),
                use_worktree: false,
                keep_worktree: false,
                allow_publish_pr: false,
            },
            acceptance: Vec::new(),
            system_prompt_append: None,
            additional_directories: Vec::new(),
            env: std::collections::BTreeMap::new(),
            worktree_path: None,
            branch_name: None,
            base_commit: None,
            batch_id: None,
            output_schema: None,
            cost: std::sync::Arc::new(workbee_broker::cost::CostLedger::default()),
            cancel: CancellationToken::new(),
        }
    }

    #[tokio::test]
    async fn unconfigured_runner_reports_runner_unavailable() {
        let err = UnconfiguredAgentLoop
            .run(task(), Arc::new(SessionMeter::new()))
            .await
            .expect_err("an unconfigured daemon must not invent a result");
        assert!(matches!(err, BrokerError::RunnerUnavailable));
    }

    #[tokio::test]
    async fn lock_handover_waits_for_a_launcher_that_is_still_starting() {
        let tmp = short_tempdir().expect("short /tmp dir");
        let runtime = RuntimePaths::new(tmp.path().join("run"));
        runtime.ensure_dir().expect("runtime dir");

        let held = SingleInstanceLock::try_acquire(runtime.lock_path())
            .expect("acquire")
            .expect("lock is free");
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            drop(held);
        });

        let lock = hold_single_instance_lock(&runtime)
            .await
            .expect("the daemon must eventually own the lock");
        assert_eq!(lock.path(), runtime.lock_path());
        release.await.expect("release task");
    }

    #[test]
    fn a_live_daemon_makes_a_second_start_a_no_op() {
        // `Broker::run` refuses to bind over a live socket; the daemon maps that to success so a
        // racing client that lost the spawn race does not fail its own wrapper.
        let err = BrokerError::AlreadyRunning;
        assert!(matches!(
            DaemonError::from(err),
            DaemonError::AlreadyRunning
        ));
    }

    #[test]
    fn already_running_is_not_reported_as_a_broker_failure() {
        let err = BrokerError::AlreadyRunning;
        assert!(matches!(
            DaemonError::from(err),
            DaemonError::AlreadyRunning
        ));
        let err = BrokerError::NotRunning;
        assert!(matches!(DaemonError::from(err), DaemonError::Broker(_)));
    }
}
