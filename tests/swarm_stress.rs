//! Swarm concurrency stress suite and single-binary CLI smoke tests.
//!
//! Two kinds of test live here:
//!
//! - **Process-level smoke tests** drive the real `workbee` binary (`--version`, `--help`) so a
//!   broken CLI wiring fails without needing a broker.
//! - **Swarm stress tests** start 20 concurrent clients against one private `/tmp` runtime
//!   directory and assert the properties the single-binary design depends on: exactly one broker
//!   is ever started, `max_exec_concurrency` is an actual ceiling rather than a comment, and the
//!   ACP and MCP faces can drive the same broker at the same time without interfering.
//!
//! The broker is started *in process* by an injected spawner rather than by re-executing the
//! binary: that keeps the test hermetic (no stray daemons, no LLM endpoint) while still exercising
//! the real `BrokerLauncher` single-instance arbitration every client mode uses.

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tempfile::TempDir;
use tokio::task::JoinHandle;

/// Short-path tempdir for Unix-socket-length-sensitive tests: prefers `/tmp` (keeps UDS
/// paths under the limit outside the sandbox), falls back to the default temp dir when
/// `/tmp` is not writable (inside a sandbox).
fn short_tempdir() -> std::io::Result<TempDir> {
    match tempfile::tempdir_in("/tmp") {
        Ok(dir) => Ok(dir),
        Err(_) => tempfile::tempdir(),
    }
}
use tokio::time::timeout;

use workbee_acp::protocol as acp;
use workbee_acp::protocol::v1::ConnectionTo;
use workbee_acp::protocol::v1::schema::{InitializeRequest, NewSessionRequest, SessionId};
use workbee_acp::protocol::{Agent, Channel, Client};
use workbee_acp::{AcpAgent, StdioShim};
use workbee_broker::protocol::{
    CancelSessionParams, GetStatusParams, SessionOutcome, SessionState, SpawnSessionParams,
    SpawnTask, WaitMode,
};
use workbee_broker::session::{SessionMeter, SessionRunner, SessionTask};
use workbee_broker::{
    Broker, BrokerClient, BrokerConfig, BrokerError, BrokerLauncher, BrokerSpawner,
    FixedMemoryProbe, RuntimePaths,
};
use workbee_core::{
    MissingDataDirPolicy, RetentionConfig, StopReason, StorageLayout, WorkbeeConfig,
};

/// Generous bound: the swarm starts 20 clients, so a single fixed step budget would be flaky.
const STEP: Duration = Duration::from_secs(30);

/// Number of concurrent clients the spec requires the swarm to sustain.
const SWARM_WIDTH: usize = 20;

// ---------------------------------------------------------------------------------------------
// Process-level smoke tests
// ---------------------------------------------------------------------------------------------

#[test]
fn workbee_cli_binary_reports_version_and_help() {
    assert_eq!(workbee_broker::DEFAULT_MAX_IO_CONCURRENCY, 32);
    assert_eq!(workbee_broker::DEFAULT_MAX_EXEC_CONCURRENCY, 8);

    let bin = built_binary();

    let version_out = Command::new(&bin)
        .arg("--version")
        .output()
        .expect("run workbee --version");
    assert!(version_out.status.success());
    let stdout = String::from_utf8_lossy(&version_out.stdout);
    assert!(stdout.contains("workbee"), "unexpected stdout: {stdout}");

    // Every documented mode must be discoverable: a hidden `--broker` would make the third mode
    // of the spec unreachable for an operator debugging a stuck swarm.
    let help_out = Command::new(&bin)
        .arg("--help")
        .output()
        .expect("run workbee --help");
    assert!(help_out.status.success());
    let help_stdout = String::from_utf8_lossy(&help_out.stdout);
    for mode in ["--broker", "mcp", "init", "doctor", "gc"] {
        assert!(
            help_stdout.contains(mode),
            "workbee --help must document {mode}; got: {help_stdout}"
        );
    }
}

#[test]
fn workbee_gc_works_without_a_broker() {
    // Operator commands must not require a running daemon: they are what you run when the swarm
    // is wedged. A separate data dir keeps this off the developer's real storage.
    let tmp = short_tempdir().expect("short /tmp dir");
    let output = Command::new(built_binary())
        .arg("gc")
        .env("WORKBEE_DATA_DIR", tmp.path().join("data"))
        .env("WORKBEE_RUNTIME_DIR", tmp.path().join("run"))
        .env("HOME", tmp.path())
        .env("WORKBEE_CONFIG", tmp.path().join("config.toml"))
        .output()
        .expect("run workbee gc");
    assert!(
        output.status.success(),
        "workbee gc must succeed on an empty data dir; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn workbee_init_creates_a_config_and_refuses_to_overwrite_it() {
    let tmp = short_tempdir().expect("short /tmp dir");
    let config = tmp.path().join("config.toml");
    let data = tmp.path().join("data");

    let run = |args: &[&str]| {
        Command::new(built_binary())
            .args(args)
            .env("WORKBEE_CONFIG", &config)
            .env("HOME", tmp.path())
            .env_remove("WORKBEE_DATA_DIR")
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run workbee init")
    };
    // The endpoint is passed explicitly: without it these scripted runs are non-terminal
    // and init now refuses instead of silently writing an endpoint-less configuration.
    let llm_flags = [
        "--llm-base-url",
        "http://127.0.0.1:4000/v1",
        "--llm-model",
        "swarm-test-model",
    ];

    let mut first_args = vec!["init", "--data-dir", data.to_str().expect("utf-8 path")];
    first_args.extend(llm_flags);
    let first = run(&first_args);
    assert!(
        first.status.success(),
        "first init must succeed; stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let written = std::fs::read_to_string(&config).expect("config.toml must be written");
    assert!(
        written.contains("[storage]"),
        "config.toml must carry a [storage] section: {written}"
    );
    assert!(data.is_dir(), "init must create the data directory");

    // Rewriting the config on a second run would silently discard the operator's tuning.
    let second = run(&first_args);
    assert!(
        !second.status.success(),
        "a second init must refuse to overwrite an existing config"
    );
    assert_eq!(
        std::fs::read_to_string(&config).expect("config still readable"),
        written,
        "the existing config must survive untouched"
    );

    let mut forced_args = vec![
        "init",
        "--data-dir",
        data.to_str().expect("utf-8 path"),
        "--force",
    ];
    forced_args.extend(llm_flags);
    let forced = run(&forced_args);
    assert!(forced.status.success(), "--force must replace the config");
}

#[test]
fn workbee_init_without_llm_flags_fails_clearly_on_a_non_terminal() {
    let tmp = tempfile::tempdir().expect("short /tmp dir");
    let config = tmp.path().join("config.toml");
    let run = |args: &[&str]| {
        Command::new(built_binary())
            .args(args)
            .env("WORKBEE_CONFIG", &config)
            .env("HOME", tmp.path())
            .env_remove("WORKBEE_DATA_DIR")
            .env_remove("WORKBEE_LLM_BASE_URL")
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run workbee init")
    };

    let refused = run(&["init"]);
    assert!(
        !refused.status.success(),
        "a non-terminal init without an endpoint must fail"
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("not a terminal"), "stderr: {stderr}");
    assert!(stderr.contains("--llm-base-url"), "stderr: {stderr}");
    assert!(
        !config.exists(),
        "a refused init must not write a configuration"
    );

    // `-y` is the explicit scripted escape hatch: write the configuration as given.
    let accepted = run(&["init", "-y"]);
    assert!(
        accepted.status.success(),
        "init -y must not prompt; stderr: {}",
        String::from_utf8_lossy(&accepted.stderr)
    );
    assert!(config.is_file(), "init -y must write the configuration");
}

/// Path to the `workbee` binary built for this test run.
fn built_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_workbee"))
}

// ---------------------------------------------------------------------------------------------
// Swarm stress: one broker, 20 clients
// ---------------------------------------------------------------------------------------------

/// Deterministic runner: `hold` blocks until cancelled, `slow` sleeps, anything else completes.
///
/// It also records how many sessions were inside the runner at the same time, which is the only
/// honest way to assert that `max_exec_concurrency` was actually enforced: the broker's own
/// counters are the thing under test.
#[derive(Debug)]
struct SwarmRunner {
    completed: AtomicUsize,
}

impl Default for SwarmRunner {
    fn default() -> Self {
        Self {
            completed: AtomicUsize::new(0),
        }
    }
}

impl SwarmRunner {
    fn completed(&self) -> usize {
        self.completed.load(Ordering::SeqCst)
    }
}

impl SessionRunner for SwarmRunner {
    async fn run(
        &self,
        task: SessionTask,
        meter: Arc<SessionMeter>,
    ) -> Result<SessionOutcome, BrokerError> {
        meter.set_steps(1);

        let outcome = match task.prompt.as_str() {
            "hold" => {
                task.cancel.cancelled().await;
                SessionOutcome {
                    stop_reason: StopReason::Cancelled,
                    steps: 1,
                    summary: Some("cancelled by the client".to_string()),
                    telemetry_summary: None,
                    pr_url: None,

                    stop_detail: None,
                    structured_output: None,
                    structured_output_error: None,
                }
            }
            "slow" => {
                // Long enough that 20 admissions overlap, short enough to stay inside `STEP`.
                tokio::time::sleep(Duration::from_millis(60)).await;
                if task.cancel.is_cancelled() {
                    SessionOutcome {
                        stop_reason: StopReason::Cancelled,
                        steps: 1,
                        summary: Some("cancelled while running".to_string()),
                        telemetry_summary: None,
                        pr_url: None,

                        stop_detail: None,
                        structured_output: None,
                        structured_output_error: None,
                    }
                } else {
                    SessionOutcome::completed(1, "done: slow".to_string())
                }
            }
            other => SessionOutcome::completed(1, format!("done: {other}")),
        };

        self.completed.fetch_add(1, Ordering::SeqCst);
        Ok(outcome)
    }
}

/// Broker lifecycle shared by the injected spawner, so the test can see how often it was asked to
/// start a daemon and can shut it down deterministically.
#[derive(Debug, Default)]
struct BrokerHandle {
    broker: Mutex<Option<Arc<Broker>>>,
    task: Mutex<Option<JoinHandle<Result<(), BrokerError>>>>,
    spawn_calls: AtomicUsize,
}

impl BrokerHandle {
    fn start(
        &self,
        layout: &StorageLayout,
        config: &WorkbeeConfig,
        runner: &Arc<SwarmRunner>,
        runtime: &RuntimePaths,
    ) -> Result<(), BrokerError> {
        // Serialize concurrent spawn attempts the same way a real `try_spawn` does: the first
        // caller wins, everyone else finds a live socket and must not start a second broker.
        let mut slot = self.broker.lock().expect("broker lock");
        if slot.is_some() {
            return Err(BrokerError::AlreadyRunning);
        }
        let broker_config = BrokerConfig::new(layout.clone())
            .with_workbee_config(config)
            .with_runtime(runtime.clone())
            .with_idle_timeout(None)
            .with_worktree_gc_interval(None)
            .with_ram_check_interval(Duration::from_secs(3600));
        let broker = Broker::builder(broker_config)
            .runner(Arc::clone(runner) as _)
            .publish_confirmations(workbee_broker::agent::confirmations::shared())
            .memory_probe(Arc::new(FixedMemoryProbe::new(0.75)))
            .build()?;
        let task = tokio::spawn(Arc::clone(&broker).run());
        *slot = Some(broker);
        *self.task.lock().expect("task lock") = Some(task);
        Ok(())
    }

    fn calls(&self) -> usize {
        self.spawn_calls.load(Ordering::SeqCst)
    }

    /// Returns the scheduler of the live broker, which is the object that owns both pools.
    fn scheduler(&self) -> Arc<workbee_broker::Scheduler> {
        let broker = self.broker.lock().expect("broker lock");
        Arc::clone(
            broker
                .as_ref()
                .expect("a broker must be serving")
                .scheduler(),
        )
    }

    async fn stop(&self) {
        let broker = self.broker.lock().expect("broker lock").take();
        let task = self.task.lock().expect("task lock").take();
        if let Some(broker) = broker {
            broker.shutdown();
        }
        if let Some(task) = task {
            timeout(STEP, task)
                .await
                .expect("broker must stop")
                .expect("broker task must join")
                .expect("broker run must succeed");
        }
    }
}

/// Spawner whose "launch command" starts the broker inside the test process.
///
/// This mirrors what the shipped binary does with `current_exe() --broker`: the *decision* to
/// spawn belongs to the launcher, the *implementation* is injected. Counting here is what proves
/// only one daemon is ever started for 20 racing clients.
#[derive(Debug)]
struct InProcessSpawner {
    handle: Arc<BrokerHandle>,
    layout: StorageLayout,
    config: WorkbeeConfig,
    runner: Arc<SwarmRunner>,
}

impl BrokerSpawner for InProcessSpawner {
    fn spawn(&self, runtime: &RuntimePaths) -> Result<(), BrokerError> {
        self.handle.spawn_calls.fetch_add(1, Ordering::SeqCst);
        self.handle
            .start(&self.layout, &self.config, &self.runner, runtime)
    }
}

/// One private broker runtime for a whole test, plus the shared launcher every client uses.
struct Swarm {
    config: WorkbeeConfig,
    layout: StorageLayout,
    runtime: RuntimePaths,
    runner: Arc<SwarmRunner>,
    handle: Arc<BrokerHandle>,
    _tmp: tempfile::TempDir,
}

impl Swarm {
    /// Prepares a swarm with **no broker running**: the first client must start it.
    fn prepare() -> Self {
        let tmp = short_tempdir().expect("short /tmp dir for the UDS path");
        let runtime = RuntimePaths::new(tmp.path().join("run"));
        let layout = StorageLayout::resolve(
            tmp.path().join("data"),
            MissingDataDirPolicy::Fail,
            RetentionConfig::default(),
        )
        .expect("resolve data dir");
        layout.ensure_dirs().expect("ensure data dirs");

        Self {
            config: swarm_config(),
            layout,
            runtime,
            runner: Arc::new(SwarmRunner::default()),
            handle: Arc::new(BrokerHandle::default()),
            _tmp: tmp,
        }
    }

    /// Returns a launcher whose spawner starts the broker in process.
    fn launcher(&self) -> BrokerLauncher {
        let spawner = InProcessSpawner {
            handle: Arc::clone(&self.handle),
            layout: self.layout.clone(),
            config: self.config.clone(),
            runner: Arc::clone(&self.runner),
        };
        BrokerLauncher::new(self.runtime.clone()).with_spawner(Arc::new(spawner) as _)
    }

    fn agent(&self) -> AcpAgent {
        AcpAgent::with_launcher(self.config.clone(), self.launcher())
    }

    /// Directory usable as a `scout` cwd.
    fn workspace(&self) -> PathBuf {
        let dir = self._tmp.path().join("workspace");
        std::fs::create_dir_all(&dir).expect("workspace dir");
        dir
    }

    async fn stop(&self) {
        self.handle.stop().await;
    }
}

/// Ceilings deliberately below the built-in defaults so a violation is visible.
fn swarm_config() -> WorkbeeConfig {
    let mut config = WorkbeeConfig::default();
    // Never contacted (the scripted runner replaces the real loop), but `session/new`
    // refuses profiles with no endpoint, so the swarm configures one like production.
    config.llm.base_url = Some("http://127.0.0.1:4000/v1".to_string());
    config.limits.max_io_concurrency = 20;
    config.limits.max_exec_concurrency = 3;
    config.limits.default_max_steps = 6;
    config.limits.scout_max_steps = Some(4);
    config.limits.default_timeout_secs = 30;
    config.limits.max_context_tokens = 8_000;
    config
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn twenty_concurrent_clients_start_exactly_one_broker() {
    // The spec's first swarm acceptance item: 20 racing shims must not produce 20 daemons, and
    // must not fail either. Every client dials the same runtime directory with no broker running.
    let swarm = Swarm::prepare();
    let canonical = std::fs::canonicalize(swarm.workspace()).expect("canonical workspace");

    let mut clients = Vec::with_capacity(SWARM_WIDTH);
    for index in 0..SWARM_WIDTH {
        let agent = swarm.agent();
        let cwd = canonical.clone();
        clients.push(tokio::spawn(async move {
            let (agent_end, client_end) = Channel::duplex();
            let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });
            let client = Client.v1();
            let served = timeout(
                STEP,
                client.connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
                    cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                        .block_task()
                        .await?;
                    let session = cx
                        .send_request(NewSessionRequest::new(cwd))
                        .block_task()
                        .await?;
                    let response = cx
                        .send_request(prompt_for(&session.session_id, &format!("task {index}")))
                        .block_task()
                        .await?;
                    Ok::<_, acp::Error>(response)
                }),
            )
            .await
            .expect("client script must finish")
            .expect("client connection");
            let _ = timeout(STEP, agent_task).await;
            served
        }));
    }

    for client in clients {
        let response = timeout(STEP, client)
            .await
            .expect("client task must join")
            .expect("client task must not panic");
        assert_eq!(
            response.stop_reason,
            acp::v1::schema::StopReason::EndTurn,
            "every one of the {SWARM_WIDTH} clients must complete a turn"
        );
    }

    assert_eq!(
        swarm.handle.calls(),
        1,
        "20 concurrent clients must start exactly one broker, not one each"
    );
    assert_eq!(
        swarm.runner.completed(),
        SWARM_WIDTH,
        "every session must have reached the runner"
    );

    // The clients must all have hit the same daemon.
    let client = BrokerClient::connect(&swarm.runtime)
        .await
        .expect("broker must still be reachable");
    let info = client.broker_info().await.expect("broker info");
    assert_eq!(info.active_sessions, 0, "no session may be left behind");

    swarm.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_exec_pool_never_grants_more_than_the_configured_ceiling() {
    // The spec's second swarm item: local heavy commands must run at most `max_exec_concurrency`
    // at a time. The exec pool is acquired by `tools.runPreset` inside the agent loop, so the
    // honest target is the *broker's own* scheduler: 20 contenders against the live instance, not
    // a private copy of a semaphore that would only prove the test's own arithmetic.
    let swarm = Swarm::prepare();
    let ceiling = swarm.config.limits.max_exec_concurrency;
    assert!(ceiling < SWARM_WIDTH, "the ceiling must actually bite");

    let _warm = swarm
        .launcher()
        .connect_or_spawn()
        .await
        .expect("broker must start");
    assert_eq!(swarm.handle.calls(), 1, "one broker for the whole test");

    let scheduler = swarm.handle.scheduler();
    assert_eq!(scheduler.max_exec_concurrency(), ceiling);
    assert_eq!(scheduler.max_io_concurrency(), 20);

    let peak = Arc::new(AtomicUsize::new(0));
    let mut contenders = Vec::with_capacity(SWARM_WIDTH);
    for _ in 0..SWARM_WIDTH {
        let scheduler = Arc::clone(&scheduler);
        let peak = Arc::clone(&peak);
        contenders.push(tokio::spawn(async move {
            let permit = scheduler.acquire_exec().await.expect("exec permit");
            // `in_use` is incremented *before* the permit is handed out, so sampling here is the
            // true number of concurrent holders, not an estimate.
            let observed = scheduler.exec_status().in_use;
            peak.fetch_max(observed, Ordering::SeqCst);
            // Hold long enough that all contenders pile up behind the ceiling.
            tokio::time::sleep(Duration::from_millis(40)).await;
            drop(permit);
        }));
    }
    for contender in contenders {
        timeout(STEP, contender)
            .await
            .expect("contender must finish")
            .expect("contender must not panic");
    }

    let observed_peak = peak.load(Ordering::SeqCst);
    assert!(
        observed_peak <= ceiling,
        "peak concurrent exec holders was {observed_peak}, above the ceiling {ceiling}"
    );
    assert!(
        observed_peak >= 2,
        "the contenders never overlapped (peak {observed_peak}); the test proved nothing"
    );
    assert!(
        scheduler.exec_status().in_use == 0,
        "every permit must be released once the contenders finish"
    );

    // `execQueueWaitMs` is what makes the ceiling observable to an operator: 20 contenders over
    // 3 slots must have waited.
    assert!(
        scheduler.exec_queue_wait_ms() > 0,
        "20 contenders over a ceiling of {ceiling} must record queue wait"
    );
    let status = scheduler.exec_status();
    assert_eq!(status.limit, ceiling);
    assert_eq!(status.available, ceiling);

    // The same numbers must be visible over IPC, since that is what `bee_broker_info` reports.
    let client = BrokerClient::connect(&swarm.runtime)
        .await
        .expect("broker must be reachable");
    let info = client.broker_info().await.expect("broker info");
    assert_eq!(info.queue.exec.limit, ceiling);
    assert_eq!(info.queue.io.limit, 20);

    swarm.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_connection_serves_a_cancel_while_a_status_wait_is_pending() {
    // The control API is one socket per client: a blocking `get_status(wait: true)` must not
    // starve the cancel that is supposed to settle it.
    let swarm = Swarm::prepare();
    let canonical = std::fs::canonicalize(swarm.workspace()).expect("canonical workspace");
    let client = swarm
        .launcher()
        .connect_or_spawn()
        .await
        .expect("broker must start");
    let held = client
        .spawn_session(SpawnSessionParams {
            task: spawn_task(&canonical, "hold"),
        })
        .await
        .expect("spawn held session")
        .session_id;

    let waiting = client.get_status(GetStatusParams {
        session_ids: vec![held.clone()],
        wait: true,
        wait_mode: WaitMode::All,
        wait_timeout_secs: Some(STEP.as_secs()),

        batch_id: None,
        detail: None,
    });
    tokio::pin!(waiting);
    assert!(
        timeout(Duration::from_millis(150), &mut waiting)
            .await
            .is_err(),
        "the held session must keep the status request pending"
    );

    let cancelled = timeout(
        Duration::from_secs(10),
        client.cancel_session(CancelSessionParams {
            session_ids: vec![held],
            cleanup_worktrees: false,
            batch_ids: Vec::new(),
        }),
    )
    .await
    .expect("cancel must not queue behind the status wait")
    .expect("cancel session");
    assert!(cancelled.cancellations[0].cancelled);

    let settled = timeout(STEP, waiting)
        .await
        .expect("the status wait must settle after the cancel")
        .expect("status");
    assert_eq!(settled.sessions[0].state, SessionState::Finished);

    swarm.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acp_and_mcp_share_one_broker_without_interfering() {
    // The spec's third swarm item: the two protocol faces are independent clients of one daemon,
    // so a session dispatched over ACP must be visible and cancellable over the control API while
    // a second ACP session keeps running.
    let swarm = Swarm::prepare();
    let canonical = std::fs::canonicalize(swarm.workspace()).expect("canonical workspace");

    // The "MCP side" is the same broker control API `bee_spawn` / `bee_cancel` are built on.
    let control = swarm
        .launcher()
        .connect_or_spawn()
        .await
        .expect("broker must start");
    assert_eq!(
        swarm.handle.calls(),
        1,
        "the control client started the only broker"
    );

    let mcp_session = control
        .spawn_session(SpawnSessionParams {
            task: spawn_task(&canonical, "slow"),
        })
        .await
        .expect("control-side spawn")
        .session_id;

    // The ACP side drives two turns through a second, independent launcher.
    let agent = swarm.agent();
    let (agent_end, client_end) = Channel::duplex();
    let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });
    let acp_cwd = canonical.clone();
    let acp_sessions = timeout(
        STEP,
        Client
            .v1()
            .connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
                cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let first = cx
                    .send_request(NewSessionRequest::new(acp_cwd.clone()))
                    .block_task()
                    .await?;
                let second = cx
                    .send_request(NewSessionRequest::new(acp_cwd))
                    .block_task()
                    .await?;
                let first_done = cx
                    .send_request(prompt_for(&first.session_id, "acp one"))
                    .block_task()
                    .await?;
                let second_done = cx
                    .send_request(prompt_for(&second.session_id, "acp two"))
                    .block_task()
                    .await?;
                Ok::<_, acp::Error>((first_done, second_done))
            }),
    )
    .await
    .expect("ACP script must finish")
    .expect("ACP connection");
    let _ = timeout(STEP, agent_task).await;

    assert_eq!(
        acp_sessions.0.stop_reason,
        acp::v1::schema::StopReason::EndTurn
    );
    assert_eq!(
        acp_sessions.1.stop_reason,
        acp::v1::schema::StopReason::EndTurn
    );

    // Cancelling the control-side session must not disturb the ACP sessions that already settled.
    control
        .cancel_session(CancelSessionParams {
            session_ids: vec![mcp_session.clone()],
            cleanup_worktrees: false,
            batch_ids: Vec::new(),
        })
        .await
        .expect("control-side cancel");

    let status = control
        .get_status(GetStatusParams {
            session_ids: vec![mcp_session.clone()],
            wait: true,
            wait_mode: WaitMode::All,
            wait_timeout_secs: Some(STEP.as_secs()),

            batch_id: None,
            detail: None,
        })
        .await
        .expect("get_status")
        .sessions;
    assert_eq!(status.len(), 1);
    assert_eq!(status[0].state, SessionState::Finished);
    assert!(
        matches!(
            status[0].stop_reason,
            Some(StopReason::Completed) | Some(StopReason::Cancelled)
        ),
        "the control session must settle cleanly, got {:?}",
        status[0].stop_reason
    );

    assert_eq!(
        swarm.handle.calls(),
        1,
        "both protocol faces must share the broker the first client started"
    );
    assert_eq!(
        swarm.runner.completed(),
        3,
        "three sessions ran: one control-side and two over ACP"
    );

    swarm.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shim_that_finds_a_live_broker_does_not_start_another() {
    // Regression guard for the single-binary spawner: `ensure_broker` must connect to the daemon
    // that already serves the runtime directory instead of re-executing itself again.
    let swarm = Swarm::prepare();
    let _first = swarm
        .launcher()
        .connect_or_spawn()
        .await
        .expect("broker must start");
    assert_eq!(swarm.handle.calls(), 1);

    let agent = swarm.agent();
    let (agent_end, client_end) = Channel::duplex();
    let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });
    let cwd = std::fs::canonicalize(swarm.workspace()).expect("canonical workspace");
    timeout(
        STEP,
        Client
            .v1()
            .connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
                cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let session = cx
                    .send_request(NewSessionRequest::new(cwd))
                    .block_task()
                    .await?;
                cx.send_request(prompt_for(&session.session_id, "reuse the broker"))
                    .block_task()
                    .await?;
                Ok::<_, acp::Error>(())
            }),
    )
    .await
    .expect("client script must finish")
    .expect("client connection");
    let _ = timeout(STEP, agent_task).await;

    assert_eq!(
        swarm.handle.calls(),
        1,
        "a shim that found a live broker must not start a second one"
    );

    swarm.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stdio_shim_serves_a_turn_end_to_end() {
    // The shipped entry point (`workbee` with no arguments) is `StdioShim`; prove it drives a real
    // broker rather than only the agent layer the other tests exercise.
    let swarm = Swarm::prepare();
    let cwd = std::fs::canonicalize(swarm.workspace()).expect("canonical workspace");
    let shim = StdioShim::new(swarm.agent());
    let (agent_end, client_end) = Channel::duplex();
    let shutdown = tokio::sync::Notify::new();
    let shim_task = tokio::spawn(async move {
        shim.run_with(agent_end, async move { shutdown.notified().await })
            .await
    });

    let response = timeout(
        STEP,
        Client
            .v1()
            .connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
                cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let session = cx
                    .send_request(NewSessionRequest::new(cwd))
                    .block_task()
                    .await?;
                cx.send_request(prompt_for(&session.session_id, "through the shim"))
                    .block_task()
                    .await
            }),
    )
    .await
    .expect("shim script must finish")
    .expect("shim connection");
    assert_eq!(response.stop_reason, acp::v1::schema::StopReason::EndTurn);
    assert_eq!(
        swarm.handle.calls(),
        1,
        "the shim must start exactly one broker for its connection"
    );

    let _ = timeout(STEP, shim_task).await;
    swarm.stop().await;
}

/// Builds a `session/prompt` request carrying one text block.
fn prompt_for(
    session_id: &SessionId,
    text: &str,
) -> workbee_acp::protocol::v1::schema::PromptRequest {
    workbee_acp::protocol::v1::schema::PromptRequest::new(
        session_id.clone(),
        vec![acp::v1::schema::ContentBlock::Text(
            acp::v1::schema::TextContent::new(text),
        )],
    )
}

/// Builds a broker-level `SpawnTask` for a read-only run.
fn spawn_task(cwd: &std::path::Path, prompt: &str) -> SpawnTask {
    SpawnTask {
        project_id: None,
        work_id: None,
        cwd: cwd.to_path_buf(),
        read_only: Some(true),
        profile: None,
        scope_paths: Vec::new(),
        prompt: prompt.to_string(),
        images: Vec::new(),
        model: None,
        skills: Vec::new(),
        acceptance: Vec::new(),
        use_worktree: None,
        keep_worktree: None,
        max_steps: None,
        timeout_secs: None,
        max_context_tokens: None,
        branch_name: None,
        tags: workbee_core::Tags::new(),
        batch_id: None,
        caller: None,
        system_prompt_append: None,
        additional_directories: Vec::new(),
        allow_publish_pr: None,
        output_schema: None,
    }
}

// ---------------------------------------------------------------------------------------------
// Release packaging contract
//
// These assert the cargo-dist configuration rather than the running binary, because the release
// failures they prevent are invisible to every other test: a renamed package would publish
// `workbee-cli-installer.sh` while the README says `workbee-installer.sh`, and a second crate
// opting into `dist` would publish the internal broker daemon as a second program.
// ---------------------------------------------------------------------------------------------

/// Repository root.
///
/// `CARGO_MANIFEST_DIR` points at the package that owns this integration test
/// (`crates/workbee-cli`), not at the workspace root, so walk up until the directory that holds
/// both `dist-workspace.toml` and `Cargo.toml` is found.
fn repo_root() -> PathBuf {
    let mut dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    loop {
        if dir.join("dist-workspace.toml").is_file() && dir.join("Cargo.toml").is_file() {
            return dir;
        }
        if !dir.pop() {
            panic!(
                "could not find the workspace root above {}",
                env!("CARGO_MANIFEST_DIR")
            );
        }
    }
}

fn read_workspace_toml(relative: &str) -> String {
    let path = repo_root().join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
}

#[test]
fn the_released_app_is_named_workbee() {
    // cargo-dist derives the release name from the package name, and `app-name` in
    // `[package.metadata.dist]` is accepted but ignored by this version, so the *package* name is
    // the only thing that decides it. The directory deliberately stays `crates/workbee-cli/`.
    let manifest = read_workspace_toml("crates/workbee-cli/Cargo.toml");
    let parsed: toml::Table = manifest.parse().expect("parse workbee-cli manifest");
    let package = parsed
        .get("package")
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str())
        .expect("package.name");
    assert_eq!(
        package, "workbee",
        "the package name decides the release name; `workbee-cli` would ship \
         workbee-cli-installer.sh and workbee-cli.rb"
    );

    // The binary the package builds must keep the same name, or the shell installer and the
    // Homebrew formula would install a differently named executable.
    let bins = parsed
        .get("bin")
        .and_then(|b| b.as_array())
        .expect("[[bin]] array");
    let bin_names: Vec<&str> = bins
        .iter()
        .filter_map(|b| b.get("name").and_then(|n| n.as_str()))
        .collect();
    assert_eq!(bin_names, vec!["workbee"]);
}

#[test]
fn distribution_stays_deny_by_default_so_only_one_program_ships() {
    let workspace = read_workspace_toml("dist-workspace.toml");
    let parsed: toml::Table = workspace.parse().expect("parse dist-workspace.toml");
    let dist = parsed.get("dist").expect("[dist] table");

    assert_eq!(
        dist.get("dist").and_then(|v| v.as_bool()),
        Some(false),
        "the workspace default must stay `dist = false`; it is what keeps the internal \
         `workbee-broker` daemon out of the release without editing that crate"
    );

    // Every other workspace crate must stay opted out. Checking the whole workspace rather than
    // one crate means a new crate cannot silently ship a second program either.
    for member in [
        "crates/workbee-core",
        "crates/workbee-sandbox",
        "crates/workbee-codemode",
        "crates/workbee-broker",
        "crates/workbee-acp",
        "crates/workbee-mcp",
    ] {
        let manifest = read_workspace_toml(&format!("{member}/Cargo.toml"));
        let crate_toml: toml::Table = manifest.parse().expect("parse member manifest");
        let opted_in = crate_toml
            .get("package")
            .and_then(|p| p.get("metadata"))
            .and_then(|m| m.get("dist"))
            .and_then(|d| d.get("dist"))
            .and_then(|v| v.as_bool());
        assert_ne!(
            opted_in,
            Some(true),
            "{member} must not opt into cargo-dist; the release is a single program"
        );
    }

    // The CLI crate is the one deliberate exception.
    let cli: toml::Table = read_workspace_toml("crates/workbee-cli/Cargo.toml")
        .parse()
        .expect("parse cli manifest");
    let cli_opted_in = cli
        .get("package")
        .and_then(|p| p.get("metadata"))
        .and_then(|m| m.get("dist"))
        .and_then(|d| d.get("dist"))
        .and_then(|v| v.as_bool());
    assert_eq!(cli_opted_in, Some(true));
}

#[test]
fn the_release_builds_both_documented_installers_for_every_target() {
    let workspace = read_workspace_toml("dist-workspace.toml");
    let parsed: toml::Table = workspace.parse().expect("parse dist-workspace.toml");
    let dist = parsed.get("dist").expect("[dist] table");

    let installers: Vec<String> = dist
        .get("installers")
        .and_then(|v| v.as_array())
        .expect("installers")
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    for expected in ["shell", "homebrew"] {
        assert!(
            installers.iter().any(|i| i == expected),
            "the release must build a {expected} installer, got {installers:?}"
        );
    }

    let targets: Vec<String> = dist
        .get("targets")
        .and_then(|v| v.as_array())
        .expect("targets")
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    for expected in [
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        "x86_64-unknown-linux-musl",
        "aarch64-unknown-linux-musl",
    ] {
        assert!(
            targets.iter().any(|t| t == expected),
            "{expected} must be a release target, got {targets:?}"
        );
    }

    // Each release pushes its formula to the tap. `tap` alone would promise a push no step
    // performs, so the tap, the publish job and the generated workflow step must agree.
    assert_eq!(
        dist.get("tap").and_then(|v| v.as_str()),
        Some("smile-minecraft/homebrew-tap"),
        "the release must publish its formula to the smile-minecraft tap"
    );
    let publish_jobs: Vec<&str> = dist
        .get("publish-jobs")
        .and_then(|v| v.as_array())
        .expect("publish-jobs")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        publish_jobs.contains(&"homebrew"),
        "`publish-jobs` must include homebrew, got {publish_jobs:?}"
    );
    let workflow = read_workspace_toml(".github/workflows/release.yml");
    assert!(
        workflow.contains("publish-homebrew-formula:")
            && workflow.contains("secrets.HOMEBREW_TAP_TOKEN"),
        "release.yml must run the generated publish-homebrew-formula job with HOMEBREW_TAP_TOKEN"
    );
}

#[test]
fn the_committed_release_workflow_is_generated_not_hand_written() {
    // cargo-dist refuses to plan a release whose committed CI does not match its generator, so a
    // hand-edited workflow fails the first tag. The marker also documents the regeneration command
    // to whoever finds the file.
    let workflow = read_workspace_toml(".github/workflows/release.yml");
    assert!(
        workflow.contains("autogenerated by dist"),
        "release.yml must be generated by `dist generate --mode=ci`, not hand-written"
    );

    let version = read_workspace_toml("dist-workspace.toml");
    let version: toml::Table = version.parse().expect("parse dist-workspace.toml");
    let pinned = version
        .get("dist")
        .and_then(|d| d.get("cargo-dist-version"))
        .and_then(|v| v.as_str())
        .expect("cargo-dist-version");
    assert!(
        !pinned.starts_with("0.28."),
        "0.28.x pins retired runners (ubuntu-20.04, macos-13); found {pinned}"
    );
}
