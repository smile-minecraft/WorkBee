//! ACP v1 end-to-end suite.
//!
//! Every test boots a real UDS broker on a private `/tmp` runtime directory with a deterministic
//! session runner (no LLM, no network) and drives the real [`AcpAgent`] through a typed ACP client
//! over an in-process duplex transport. The client sees the same JSON-RPC frames T3 Code would see
//! on the wire: `initialize`, `session/new`, `session/prompt`, `session/cancel`, `session/update`
//! notifications, and the `_meta.telemetry` payload of a completed turn.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tempfile::{TempDir, tempdir_in};

/// Short-path tempdir for Unix-socket-length-sensitive tests: prefers `/tmp` (keeps UDS
/// paths under the limit outside the sandbox), falls back to the default temp dir when
/// `/tmp` is not writable (inside a sandbox).
fn short_tempdir() -> std::io::Result<TempDir> {
    match tempdir_in("/tmp") {
        Ok(dir) => Ok(dir),
        Err(_) => tempfile::tempdir(),
    }
}
use tokio::sync::{Notify, broadcast};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};

use workbee_acp::protocol as acp;
use workbee_acp::protocol::v1::ConnectionTo;
use workbee_acp::protocol::v1::schema::{
    AuthenticateRequest, CancelNotification, ClientCapabilities, Content, ContentBlock,
    ImageContent, InitializeRequest, LoadSessionRequest, McpServer, McpServerStdio, Meta,
    NewSessionRequest, NewSessionResponse, PromptRequest, PromptResponse, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome,
    SessionConfigKind, SessionConfigOption, SessionConfigOptionValue, SessionConfigSelectOptions,
    SessionId, SessionNotification, SessionUpdate, SetSessionConfigOptionRequest, StateUpdate,
    SubagentUpdate, TextContent, ToolCallContent, ToolCallId, ToolCallStatus, ToolKind,
};
use workbee_acp::protocol::{Agent, Channel, Client, ErrorCode};
use workbee_acp::{
    AGENT_NAME, AGENT_VERSION, AcpAgent, AcpDefaults, AcpError, StdioShim, TERMINAL_AUTH_METHOD_ID,
};

use workbee_broker::agent::confirmations::{CONFIRM_PUBLISH_PR_TAG, PublishConfirmations};
use workbee_broker::protocol::{
    AgentProgress, BrokerSandboxAction, EffectiveLimits, Event, EventFrame, GetStatusParams,
    PublishPrConfirmationRequest, SandboxActionEvent, SandboxActionKind, SandboxActionPhase,
    SessionOutcome, SessionState, SessionStatus, ToolCallFinished, ToolCallOutcome,
    ToolCallStarted, WaitMode,
};
use workbee_broker::session::{SessionMeter, SessionRunner, SessionTask};
use workbee_broker::{
    Broker, BrokerClient, BrokerConfig, BrokerError, BrokerLauncher, BrokerSpawner,
    FixedMemoryProbe, RuntimePaths,
};
use workbee_core::{
    AcpConfig, MissingDataDirPolicy, PolicyProfile, RetentionConfig, StopReason, StorageLayout,
    WorkbeeConfig,
};

const STEP: Duration = Duration::from_secs(20);

/// Prompt that makes the scripted runner block until the broker cancels it.
const HOLD: &str = "hold";

/// Prompt that finishes on its own after a short delay, so a cancellation has to win the race.
const SLOW: &str = "slow";

/// Prompt that makes the scripted runner edit `README.md` and add `NOTE.md` in its worktree.
const EDIT_FILES: &str = "edit files";

/// Prompt whose session ends at the step ceiling with a report instead of a completed turn.
const MAX_STEPS: &str = "max steps";

/// Prompt that emits a scripted `execute_code` turn with sandbox-action child events.
const SANDBOX_ACTIONS: &str = "sandbox actions";

/// Prompt that asks for a publish confirmation and reports the outcome in its summary.
const ASK_CONFIRM_REPORT: &str = "ask confirm report";

/// Builds the broker frame for one scripted sandbox action.
fn sandbox_action_frame(
    session_id: &str,
    parent_call_id: &str,
    action: SandboxActionEvent,
) -> EventFrame {
    EventFrame::new(Event::SandboxAction(Box::new(BrokerSandboxAction {
        session_id: session_id.to_string(),
        run_id: "run_test".to_string(),
        parent_call_id: parent_call_id.to_string(),
        workspace_root: PathBuf::from("/workspace"),
        action,
    })))
}

/// One scripted sandbox action event with only the fields the ACP mapping reads.
fn scripted_action(
    tool_name: &str,
    kind: SandboxActionKind,
    phase: SandboxActionPhase,
    path: &str,
) -> SandboxActionEvent {
    SandboxActionEvent {
        action_id: format!("sandbox-1-{}", path.replace('/', "-")),
        step: 1,
        tool_name: tool_name.to_string(),
        kind,
        phase,
        success: true,
        title: format!("{tool_name} {path}"),
        paths: vec![PathBuf::from(path)],
        lines: vec![1],
        old_text: None,
        new_text: None,
        output_preview: None,
        error: None,
        url: None,
        command: None,
        exit_code: None,
        timed_out: None,
        truncated: false,
        summary: false,
    }
}

/// Ceiling values deliberately far below the built-in defaults so clamping is observable.
fn strict_config() -> WorkbeeConfig {
    let mut config = WorkbeeConfig::default();
    // Never contacted (the scripted runner replaces the real loop), but `session/new`
    // refuses a profile with no endpoint, so these configs name one like production does.
    config.llm.base_url = Some("http://127.0.0.1:4000/v1".to_string());
    config.limits.max_io_concurrency = 4;
    config.limits.max_exec_concurrency = 2;
    config.limits.default_max_steps = 6;
    config.limits.scout_max_steps = Some(4);
    config.limits.default_timeout_secs = 30;
    config.limits.max_context_tokens = 2_000;
    config.rules.max_explicit_skills = 1;
    config
}

/// One task the broker admitted, as the runner saw it.
#[derive(Debug, Clone)]
struct ObservedRun {
    session_id: String,
    prompt: String,
    limits: EffectiveLimits,
    scope_paths: Vec<String>,
    work_id: Option<String>,
    project_id: Option<String>,
    tags: workbee_core::Tags,
    working_dir: PathBuf,
    worktree_path: Option<PathBuf>,
    branch_name: Option<String>,
    images: Vec<workbee_broker::ImagePart>,
}

/// Deterministic runner: `hold` blocks until cancelled, anything else completes.
#[derive(Debug, Default)]
struct ScriptedRunner {
    observed: Mutex<Vec<ObservedRun>>,
    cancelled: Mutex<Vec<String>>,
    started: Notify,
    /// Broker event channel, used to emit the per-step progress a real agent loop produces.
    events: Mutex<Option<broadcast::Sender<EventFrame>>>,
    /// Confirmation registry shared with the broker by the harness; `None` until attached.
    confirmations: Mutex<Option<Arc<PublishConfirmations>>>,
    /// Every confirmation answer the runner received, in order.
    confirmation_answers: Mutex<Vec<bool>>,
}

impl ScriptedRunner {
    fn attach_events(&self, events: broadcast::Sender<EventFrame>) {
        *self.events.lock().expect("events lock") = Some(events);
    }

    fn attach_confirmations(&self, confirmations: Arc<PublishConfirmations>) {
        *self.confirmations.lock().expect("confirmations lock") = Some(confirmations);
    }

    /// Emits the broker publish-confirmation ask exactly like `tools.publishPr` does after
    /// its local prechecks, then waits for the client's answer.
    async fn ask_publish_confirmation(&self, session_id: &str) -> bool {
        // Uses the registry the harness injected (same instance the broker routes answers to);
        // a runner without one falls back to a private registry that never answers.
        let registry: Arc<PublishConfirmations> = self
            .confirmations
            .lock()
            .expect("confirmations lock")
            .clone()
            .unwrap_or_else(workbee_broker::agent::confirmations::shared);
        let confirmation_id = format!("conf-{session_id}");
        let mut pending = registry.ask(session_id, &confirmation_id);
        let sender = self.events.lock().expect("events lock").clone();
        let frame = || {
            EventFrame::new(Event::PublishPrConfirmationRequested(Box::new(
                PublishPrConfirmationRequest {
                    session_id: session_id.to_string(),
                    confirmation_id: confirmation_id.clone(),
                    branch_name: "feat/test".to_string(),
                    changed_file_count: 2,
                    commit_message_title: "feat: test".to_string(),
                    pr_title: "feat: test".to_string(),
                    timeout_secs: 300,
                },
            )))
        };
        // The ACP side subscribes slightly after spawn; rebroadcast until it answers (the ACP
        // side dedupes by confirmation id, so the user still sees exactly one ask).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(sender) = &sender {
                let _ = sender.send(frame());
            }
            match tokio::time::timeout(Duration::from_millis(500), pending.receiver()).await {
                Ok(Ok(approved)) => return approved,
                Ok(Err(_)) => return false,
                Err(_) if tokio::time::Instant::now() >= deadline => return false,
                Err(_) => {}
            }
        }
    }

    fn emit_progress(&self, session_id: &str, step: u32, phase: &str, message: &str) {
        let sender = self.events.lock().expect("events lock").clone();
        let Some(sender) = sender else {
            return;
        };
        let _ = sender.send(EventFrame::new(Event::AgentProgress(Box::new(
            AgentProgress {
                session_id: session_id.to_string(),
                run_id: "run_test".to_string(),
                step,
                phase: phase.to_string(),
                message: message.to_string(),
                stop_reason: None,
            },
        ))));
    }

    fn record_start(&self, task: &SessionTask) {
        self.observed
            .lock()
            .expect("observed lock")
            .push(ObservedRun {
                session_id: task.session_id.clone(),
                prompt: task.prompt.clone(),
                limits: task.limits.clone(),
                scope_paths: task.scope_paths.clone(),
                work_id: task.work_id.clone(),
                project_id: task.project_id.clone(),
                tags: task.tags.clone(),
                working_dir: task.working_dir.clone(),
                worktree_path: task.worktree_path.clone(),
                branch_name: task.branch_name.clone(),
                images: task.images.clone(),
            });
        self.started.notify_one();
    }

    fn record_cancelled(&self, session_id: &str) {
        self.cancelled
            .lock()
            .expect("cancelled lock")
            .push(session_id.to_string());
    }

    /// Waits until at least one session started.
    async fn wait_started(&self) {
        self.started.notified().await;
    }

    fn observed_run(&self) -> ObservedRun {
        self.observed
            .lock()
            .expect("observed lock")
            .first()
            .cloned()
            .expect("the runner never started a session")
    }

    fn observed_runs(&self) -> Vec<ObservedRun> {
        self.observed.lock().expect("observed lock").clone()
    }

    fn confirmation_answers(&self) -> Vec<bool> {
        self.confirmation_answers
            .lock()
            .expect("answers lock")
            .clone()
    }

    fn pending_confirmations(&self) -> usize {
        self.confirmations
            .lock()
            .expect("confirmations lock")
            .as_ref()
            .map_or(0, |registry| registry.pending_count())
    }

    fn cancelled_sessions(&self) -> Vec<String> {
        self.cancelled.lock().expect("cancelled lock").clone()
    }
}

impl SessionRunner for ScriptedRunner {
    async fn run(
        &self,
        task: SessionTask,
        meter: Arc<SessionMeter>,
    ) -> Result<SessionOutcome, BrokerError> {
        self.record_start(&task);
        meter.set_steps(1);
        if task.prompt == SLOW {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if task.cancel.is_cancelled() {
                self.record_cancelled(&task.session_id);
                return Ok(SessionOutcome {
                    stop_reason: StopReason::Cancelled,
                    steps: 1,
                    summary: Some("cancelled while running".to_string()),
                    telemetry_summary: None,
                    pr_url: None,

                    stop_detail: None,
                    structured_output: None,
                    structured_output_error: None,
                });
            }
            return Ok(SessionOutcome::completed(1, "done: slow".to_string()));
        }
        if task.prompt == HOLD {
            task.cancel.cancelled().await;
            self.record_cancelled(&task.session_id);
            return Ok(SessionOutcome {
                stop_reason: StopReason::Cancelled,
                steps: 1,
                summary: Some("cancelled by the ACP client".to_string()),
                telemetry_summary: None,
                pr_url: None,

                stop_detail: None,
                structured_output: None,
                structured_output_error: None,
            });
        }
        if task.prompt == MAX_STEPS {
            // The agent loop hit its step ceiling and still produced a report.
            meter.set_steps(6);
            return Ok(SessionOutcome {
                stop_reason: StopReason::MaxSteps,
                steps: 6,
                summary: Some("report: 4 of 6 steps used, 2 acceptance items remain".to_string()),
                telemetry_summary: None,
                pr_url: None,

                stop_detail: None,
                structured_output: None,
                structured_output_error: None,
            });
        }
        if task.prompt == ASK_CONFIRM_REPORT {
            let approved = self.ask_publish_confirmation(&task.session_id).await;
            self.confirmation_answers
                .lock()
                .expect("answers lock")
                .push(approved);
            let outcome = if approved { "approved" } else { "rejected" };
            return Ok(SessionOutcome::completed(
                1,
                format!("publish confirmation {outcome}: {}", task.prompt),
            ));
        }
        if task.prompt == EDIT_FILES {
            // An isolated editor turn runs in its worktree; a reused linked worktree runs in place.
            let dir = task
                .worktree_path
                .as_deref()
                .unwrap_or(task.working_dir.as_path());
            std::fs::write(dir.join("README.md"), "edited\n").expect("edit readme");
            std::fs::write(dir.join("NOTE.md"), "new\n").expect("add note");
        }
        // Long enough for the ACP layer to observe the running state, short enough for tests.
        tokio::time::sleep(Duration::from_millis(25)).await;
        if task.prompt == SANDBOX_ACTIONS {
            let session_id = task.session_id.clone();
            let sender = self.events.lock().expect("events lock").clone();
            if let Some(sender) = sender {
                let send = |event: Event| {
                    let _ = sender.send(EventFrame::new(event));
                };
                send(Event::ToolCallStarted(Box::new(ToolCallStarted {
                    session_id: session_id.clone(),
                    run_id: "run_test".to_string(),
                    step: 1,
                    call_id: "call_exec_1".to_string(),
                    tool_name: "execute_code".to_string(),
                    arguments: json!({ "code": "return 'scripted';" }).to_string(),
                    truncated: false,
                })));
                for (path, old, new) in [
                    ("/workspace/a.rs", "old a\n", "new a\n"),
                    ("/workspace/b.rs", "old b\n", "new b\n"),
                ] {
                    for phase in [SandboxActionPhase::Started, SandboxActionPhase::Finished] {
                        let finished = phase == SandboxActionPhase::Finished;
                        let mut action =
                            scripted_action("editFile", SandboxActionKind::Edit, phase, path);
                        if finished {
                            action.old_text = Some(old.to_string());
                            action.new_text = Some(new.to_string());
                        }
                        let _ =
                            sender.send(sandbox_action_frame(&session_id, "call_exec_1", action));
                    }
                }
                for phase in [SandboxActionPhase::Started, SandboxActionPhase::Finished] {
                    let mut action = scripted_action(
                        "runPreset",
                        SandboxActionKind::Execute,
                        phase,
                        "/workspace",
                    );
                    if phase == SandboxActionPhase::Finished {
                        action.output_preview = Some("preset output".to_string());
                    }
                    let _ = sender.send(sandbox_action_frame(&session_id, "call_exec_1", action));
                }
                send(Event::ToolCallFinished(Box::new(ToolCallFinished {
                    session_id: session_id.clone(),
                    run_id: "run_test".to_string(),
                    step: 1,
                    call_id: "call_exec_1".to_string(),
                    tool_name: "execute_code".to_string(),
                    status: ToolCallOutcome::Completed,
                    output: Some("scripted".to_string()),
                    error: None,
                    truncated: false,
                    read_only_calls: Some(2),
                    changed_files: Some(2),
                    commands: Some(1),
                })));
            }
        }
        self.emit_progress(&task.session_id, 1, "llm_request", "calling the model");
        self.emit_progress(&task.session_id, 2, "tool_result", "read 3 files");
        if task.cancel.is_cancelled() {
            self.record_cancelled(&task.session_id);
            return Ok(SessionOutcome {
                stop_reason: StopReason::Cancelled,
                steps: 1,
                summary: Some("cancelled while running".to_string()),
                telemetry_summary: None,
                pr_url: None,

                stop_detail: None,
                structured_output: None,
                structured_output_error: None,
            });
        }
        meter.set_steps(3);
        Ok(SessionOutcome::completed(
            3,
            format!("done: {}", task.prompt),
        ))
    }
}

/// Broker lifecycle shared between the harness and the injected spawner.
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
        runner: &Arc<ScriptedRunner>,
        runtime: &RuntimePaths,
    ) -> Result<(), BrokerError> {
        let broker_config = BrokerConfig::new(layout.clone())
            .with_workbee_config(config)
            .with_runtime(runtime.clone())
            .with_idle_timeout(None)
            .with_worktree_gc_interval(None)
            .with_ram_check_interval(Duration::from_secs(3600));
        // One registry instance feeds both the broker (routes the client's answer) and the
        // scripted runner (waits for it): sharing is the composition root's job, not global.
        let publish_confirmations = workbee_broker::agent::confirmations::shared();
        runner.attach_confirmations(Arc::clone(&publish_confirmations));
        let broker = Broker::builder(broker_config)
            .runner(Arc::clone(runner) as _)
            .publish_confirmations(publish_confirmations)
            .memory_probe(Arc::new(FixedMemoryProbe::new(0.75)))
            .build()?;
        // Let the scripted runner publish the per-step progress a real agent loop emits.
        runner.attach_events(broker.events().clone());
        let task = tokio::spawn(Arc::clone(&broker).run());
        *self.broker.lock().expect("broker lock") = Some(broker);
        *self.task.lock().expect("broker task lock") = Some(task);
        Ok(())
    }

    fn calls(&self) -> usize {
        self.spawn_calls.load(Ordering::SeqCst)
    }

    async fn stop(&self) {
        let broker = self.broker.lock().expect("broker lock").take();
        let task = self.task.lock().expect("broker task lock").take();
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

/// Spawner that starts a real broker inside the test process on the launcher's runtime directory.
///
/// This is the injectable "launch command" of the stdio shim: the shim decides *when* to ask for a
/// daemon, the injected command decides *how* one starts.
#[derive(Debug)]
struct InProcessSpawner {
    handle: Arc<BrokerHandle>,
    layout: StorageLayout,
    config: WorkbeeConfig,
    runner: Arc<ScriptedRunner>,
}

impl BrokerSpawner for InProcessSpawner {
    fn spawn(&self, runtime: &RuntimePaths) -> Result<(), BrokerError> {
        self.handle.spawn_calls.fetch_add(1, Ordering::SeqCst);
        self.handle
            .start(&self.layout, &self.config, &self.runner, runtime)
    }
}

/// Broker, runtime directory, and scripted runner shared by every test.
struct Harness {
    config: WorkbeeConfig,
    layout: StorageLayout,
    runtime: RuntimePaths,
    runner: Arc<ScriptedRunner>,
    handle: Arc<BrokerHandle>,
    tmp: TempDir,
}

impl Harness {
    /// Starts a harness with a broker that is already listening.
    async fn start() -> Self {
        let harness = Self::prepare();
        harness
            .handle
            .start(
                &harness.layout,
                &harness.config,
                &harness.runner,
                &harness.runtime,
            )
            .expect("start broker");
        harness.wait_for_broker().await;
        harness
    }

    /// Starts a harness with no broker; the shim must launch one through the injected spawner.
    fn start_without_broker() -> Self {
        Self::prepare()
    }

    fn prepare() -> Self {
        let tmp = short_tempdir().expect("short /tmp dir for the UDS path");
        let runtime = RuntimePaths::new(tmp.path().join("run"));
        let mut config = strict_config();
        config.storage.data_dir = Some(tmp.path().join("data"));
        let layout = StorageLayout::resolve(
            tmp.path().join("data"),
            MissingDataDirPolicy::Fail,
            RetentionConfig::default(),
        )
        .expect("resolve data dir");
        layout.ensure_dirs().expect("ensure data dirs");
        Self {
            config,
            layout,
            runtime,
            runner: Arc::new(ScriptedRunner::default()),
            handle: Arc::new(BrokerHandle::default()),
            tmp,
        }
    }

    fn launcher(&self) -> BrokerLauncher {
        let spawner = Arc::new(InProcessSpawner {
            handle: Arc::clone(&self.handle),
            layout: self.layout.clone(),
            config: self.config.clone(),
            runner: Arc::clone(&self.runner),
        });
        BrokerLauncher::new(self.runtime.clone()).with_spawner(spawner as _)
    }

    fn agent(&self) -> AcpAgent {
        AcpAgent::with_launcher(self.config.clone(), self.launcher())
    }

    /// Agent started with launch flags, as `workbee --default-profile ... --max-profile ...`.
    fn agent_with(&self, defaults: AcpDefaults) -> AcpAgent {
        self.agent().with_defaults(defaults)
    }

    fn spawn_calls(&self) -> usize {
        self.handle.calls()
    }

    /// Plain directory usable as a `scout`/`verifier` cwd.
    fn workspace(&self) -> PathBuf {
        let dir = self.tmp.path().join("workspace");
        std::fs::create_dir_all(&dir).expect("workspace dir");
        dir
    }

    /// Git repository usable as an `editor` cwd.
    fn repo(&self) -> PathBuf {
        let dir = self.tmp.path().join("repo");
        if !dir.join(".git").exists() {
            std::fs::create_dir_all(&dir).expect("repo dir");
            init_repo(&dir);
        }
        dir
    }

    async fn wait_for_broker(&self) {
        let deadline = Instant::now() + STEP;
        loop {
            match BrokerClient::connect(&self.runtime).await {
                Ok(_) => return,
                Err(BrokerError::NotRunning) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(err) => panic!("broker never became reachable: {err}"),
            }
        }
    }

    /// Reads the broker's own view of one session, waiting for it to settle.
    async fn broker_status(&self, session_id: &str) -> SessionStatus {
        let client = BrokerClient::connect(&self.runtime)
            .await
            .expect("broker must be reachable");
        client
            .get_status(GetStatusParams {
                session_ids: vec![session_id.to_string()],
                wait: true,
                wait_mode: WaitMode::All,
                wait_timeout_secs: Some(STEP.as_secs()),

                batch_id: None,
                detail: None,
            })
            .await
            .expect("get_status")
            .sessions
            .into_iter()
            .next()
            .unwrap_or_else(|| panic!("broker never admitted {session_id}"))
    }

    async fn stop(self) {
        self.handle.stop().await;
        drop(self.tmp);
    }
}

/// Every `session/update` a client observed.
#[derive(Debug, Default)]
struct UpdateSink {
    updates: Mutex<Vec<SessionUpdate>>,
    first: Notify,
}

impl UpdateSink {
    fn push(&self, update: SessionUpdate) {
        self.updates.lock().expect("update lock").push(update);
        self.first.notify_one();
    }

    fn take(&self) -> Vec<SessionUpdate> {
        std::mem::take(&mut *self.updates.lock().expect("update lock"))
    }

    /// Waits until the client observed at least one `session/update`.
    ///
    /// The first update of a turn is sent only after the ACP layer knows the broker session id,
    /// so this is the deterministic point at which a cancellation can address the run.
    async fn wait_first(&self) {
        loop {
            if !self.updates.lock().expect("update lock").is_empty() {
                return;
            }
            self.first.notified().await;
        }
    }
}

fn text_chunks(updates: &[SessionUpdate]) -> Vec<String> {
    updates
        .iter()
        .filter_map(|update| match update {
            SessionUpdate::AgentMessageChunk(chunk) => match &chunk.content {
                ContentBlock::Text(text) => Some(text.text.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn thought_chunks(updates: &[SessionUpdate]) -> Vec<String> {
    updates
        .iter()
        .filter_map(|update| match update {
            SessionUpdate::AgentThoughtChunk(chunk) => match &chunk.content {
                ContentBlock::Text(text) => Some(text.text.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn subagent_updates(updates: &[SessionUpdate]) -> Vec<SubagentUpdate> {
    updates
        .iter()
        .filter_map(|update| match update {
            SessionUpdate::SubagentUpdate(subagent) => Some(subagent.clone()),
            _ => None,
        })
        .collect()
}

/// Builds the `_meta` map a client sends on `session/new`.
fn workbee_meta(options: Value) -> Meta {
    let mut meta = Map::new();
    meta.insert(workbee_acp::META_KEY.to_string(), options);
    meta
}

/// Telemetry object of a completed prompt response.
fn telemetry(response: &PromptResponse) -> Value {
    response
        .meta
        .as_ref()
        .and_then(|meta| meta.get("telemetry"))
        .cloned()
        .unwrap_or_else(|| panic!("prompt response carried no `_meta.telemetry`: {response:?}"))
}

fn init_repo(dir: &Path) {
    let run = |args: &[&str]| {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    };
    run(&["init", "--quiet", "-b", "main"]);
    run(&["config", "user.email", "test@example.invalid"]);
    run(&["config", "user.name", "WorkBee Test"]);
    run(&["config", "commit.gpgsign", "false"]);
    std::fs::write(dir.join("README.md"), "hello\n").expect("write readme");
    run(&["add", "."]);
    run(&["commit", "--quiet", "-m", "initial"]);
}

#[tokio::test]
async fn initialize_enables_subagent_updates_and_scout_meta_is_clamped() {
    let harness = Harness::start().await;
    let workspace = harness.workspace();
    let canonical_cwd = std::fs::canonicalize(&workspace).expect("canonical workspace");
    let runner = Arc::clone(&harness.runner);
    let agent = harness.agent();
    let sink = Arc::new(UpdateSink::default());
    let observes = Arc::clone(&sink);
    let (agent_end, client_end) = Channel::duplex();
    let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });

    let client = Client.v1().on_receive_notification(
        async move |notification: SessionNotification, _cx: ConnectionTo<Agent>| {
            observes.push(notification.update);
            Ok(())
        },
        acp::on_receive_notification!(),
    );

    let meta = workbee_meta(json!({
        "profile": "scout",
        "maxSteps": 999,
        "timeoutSecs": 99_999,
        "maxContextTokens": 999_999,
        "projectId": "project-demo",
        "workId": "work-demo",
        "model": "mock-model",
        "skills": ["rust"],
        "scopePaths": ["src/**"],
    }));
    let script_runner = Arc::clone(&runner);
    let cwd = canonical_cwd.clone();
    let (initialize, response) = timeout(
        STEP,
        client.connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
            let initialize = cx
                .send_request(
                    InitializeRequest::new(acp::schema::ProtocolVersion::V1).client_capabilities(
                        ClientCapabilities::new()
                            .subagents(acp::v1::schema::SubagentCapabilities::new()),
                    ),
                )
                .block_task()
                .await?;
            let session = cx
                .send_request(NewSessionRequest::new(cwd).meta(meta).mcp_servers(vec![
                    McpServer::Stdio(McpServerStdio::new("orchestrator", "/usr/bin/false")),
                ]))
                .block_task()
                .await?;
            let pending = cx.send_request(PromptRequest::new(
                session.session_id.clone(),
                vec![ContentBlock::Text(TextContent::new(
                    "summarize the workspace",
                ))],
            ));
            script_runner.wait_started().await;
            let response = pending.block_task().await?;
            Ok::<_, acp::Error>((initialize, response))
        }),
    )
    .await
    .expect("ACP client script must finish")
    .expect("ACP client connection must succeed");
    timeout(STEP, agent_task)
        .await
        .expect("agent must stop after the client disconnects")
        .expect("agent task must join")
        .expect("agent connection must end cleanly");

    // `initialize`: identity and version on the wire.
    assert_eq!(
        initialize.protocol_version,
        acp::schema::ProtocolVersion::V1
    );
    let info = initialize.agent_info.expect("agentInfo is required");
    assert_eq!(info.name, AGENT_NAME);
    assert_eq!(info.version, AGENT_VERSION);

    // `initialize` advertises the terminal-auth setup every ACP Registry client needs to
    // discover how to configure the LLM endpoint on an unconfigured host.
    assert_eq!(
        initialize.auth_methods.len(),
        1,
        "{:?}",
        initialize.auth_methods
    );
    match &initialize.auth_methods[0] {
        acp::v1::schema::AuthMethod::Terminal(method) => {
            assert_eq!(method.id.0.as_ref(), TERMINAL_AUTH_METHOD_ID);
            assert_eq!(method.args, vec!["init".to_string()]);
            let description = method.description.as_deref().expect("auth description");
            assert!(description.contains("LLM endpoint"), "{description}");
        }
        other => panic!("expected a terminal auth method, got {other:?}"),
    }

    // The turn completed through the broker.
    assert_eq!(response.stop_reason, acp::v1::schema::StopReason::EndTurn);
    let observed = runner.observed_run();
    assert_eq!(observed.prompt, "summarize the workspace");
    assert_eq!(observed.limits.profile, PolicyProfile::Scout);
    // The broker admitted exactly the clamped ceilings, not the requested ones.
    assert_eq!(observed.limits.max_steps, 4);
    assert_eq!(observed.limits.timeout_secs, 30);
    assert_eq!(observed.limits.max_context_tokens, 2_000);
    assert!(!observed.limits.use_worktree);

    let telemetry = telemetry(&response);
    assert_eq!(telemetry["sessionId"], json!(observed.session_id));
    assert_eq!(telemetry["profile"], json!("scout"));
    assert_eq!(telemetry["stopReason"], json!("completed"));
    assert_eq!(telemetry["acpStopReason"], json!("end_turn"));
    assert_eq!(telemetry["steps"], json!(3));
    assert_eq!(telemetry["maxSteps"], json!(4));
    assert_eq!(telemetry["timeoutSecs"], json!(30));
    assert_eq!(telemetry["maxContextTokens"], json!(2_000));
    assert_eq!(
        telemetry["clampedFields"],
        json!(["maxSteps", "timeoutSecs", "maxContextTokens"])
    );
    assert_eq!(telemetry["mcpServers"], json!(1));
    assert!(telemetry.get("worktreePath").is_none());

    // `session/update`: status lines and step progress stream as thoughts, while the assistant
    // message stream carries only the final summary.
    let updates = sink.take();
    let texts = text_chunks(&updates);
    let thoughts = thought_chunks(&updates);
    assert!(
        thoughts
            .iter()
            .any(|text| text.contains(&observed.session_id)),
        "expected a status update naming the broker session in thoughts, got {thoughts:?}"
    );
    assert_eq!(
        texts,
        vec!["done: summarize the workspace\n".to_string()],
        "expected only the broker summary in agent message chunks, got {texts:?}"
    );
    assert!(
        thoughts
            .iter()
            .any(|text| text == "[llm_request] step 1: calling the model\n"),
        "expected the first agent-loop step as a thought chunk, got {thoughts:?}"
    );
    assert!(
        thoughts
            .iter()
            .any(|text| text == "[tool_result] step 2: read 3 files\n"),
        "expected the second agent-loop step as a thought chunk, got {thoughts:?}"
    );

    // `subagent_update` was announced because the client advertised the capability.
    let subagents = subagent_updates(&updates);
    assert_eq!(subagents.len(), 2, "expected a running and an idle update");
    let expected_running = SubagentUpdate::new(SessionId::new(observed.session_id.as_str()))
        .title(format!("{AGENT_NAME} session"))
        .description("workbee broker session".to_string())
        .state(StateUpdate::Running(
            acp::v1::schema::RunningStateUpdate::new(),
        ))
        .cwd(canonical_cwd);
    assert_eq!(subagents[0], expected_running);
    let expected_idle = SubagentUpdate::new(SessionId::new(observed.session_id.as_str()))
        .title(format!("{AGENT_NAME} session"))
        .description("workbee broker session".to_string())
        .state(StateUpdate::Idle(
            acp::v1::schema::IdleStateUpdate::new()
                .stop_reason(acp::v1::schema::IdleStopReason::EndTurn),
        ));
    assert_eq!(subagents[1], expected_idle);

    let status = harness.broker_status(&observed.session_id).await;
    assert_eq!(status.state, SessionState::Finished);
    assert_eq!(status.stop_reason, Some(StopReason::Completed));
    assert_eq!(harness.spawn_calls(), 0, "the broker was already running");
    harness.stop().await;
}

#[tokio::test]
async fn authenticate_and_session_new_report_auth_required_until_an_llm_is_configured() {
    let harness = Harness::start_without_broker();
    let workspace = harness.workspace();
    let canonical_cwd = std::fs::canonicalize(&workspace).expect("canonical workspace");
    let mut config = harness.config.clone();
    config.llm.base_url = None;
    config.llm.profiles = workbee_core::LlmProfiles::default();
    let agent = AcpAgent::with_launcher(config, harness.launcher());
    let (agent_end, client_end) = Channel::duplex();
    let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });
    let client = Client.v1();
    let cwd = canonical_cwd;
    let (initialize, authenticate_err, session_err, unknown_err) = timeout(
        STEP,
        client.connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
            let initialize = cx
                .send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                .block_task()
                .await?;
            let authenticate_err = cx
                .send_request(AuthenticateRequest::new(TERMINAL_AUTH_METHOD_ID))
                .block_task()
                .await
                .expect_err("authenticate must refuse while no LLM is configured");
            let session_err = cx
                .send_request(NewSessionRequest::new(cwd))
                .block_task()
                .await
                .expect_err("session/new must refuse while no LLM is configured");
            let unknown_err = cx
                .send_request(AuthenticateRequest::new("bogus-method"))
                .block_task()
                .await
                .expect_err("unknown auth methods must be rejected");
            Ok::<_, acp::Error>((initialize, authenticate_err, session_err, unknown_err))
        }),
    )
    .await
    .expect("ACP client script must finish")
    .expect("ACP client connection must succeed");
    timeout(STEP, agent_task)
        .await
        .expect("agent must stop after the client disconnects")
        .expect("agent task must join")
        .expect("agent connection must end cleanly");

    assert_eq!(initialize.auth_methods.len(), 1);
    for err in [&authenticate_err, &session_err] {
        assert_eq!(err.code, ErrorCode::AUTH_REQUIRED, "{err:?}");
        assert!(
            err.message.contains("workbee init"),
            "the client must see how to set up: {}",
            err.message
        );
    }
    assert_eq!(
        unknown_err.code,
        ErrorCode::INVALID_PARAMS,
        "{unknown_err:?}"
    );
    assert_eq!(harness.spawn_calls(), 0, "refusals must not start a broker");
}

/// The ACP Registry handshake, at process level: an empty `HOME`, no config file, a plain
/// non-git working directory, and the validator's legacy terminal-auth capability markers.
/// `initialize` must answer (advertising the terminal method) without a broker, a config, or
/// any writes under `HOME`; `authenticate` and `session/new` then report `auth_required`.
#[cfg(unix)]
#[tokio::test]
async fn registry_handshake_succeeds_with_empty_home_and_no_config() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::process::Command as TokioCommand;

    let home = tempfile::tempdir().expect("empty HOME");
    let plain = home.path().join("plain");
    std::fs::create_dir_all(&plain).expect("plain cwd");
    assert!(
        !home.path().join(".config/workbee/config.toml").exists(),
        "the handshake starts from no configuration"
    );
    let mut child = TokioCommand::new(env!("CARGO_BIN_EXE_workbee"))
        .current_dir(&plain)
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", "/usr/bin:/bin")
        .env("TERM", "dumb")
        .env("WORKBEE_RUNTIME_DIR", home.path().join("run"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn workbee");
    let mut stdin = child.stdin.take().expect("child stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("child stdout")).lines();

    // Exactly the frame the registry validator (`client.py: run_auth_check`) sends.
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientInfo": { "name": "ACP Registry Validator", "version": "1.0.0" },
            "clientCapabilities": {
                "terminal": true,
                "fs": { "readTextFile": true, "writeTextFile": true },
                "_meta": { "terminal_output": true, "terminal-auth": true }
            }
        }
    });
    stdin
        .write_all(format!("{initialize}\n").as_bytes())
        .await
        .expect("send initialize");
    stdin.flush().await.expect("flush initialize");
    let line = timeout(STEP, stdout.next_line())
        .await
        .expect("initialize must answer")
        .expect("read initialize response")
        .expect("initialize response line");
    let response: Value = serde_json::from_str(&line).expect("initialize response is JSON");
    assert!(response.get("error").is_none(), "initialize failed: {line}");
    let auth_methods = response["result"]["authMethods"]
        .as_array()
        .unwrap_or_else(|| panic!("authMethods must be an array: {line}"));
    assert!(
        auth_methods.iter().any(|method| {
            method["type"] == json!("terminal")
                && method["id"] == json!(TERMINAL_AUTH_METHOD_ID)
                && method["args"] == json!(["init"])
                && method["description"]
                    .as_str()
                    .is_some_and(|d| d.contains("LLM endpoint"))
        }),
        "authMethods must offer terminal `init` setup: {line}"
    );

    for (id, method, params) in [
        (
            2,
            "authenticate",
            json!({ "methodId": TERMINAL_AUTH_METHOD_ID }),
        ),
        (
            3,
            "session/new",
            json!({ "cwd": plain.to_str().expect("utf-8 cwd"), "mcpServers": [] }),
        ),
    ] {
        let request = json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params,
        });
        stdin
            .write_all(format!("{request}\n").as_bytes())
            .await
            .expect("send request");
        stdin.flush().await.expect("flush request");
        let line = timeout(STEP, stdout.next_line())
            .await
            .expect("request must answer")
            .expect("read response")
            .expect("response line");
        let response: Value = serde_json::from_str(&line).expect("response is JSON");
        assert_eq!(response["error"]["code"], json!(-32000), "{method}: {line}");
        assert!(
            response["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("workbee init")),
            "{method} must name the setup: {line}"
        );
    }

    child.kill().await.expect("stop workbee");
    // The handshake is read-only: no config or data directory appeared under HOME.
    assert!(!home.path().join(".config").exists());
    assert!(!home.path().join(".workbee").exists());
}

#[tokio::test]
async fn editor_session_runs_in_a_worktree_and_reports_it() {
    let harness = Harness::start().await;
    let repo = harness.repo();
    let canonical_cwd = std::fs::canonicalize(&repo).expect("canonical repo");
    let runner = Arc::clone(&harness.runner);
    let agent = harness.agent();
    let sink = Arc::new(UpdateSink::default());
    let observes = Arc::clone(&sink);
    let (agent_end, client_end) = Channel::duplex();
    let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });
    let client = Client.v1().on_receive_notification(
        async move |notification: SessionNotification, _cx: ConnectionTo<Agent>| {
            observes.push(notification.update);
            Ok(())
        },
        acp::on_receive_notification!(),
    );

    let meta = workbee_meta(json!({
        "profile": "editor",
        "scopePaths": ["README.md"],
        "workId": "work-demo",
        "keepWorktree": true,
    }));
    let cwd = canonical_cwd.clone();
    let script_runner = Arc::clone(&runner);
    let response = timeout(
        STEP,
        client.connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
            cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                .block_task()
                .await?;
            let session = cx
                .send_request(NewSessionRequest::new(cwd).meta(meta))
                .block_task()
                .await?;
            let pending = cx.send_request(PromptRequest::new(
                session.session_id,
                // The turn changes files: an untouched kept worktree is removed when it ends.
                vec![ContentBlock::Text(TextContent::new(EDIT_FILES))],
            ));
            script_runner.wait_started().await;
            let response = pending.block_task().await?;
            Ok::<_, acp::Error>(response)
        }),
    )
    .await
    .expect("ACP client script must finish")
    .expect("ACP client connection must succeed");
    timeout(STEP, agent_task)
        .await
        .expect("agent must stop after the client disconnects")
        .expect("agent task must join")
        .expect("agent connection must end cleanly");

    let observed = runner.observed_run();
    assert_eq!(observed.limits.profile, PolicyProfile::Editor);
    // The editor ceiling is the default step ceiling, above the scout one.
    assert_eq!(observed.limits.max_steps, 6);
    assert!(observed.limits.use_worktree);
    assert!(observed.limits.keep_worktree);

    let telemetry = telemetry(&response);
    assert_eq!(telemetry["profile"], json!("editor"));
    assert_eq!(telemetry["maxSteps"], json!(6));
    let worktree_path = telemetry["worktreePath"]
        .as_str()
        .unwrap_or_else(|| panic!("editor telemetry must report the worktree: {telemetry}"));
    assert!(
        Path::new(worktree_path).is_dir(),
        "worktree {worktree_path} must exist"
    );
    assert_ne!(
        Path::new(worktree_path),
        canonical_cwd.as_path(),
        "the editor session must not run in the source checkout"
    );
    let branch = telemetry["branchName"]
        .as_str()
        .unwrap_or_else(|| panic!("editor telemetry must report a branch: {telemetry}"));
    // The branch is derived from the session id only; external work ids never leak into it.
    assert!(
        branch.starts_with("workbee/sess_"),
        "unexpected branch {branch}"
    );
    assert!(
        !branch.contains("work-demo"),
        "the work id must not leak into the pushed branch: {branch}"
    );
    assert_eq!(response.stop_reason, acp::v1::schema::StopReason::EndTurn);

    // No subagents were advertised, so none may be streamed.
    assert!(subagent_updates(&sink.take()).is_empty());

    harness.stop().await;
}

#[tokio::test]
async fn editor_session_reuses_an_external_linked_worktree_in_place() {
    let harness = Harness::start().await;
    let repo = harness.repo();
    // A linked worktree on a feature branch, as an external orchestrator creates it.
    let linked = harness.tmp.path().join("linked");
    let status = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args([
            "worktree",
            "add",
            "--quiet",
            "-b",
            "feat/external",
            linked.to_str().expect("utf8 linked path"),
        ])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .expect("run git");
    assert!(status.success(), "git worktree add failed");
    let canonical_cwd = std::fs::canonicalize(&linked).expect("canonical linked");

    let runner = Arc::clone(&harness.runner);
    let defaults = AcpDefaults::new(AcpConfig {
        reuse_linked_worktree: true,
        ..AcpConfig::default()
    })
    .expect("defaults");
    let agent = harness.agent_with(defaults);
    let (agent_end, client_end) = Channel::duplex();
    let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });
    let client = Client.v1();

    let meta = workbee_meta(json!({
        "profile": "editor",
        "scopePaths": ["README.md"],
    }));
    let cwd = canonical_cwd.clone();
    let script_runner = Arc::clone(&runner);
    let response = timeout(
        STEP,
        client.connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
            cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                .block_task()
                .await?;
            let session = cx
                .send_request(NewSessionRequest::new(cwd).meta(meta))
                .block_task()
                .await?;
            let pending = cx.send_request(PromptRequest::new(
                session.session_id,
                vec![ContentBlock::Text(TextContent::new(EDIT_FILES))],
            ));
            script_runner.wait_started().await;
            pending.block_task().await
        }),
    )
    .await
    .expect("ACP client script must finish")
    .expect("ACP client connection must succeed");
    timeout(STEP, agent_task)
        .await
        .expect("agent must stop after the client disconnects")
        .expect("agent task must join")
        .expect("agent connection must end cleanly");

    let observed = runner.observed_run();
    assert_eq!(observed.limits.profile, PolicyProfile::Editor);
    assert!(
        !observed.limits.use_worktree,
        "the linked worktree is reused instead of nesting another one"
    );
    assert!(!observed.limits.keep_worktree);
    assert_eq!(observed.working_dir, canonical_cwd);
    assert_eq!(
        observed.worktree_path, None,
        "no second worktree may be nested inside the reused one"
    );
    assert_eq!(observed.branch_name.as_deref(), Some("feat/external"));

    let telemetry = telemetry(&response);
    assert_eq!(telemetry["branchName"], json!("feat/external"));
    assert!(
        telemetry.get("worktreePath").is_none(),
        "a reused worktree is not broker-managed: {telemetry}"
    );
    // The scripted runner edited the reused worktree in place …
    assert_eq!(
        std::fs::read_to_string(linked.join("README.md")).expect("read readme"),
        "edited\n"
    );
    assert!(linked.join("NOTE.md").is_file());
    // … and the external worktree survives the session.
    assert!(linked.is_dir(), "an external worktree is never removed");

    harness.stop().await;
}

#[tokio::test]
async fn a_cancelled_turn_hands_its_progress_to_the_next_prompt() {
    let harness = Harness::start().await;
    let workspace = harness.workspace();
    let canonical_cwd = std::fs::canonicalize(&workspace).expect("canonical workspace");
    let runner = Arc::clone(&harness.runner);
    let transcripts_dir = harness.layout.transcripts_dir();
    let agent = harness.agent();
    let (agent_end, client_end) = Channel::duplex();
    let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });
    let client = Client.v1();

    let cwd = canonical_cwd.clone();
    let script_runner = Arc::clone(&runner);
    timeout(
        STEP,
        client.connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
            cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                .block_task()
                .await?;
            let session = cx
                .send_request(NewSessionRequest::new(cwd))
                .block_task()
                .await?;
            let session_id = session.session_id;

            let first = cx.send_request(prompt_for(&session_id, HOLD));
            script_runner.wait_started().await;
            let broker_session = script_runner.observed_runs()[0].session_id.clone();
            seed_run_transcript(&transcripts_dir, &broker_session);
            // `session/cancel` is what a steer sends before the next `session/prompt`.
            cx.send_notification(CancelNotification::new(session_id.clone()))?;
            first.block_task().await?;

            cx.send_request(prompt_for(&session_id, "carry on from where you were"))
                .block_task()
                .await?;
            Ok::<_, acp::Error>(())
        }),
    )
    .await
    .expect("ACP client script must finish")
    .expect("ACP client connection must succeed");
    timeout(STEP, agent_task)
        .await
        .expect("agent must stop after the client disconnects")
        .expect("agent task must join")
        .expect("agent connection must end cleanly");

    let runs = runner.observed_runs();
    assert_eq!(runs.len(), 2, "the cancelled turn and the follow-up");
    let follow_up = &runs[1].prompt;
    assert!(
        follow_up.contains(&format!("[turn 1 request]\n{HOLD}\n")),
        "the interrupted request is still carried: {follow_up}"
    );
    assert!(
        follow_up.contains("[incomplete turn] stop_reason=cancelled; steps 1/"),
        "the cancelled turn hands off its stop reason and steps: {follow_up}"
    );
    assert!(
        follow_up.contains("last progress: last assistant text: I mapped the registry"),
        "the handoff quotes the run transcript: {follow_up}"
    );
    assert!(
        follow_up.contains("last tool execute_code: cargo check --workspace finished ok"),
        "the handoff keeps the last tool call too: {follow_up}"
    );
    assert!(
        follow_up.ends_with("---\nCurrent request:\ncarry on from where you were"),
        "the new request still closes the prompt: {follow_up}"
    );

    harness.stop().await;
}

#[tokio::test]
async fn a_session_resumes_on_a_new_connection_through_session_load() {
    let harness = Harness::start().await;
    let workspace = harness.workspace();
    let canonical_cwd = std::fs::canonicalize(&workspace).expect("canonical workspace");

    // First connection: the runtime a client later releases.
    let session_id = {
        let agent = harness.agent();
        let (agent_end, client_end) = Channel::duplex();
        let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });
        let client = Client.v1();
        let cwd = canonical_cwd.clone();
        let session_id = timeout(
            STEP,
            client.connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
                let init = cx
                    .send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                    .block_task()
                    .await?;
                assert!(
                    init.agent_capabilities.load_session,
                    "the agent must advertise session/load: {init:?}"
                );
                let session = cx
                    .send_request(NewSessionRequest::new(cwd))
                    .block_task()
                    .await?;
                cx.send_request(prompt_for(&session.session_id, "first task"))
                    .block_task()
                    .await?;
                Ok::<_, acp::Error>(session.session_id)
            }),
        )
        .await
        .expect("ACP client script must finish")
        .expect("ACP client connection must succeed");
        timeout(STEP, agent_task)
            .await
            .expect("agent must stop after the client disconnects")
            .expect("agent task must join")
            .expect("agent connection must end cleanly");
        session_id
    };

    // Second connection: a fresh ACP runtime over the same data_dir, as a client builds when
    // it wakes the provider again for the next message of the same thread.
    let agent = harness.agent();
    let (agent_end, client_end) = Channel::duplex();
    let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });
    let client = Client.v1();
    let cwd = canonical_cwd.clone();
    let unknown_error = timeout(
        STEP,
        client.connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
            cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                .block_task()
                .await?;
            let unknown = cx
                .send_request(LoadSessionRequest::new("acp-never-existed", cwd.clone()))
                .block_task()
                .await
                .expect_err("an unknown session id must fail closed");
            let loaded = cx
                .send_request(LoadSessionRequest::new(session_id.clone(), cwd.clone()))
                .block_task()
                .await?;
            assert!(
                loaded
                    .config_options
                    .is_some_and(|options| !options.is_empty()),
                "a loaded session reports its configuration options"
            );
            cx.send_request(prompt_for(&session_id, "second task"))
                .block_task()
                .await?;
            Ok::<_, acp::Error>(unknown)
        }),
    )
    .await
    .expect("ACP client script must finish")
    .expect("ACP client connection must succeed");
    timeout(STEP, agent_task)
        .await
        .expect("agent must stop after the client disconnects")
        .expect("agent task must join")
        .expect("agent connection must end cleanly");

    assert_eq!(
        unknown_error.code,
        ErrorCode::RESOURCE_NOT_FOUND,
        "an unknown session id is not found: {unknown_error:?}"
    );
    let runs = harness.runner.observed_runs();
    assert_eq!(runs.len(), 2, "one turn per connection");
    let resumed = &runs[1].prompt;
    assert!(
        resumed.contains("[turn 1 request]\nfirst task\n"),
        "the loaded session carries the turn of the released runtime: {resumed}"
    );
    assert!(
        resumed.ends_with("---\nCurrent request:\nsecond task"),
        "the new request still closes the prompt: {resumed}"
    );

    harness.stop().await;
}
/// Writes a finished-looking run transcript for `broker_session` into the harness data dir.
///
/// The scripted runner does not write transcripts, so the handoff digest's transcript path is
/// exercised by seeding the file the real agent loop would have left behind before the cancel.
fn seed_run_transcript(transcripts_dir: &Path, broker_session: &str) {
    std::fs::create_dir_all(transcripts_dir).expect("transcripts dir");
    let lines = [
        json!({
            "schemaVersion": 1,
            "ts": "2026-01-01T00:00:00Z",
            "sessionId": broker_session,
            "runId": "wb_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "step": 1,
            "role": "user",
            "content": "refactor the ACP session registry"
        }),
        json!({
            "schemaVersion": 1,
            "ts": "2026-01-01T00:00:00Z",
            "sessionId": broker_session,
            "runId": "wb_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "step": 1,
            "role": "assistant",
            "toolName": "execute_code",
            "content": "I mapped the registry and was about to run cargo check"
        }),
        json!({
            "schemaVersion": 1,
            "ts": "2026-01-01T00:00:00Z",
            "sessionId": broker_session,
            "runId": "wb_01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "step": 1,
            "role": "tool",
            "toolName": "execute_code",
            "content": "cargo check --workspace\nfinished ok"
        }),
    ];
    let body = lines
        .iter()
        .map(|line| line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(
        transcripts_dir.join(format!("{broker_session}.jsonl")),
        format!("{body}\n"),
    )
    .expect("seed run transcript");
}
#[tokio::test]
async fn session_cancel_stops_the_broker_session_and_the_session_stays_usable() {
    let harness = Harness::start().await;
    let workspace = harness.workspace();
    let canonical_cwd = std::fs::canonicalize(&workspace).expect("canonical workspace");
    let runner = Arc::clone(&harness.runner);
    let agent = harness.agent();
    let (agent_end, client_end) = Channel::duplex();
    let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });
    let client = Client.v1();

    let cwd = canonical_cwd.clone();
    let script_runner = Arc::clone(&runner);
    let (cancelled, completed, second_prompt_error) = timeout(
        STEP,
        client.connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
            cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                .block_task()
                .await?;
            let session = cx
                .send_request(NewSessionRequest::new(cwd))
                .block_task()
                .await?;
            let session_id = session.session_id;

            let first = cx.send_request(prompt_for(&session_id, HOLD));
            script_runner.wait_started().await;
            // A second turn while the first is streaming must be refused, not queued.
            let second = cx.send_request(prompt_for(&session_id, "second turn"));
            let second_error = second
                .block_task()
                .await
                .expect_err("a concurrent prompt must be rejected");

            // `session/cancel` arrives as a notification while the prompt request is pending.
            cx.send_notification(CancelNotification::new(session_id.clone()))?;
            let cancelled = first.block_task().await?;

            let completed = cx
                .send_request(prompt_for(&session_id, "run once more"))
                .block_task()
                .await?;
            Ok::<_, acp::Error>((cancelled, completed, second_error))
        }),
    )
    .await
    .expect("ACP client script must finish")
    .expect("ACP client connection must succeed");
    timeout(STEP, agent_task)
        .await
        .expect("agent must stop after the client disconnects")
        .expect("agent task must join")
        .expect("agent connection must end cleanly");

    assert_eq!(
        second_prompt_error.code,
        ErrorCode::INVALID_REQUEST,
        "concurrent prompt must be refused with -32600: {second_prompt_error:?}"
    );

    assert_eq!(
        cancelled.stop_reason,
        acp::v1::schema::StopReason::Cancelled
    );
    let cancel_telemetry = telemetry(&cancelled);
    assert_eq!(cancel_telemetry["stopReason"], json!("cancelled"));
    assert_eq!(cancel_telemetry["acpStopReason"], json!("cancelled"));

    let held_session = cancel_telemetry["sessionId"]
        .as_str()
        .expect("telemetry must name the broker session")
        .to_string();
    assert_eq!(
        runner.cancelled_sessions(),
        vec![held_session.clone()],
        "the broker runner must observe the cancellation"
    );
    let status = harness.broker_status(&held_session).await;
    assert_eq!(status.state, SessionState::Finished);
    assert_eq!(status.stop_reason, Some(StopReason::Cancelled));

    // The session is reusable: the running flag was cleared when the turn settled.
    assert_eq!(completed.stop_reason, acp::v1::schema::StopReason::EndTurn);
    let second_session = telemetry(&completed)["sessionId"]
        .as_str()
        .expect("telemetry must name the broker session")
        .to_string();
    assert_ne!(second_session, held_session);
    assert_eq!(
        harness.broker_status(&second_session).await.stop_reason,
        Some(StopReason::Completed)
    );

    harness.stop().await;
}

#[tokio::test]
async fn client_disconnect_cancels_the_running_broker_session() {
    let harness = Harness::start().await;
    let workspace = harness.workspace();
    let canonical_cwd = std::fs::canonicalize(&workspace).expect("canonical workspace");
    let runner = Arc::clone(&harness.runner);
    let agent = harness.agent();
    let (agent_end, client_end) = Channel::duplex();
    let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });
    let sink = Arc::new(UpdateSink::default());
    let observes = Arc::clone(&sink);
    let settles = Arc::clone(&sink);
    let client = Client.v1().on_receive_notification(
        async move |notification: SessionNotification, _cx: ConnectionTo<Agent>| {
            observes.push(notification.update);
            Ok(())
        },
        acp::on_receive_notification!(),
    );

    let cwd = canonical_cwd;
    // The client vanishes while its prompt is still streaming: it never awaits the response.
    timeout(
        STEP,
        client.connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
            cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                .block_task()
                .await?;
            let session = cx
                .send_request(NewSessionRequest::new(cwd))
                .block_task()
                .await?;
            // `detach` keeps the request in flight without the drop-time
            // `$/cancel_request`, so the broker learns about the disconnect only through EOF.
            cx.send_request(prompt_for(&session.session_id, HOLD))
                .detach();
            settles.wait_first().await;
            Ok::<_, acp::Error>(())
        }),
    )
    .await
    .expect("ACP client script must finish")
    .expect("ACP client connection must succeed");
    let served = timeout(STEP, agent_task)
        .await
        .expect("agent must stop after the client disconnects")
        .expect("agent task must join");
    // An in-process `Channel` cannot express a half-close: dropping the client also drops its
    // receive half, so the agent may see the vanished peer as a failed sink write instead of a
    // clean EOF. Either way the connection ends, and the sessions must be released.
    if let Err(err) = served {
        match err {
            AcpError::Protocol(protocol) => assert_eq!(
                protocol.code,
                ErrorCode::INTERNAL_ERROR,
                "unexpected connection failure: {protocol:?}"
            ),
            other => panic!("unexpected agent failure: {other:?}"),
        }
    }

    let observed = runner.observed_run();
    wait_until_cancelled(&runner, &observed.session_id).await;
    let status = harness.broker_status(&observed.session_id).await;
    assert_eq!(status.state, SessionState::Finished);
    assert_eq!(status.stop_reason, Some(StopReason::Cancelled));

    harness.stop().await;
}

#[tokio::test]
async fn session_new_rejects_invalid_options_and_unknown_sessions_are_not_found() {
    let harness = Harness::start().await;
    let repo = harness.repo();
    let canonical_repo = std::fs::canonicalize(&repo).expect("canonical repo");
    let agent = harness.agent();
    let (agent_end, client_end) = Channel::duplex();
    let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });
    let client = Client.v1();

    let cwd = canonical_repo;
    let (unknown_field, in_place_editor, extra_root, system_prompt, missing_session) = timeout(
        STEP,
        client.connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
            cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                .block_task()
                .await?;
            let unknown_field = cx
                .send_request(
                    NewSessionRequest::new(cwd.clone()).meta(workbee_meta(json!({ "maxStep": 4 }))),
                )
                .block_task()
                .await
                .expect_err("a misspelled ceiling must be rejected");
            let in_place_editor = cx
                .send_request(
                    NewSessionRequest::new(cwd.clone()).meta(workbee_meta(json!({
                        "profile": "editor",
                        "useWorktree": false,
                    }))),
                )
                .block_task()
                .await
                .expect_err("an in-place editor session on a protected branch must be rejected");
            let extra_root = cx
                .send_request(
                    NewSessionRequest::new(cwd.clone()).additional_directories(vec![cwd.clone()]),
                )
                .block_task()
                .await
                .expect("additional workspace roots are accepted");
            let system_prompt = cx
                .send_request(NewSessionRequest::new(cwd).system_prompt(
                    acp::v1::schema::SystemPrompt::new(vec![ContentBlock::Text(TextContent::new(
                        "be brief",
                    ))]),
                ))
                .block_task()
                .await
                .expect("system prompts are accepted");
            let missing_session = cx
                .send_request(prompt_for(
                    &acp::v1::schema::SessionId::new("acp-does-not-exist"),
                    "run",
                ))
                .block_task()
                .await
                .expect_err("an unknown session must be rejected");
            Ok::<_, acp::Error>((
                unknown_field,
                in_place_editor,
                extra_root,
                system_prompt,
                missing_session,
            ))
        }),
    )
    .await
    .expect("ACP client script must finish")
    .expect("ACP client connection must succeed");
    timeout(STEP, agent_task)
        .await
        .expect("agent must stop after the client disconnects")
        .expect("agent task must join")
        .expect("agent connection must end cleanly");

    assert_eq!(unknown_field.code, ErrorCode::INVALID_PARAMS);
    assert!(
        serde_json::to_string(&unknown_field.data)
            .expect("serialize error data")
            .contains("unknown `_meta.workbee` fields: maxStep"),
        "unexpected error payload: {unknown_field:?}"
    );
    assert_eq!(in_place_editor.code, ErrorCode::INVALID_PARAMS);
    assert!(
        serde_json::to_string(&in_place_editor.data)
            .expect("serialize error data")
            .contains("isolated git worktree")
    );
    assert!(!extra_root.session_id.0.is_empty());
    assert!(!system_prompt.session_id.0.is_empty());
    assert_eq!(missing_session.code, ErrorCode::RESOURCE_NOT_FOUND);

    harness.stop().await;
}

#[tokio::test]
async fn stdio_shim_launches_the_broker_once_and_cancels_on_shutdown() {
    let harness = Harness::start_without_broker();
    let workspace = harness.workspace();
    let canonical_cwd = std::fs::canonicalize(&workspace).expect("canonical workspace");
    let agent = harness.agent();
    let (agent_end, client_end) = Channel::duplex();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let shim_task = tokio::spawn(async move {
        let shutdown = async move {
            let _ = shutdown_rx.await;
        };
        StdioShim::new(agent).run_with(agent_end, shutdown).await
    });

    let sink = Arc::new(UpdateSink::default());
    let observes = Arc::clone(&sink);
    let settles = Arc::clone(&sink);
    let streaming = Arc::new(Notify::new());
    let signal_streaming = Arc::clone(&streaming);
    let hold = Arc::new(Notify::new());
    let hold_client = Arc::clone(&hold);
    let client = Client.v1().on_receive_notification(
        async move |notification: SessionNotification, _cx: ConnectionTo<Agent>| {
            observes.push(notification.update);
            Ok(())
        },
        acp::on_receive_notification!(),
    );
    let cwd = canonical_cwd;
    let client_task = tokio::spawn(async move {
        client
            .connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
                cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let session = cx
                    .send_request(NewSessionRequest::new(cwd))
                    .block_task()
                    .await?;
                // `detach` keeps the turn in flight: the shim, not the client, ends this turn.
                cx.send_request(prompt_for(&session.session_id, HOLD))
                    .detach();
                settles.wait_first().await;
                signal_streaming.notify_one();
                // Stay connected: the shim must cancel because of the signal, not because of EOF.
                hold_client.notified().await;
                Ok::<_, acp::Error>(())
            })
            .await
    });

    timeout(STEP, streaming.notified())
        .await
        .expect("the prompt turn must reach the broker");
    assert_eq!(
        harness.spawn_calls(),
        1,
        "the shim must launch the broker exactly once"
    );
    let observed = harness.runner.observed_run();

    shutdown_tx.send(()).expect("send shutdown signal");
    timeout(STEP, shim_task)
        .await
        .expect("the shim must stop after the signal")
        .expect("the shim task must join")
        .expect("the shim must stop cleanly");

    wait_until_cancelled(&harness.runner, &observed.session_id).await;
    let status = harness.broker_status(&observed.session_id).await;
    assert_eq!(status.state, SessionState::Finished);
    assert_eq!(status.stop_reason, Some(StopReason::Cancelled));

    // A second shim against the same runtime reuses the daemon instead of launching another.
    let second_agent = harness.agent();
    let (second_agent_end, second_client_end) = Channel::duplex();
    let second_shim = tokio::spawn(async move {
        StdioShim::new(second_agent)
            .run_with(second_agent_end, std::future::pending::<()>())
            .await
    });
    timeout(
        STEP,
        Client
            .v1()
            .connect_with(second_client_end, async |cx: ConnectionTo<Agent>| {
                cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                    .block_task()
                    .await?;
                Ok::<_, acp::Error>(())
            }),
    )
    .await
    .expect("second client script must finish")
    .expect("second client connection must succeed");
    timeout(STEP, second_shim)
        .await
        .expect("second shim must stop after its client disconnects")
        .expect("second shim task must join")
        .expect("second shim must stop cleanly");
    assert_eq!(
        harness.spawn_calls(),
        1,
        "a running broker must never be launched twice"
    );

    hold.notify_one();
    let _ = timeout(STEP, client_task)
        .await
        .expect("client task must finish");

    harness.stop().await;
}

fn prompt_for(session_id: &acp::v1::schema::SessionId, text: &str) -> PromptRequest {
    PromptRequest::new(
        session_id.clone(),
        vec![ContentBlock::Text(TextContent::new(text))],
    )
}

async fn wait_until_cancelled(runner: &ScriptedRunner, session_id: &str) {
    let deadline = Instant::now() + STEP;
    loop {
        if runner
            .cancelled_sessions()
            .iter()
            .any(|id| id == session_id)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the runner never observed cancellation of {session_id}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn cancel_sent_immediately_after_the_prompt_still_stops_the_run() {
    // Regression: `session/cancel` used to be looked up against the ACP session's attached broker
    // id, which is only known after the broker admits the session. A client that cancels right
    // after sending its prompt therefore had its cancellation dropped and the turn ran to
    // completion. The turn is now admitted on the dispatch loop, so the cancel token exists before
    // the next notification is dispatched.
    let harness = Harness::start().await;
    let canonical_cwd = std::fs::canonicalize(harness.workspace()).expect("canonical workspace");
    let runner = Arc::clone(&harness.runner);
    let agent = harness.agent();
    let (agent_end, client_end) = Channel::duplex();
    let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });
    let client = Client.v1();
    let cwd = canonical_cwd;
    let response = timeout(
        STEP,
        client.connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
            cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                .block_task()
                .await?;
            let session = cx
                .send_request(NewSessionRequest::new(cwd))
                .block_task()
                .await?;
            // No wait for the run to start: this is the earliest a client can cancel.
            let pending = cx.send_request(prompt_for(&session.session_id, SLOW));
            cx.send_notification(CancelNotification::new(session.session_id.clone()))?;
            pending.block_task().await
        }),
    )
    .await
    .expect("ACP client script must finish")
    .expect("ACP client connection must succeed");
    timeout(STEP, agent_task)
        .await
        .expect("agent must stop after the client disconnects")
        .expect("agent task must join")
        .expect("agent connection must end cleanly");

    assert_eq!(
        response.stop_reason,
        acp::v1::schema::StopReason::Cancelled,
        "a cancel sent right after the prompt must not be dropped"
    );
    let broker_session = telemetry(&response)["sessionId"]
        .as_str()
        .expect("telemetry must name the broker session")
        .to_string();
    wait_until_cancelled(&runner, &broker_session).await;
    let status = harness.broker_status(&broker_session).await;
    assert_eq!(status.stop_reason, Some(StopReason::Cancelled));

    harness.stop().await;
}

#[tokio::test]
async fn a_later_turn_cancels_its_own_broker_session_not_the_previous_one() {
    // Regression: the session kept the previous turn's broker id, so cancelling a later turn
    // addressed the already finished run and the new one kept going.
    let harness = Harness::start().await;
    let canonical_cwd = std::fs::canonicalize(harness.workspace()).expect("canonical workspace");
    let runner = Arc::clone(&harness.runner);
    let agent = harness.agent();
    let (agent_end, client_end) = Channel::duplex();
    let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });
    let client = Client.v1();
    let cwd = canonical_cwd;
    let (first, second) = timeout(
        STEP,
        client.connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
            cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                .block_task()
                .await?;
            let session = cx
                .send_request(NewSessionRequest::new(cwd))
                .block_task()
                .await?;
            let first = cx
                .send_request(prompt_for(&session.session_id, "run once"))
                .block_task()
                .await?;
            let pending = cx.send_request(prompt_for(&session.session_id, SLOW));
            cx.send_notification(CancelNotification::new(session.session_id.clone()))?;
            let second = pending.block_task().await?;
            Ok::<_, acp::Error>((first, second))
        }),
    )
    .await
    .expect("ACP client script must finish")
    .expect("ACP client connection must succeed");
    timeout(STEP, agent_task)
        .await
        .expect("agent must stop after the client disconnects")
        .expect("agent task must join")
        .expect("agent connection must end cleanly");

    assert_eq!(first.stop_reason, acp::v1::schema::StopReason::EndTurn);
    assert_eq!(
        second.stop_reason,
        acp::v1::schema::StopReason::Cancelled,
        "the second turn's cancel must reach the second run"
    );
    let first_session = telemetry(&first)["sessionId"]
        .as_str()
        .expect("first telemetry")
        .to_string();
    let second_session = telemetry(&second)["sessionId"]
        .as_str()
        .expect("second telemetry")
        .to_string();
    assert_ne!(
        first_session, second_session,
        "each turn admits its own broker session"
    );
    wait_until_cancelled(&runner, &second_session).await;
    assert_eq!(
        harness.broker_status(&first_session).await.stop_reason,
        Some(StopReason::Completed),
        "the first run must be untouched by the second turn's cancel"
    );

    harness.stop().await;
}

/// Connects a plain ACP client (no subagent capability) to `agent` and runs `script`.
macro_rules! with_client {
    ($agent:expr, |$cx:ident| $body:expr) => {{
        let agent = $agent;
        let (agent_end, client_end) = Channel::duplex();
        let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });
        let client = Client.v1().on_receive_notification(
            async move |_notification: SessionNotification, _cx: ConnectionTo<Agent>| Ok(()),
            acp::on_receive_notification!(),
        );
        let result = timeout(
            STEP,
            client.connect_with(client_end, async move |$cx: ConnectionTo<Agent>| {
                $cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                    .block_task()
                    .await?;
                $body
            }),
        )
        .await
        .expect("ACP client script must finish")
        .expect("ACP client connection must succeed");
        timeout(STEP, agent_task)
            .await
            .expect("agent must stop after the client disconnects")
            .expect("agent task must join")
            .expect("agent connection must end cleanly");
        result
    }};
}

fn text_prompt(session_id: &SessionId, text: &str) -> PromptRequest {
    PromptRequest::new(
        session_id.clone(),
        vec![ContentBlock::Text(TextContent::new(text))],
    )
}

/// `(current value, selectable values)` of one select config option.
fn select_option(options: &[SessionConfigOption], id: &str) -> (String, Vec<String>) {
    let option = options
        .iter()
        .find(|option| option.id.0.as_ref() == id)
        .unwrap_or_else(|| panic!("config option {id} missing: {options:?}"));
    let SessionConfigKind::Select(select) = &option.kind else {
        panic!("config option {id} must be a select");
    };
    let SessionConfigSelectOptions::Ungrouped(choices) = &select.options else {
        panic!("config option {id} must be ungrouped");
    };
    (
        select.current_value.0.to_string(),
        choices
            .iter()
            .map(|choice| choice.value.0.to_string())
            .collect(),
    )
}

/// Current value of one boolean config option.
fn boolean_option(options: &[SessionConfigOption], id: &str) -> bool {
    let option = options
        .iter()
        .find(|option| option.id.0.as_ref() == id)
        .unwrap_or_else(|| panic!("config option {id} missing: {options:?}"));
    let SessionConfigKind::Boolean(boolean) = &option.kind else {
        panic!("config option {id} must be a boolean");
    };
    boolean.current_value
}

/// Whether `id` is advertised at all.
fn has_option(options: &[SessionConfigOption], id: &str) -> bool {
    options.iter().any(|option| option.id.0.as_ref() == id)
}

fn new_session_options(session: &NewSessionResponse) -> Vec<SessionConfigOption> {
    session
        .config_options
        .clone()
        .expect("session/new must advertise config options")
}

#[tokio::test]
async fn a_generic_client_without_flags_or_meta_defaults_to_read_only() {
    let harness = Harness::start().await;
    let workspace = harness.workspace();
    let runner = Arc::clone(&harness.runner);

    let (session, response) = with_client!(harness.agent(), |cx| {
        let session = cx
            .send_request(NewSessionRequest::new(workspace))
            .block_task()
            .await?;
        let response = cx
            .send_request(text_prompt(&session.session_id, "look around"))
            .block_task()
            .await?;
        Ok::<_, acp::Error>((session, response))
    });

    let options = new_session_options(&session);
    assert!(
        boolean_option(&options, "readOnly"),
        "the fail-closed default is a read-only session: {options:?}"
    );
    assert!(
        !has_option(&options, "profile"),
        "the deprecated profile select must not be advertised: {options:?}"
    );
    assert_eq!(
        select_option(&options, "budget"),
        (
            "deep".to_string(),
            vec!["quick".into(), "standard".into(), "deep".into()]
        )
    );

    let observed = runner.observed_run();
    assert_eq!(observed.limits.profile, PolicyProfile::Scout);
    assert!(
        !observed.limits.use_worktree,
        "a read-only worker never gets a worktree"
    );
    assert!(
        observed.scope_paths.is_empty(),
        "a read-only session has no write scope: {:?}",
        observed.scope_paths
    );

    // Without any external tracker the summary carries no tracking placeholders.
    let telemetry = telemetry(&response);
    assert_eq!(telemetry["profile"], json!("scout"));
    for absent in [
        "workId",
        "projectId",
        "tags",
        "completedCommit",
        "baseCommit",
    ] {
        assert!(
            telemetry.get(absent).is_none(),
            "{absent} must be omitted: {telemetry}"
        );
    }
    assert_eq!(telemetry["ignoredDirectives"], json!([]));

    harness.stop().await;
}

#[tokio::test]
async fn default_editor_with_scope_to_cwd_locks_writes_to_the_cwd_subtree() {
    let harness = Harness::start().await;
    let repo = harness.repo();
    std::fs::create_dir_all(repo.join("pkg")).expect("pkg dir");
    let plain = harness.workspace();
    let runner = Arc::clone(&harness.runner);
    let defaults = AcpDefaults::new(AcpConfig {
        default_read_only: false,
        require_read_only: false,
        scope_to_cwd: true,
        keep_worktree: false,
        ..Default::default()
    })
    .expect("defaults");

    let (response, plain_response) = with_client!(harness.agent_with(defaults), |cx| {
        let session = cx
            .send_request(NewSessionRequest::new(repo.join("pkg")))
            .block_task()
            .await?;
        let response = cx
            .send_request(text_prompt(&session.session_id, "edit the package"))
            .block_task()
            .await?;
        let plain_session = cx
            .send_request(NewSessionRequest::new(plain))
            .block_task()
            .await?;
        let plain_response = cx
            .send_request(text_prompt(&plain_session.session_id, "edit non-git dir"))
            .block_task()
            .await?;
        Ok::<_, acp::Error>((response, plain_response))
    });

    let runs = runner.observed_runs();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].limits.profile, PolicyProfile::Editor);
    assert!(runs[0].limits.use_worktree);
    assert_eq!(runs[0].scope_paths, ["pkg/**".to_string()]);
    assert_eq!(telemetry(&response)["profile"], json!("editor"));

    assert_eq!(runs[1].limits.profile, PolicyProfile::Editor);
    assert!(!runs[1].limits.use_worktree, "non-git dir edits in place");
    assert_eq!(runs[1].scope_paths, ["**".to_string()]);
    assert_eq!(telemetry(&plain_response)["profile"], json!("editor"));

    harness.stop().await;
}

#[tokio::test]
async fn a_generic_client_gets_kept_editor_changes_reported_in_plain_text() {
    let harness = Harness::start().await;
    let repo = harness.repo();
    let defaults = AcpDefaults::new(AcpConfig {
        default_read_only: false,
        require_read_only: false,
        scope_to_cwd: true,
        keep_worktree: true,
        ..Default::default()
    })
    .expect("defaults");
    let agent = harness.agent_with(defaults);
    let sink = Arc::new(UpdateSink::default());
    let observes = Arc::clone(&sink);
    let (agent_end, client_end) = Channel::duplex();
    let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });
    let client = Client.v1().on_receive_notification(
        async move |notification: SessionNotification, _cx: ConnectionTo<Agent>| {
            observes.push(notification.update);
            Ok(())
        },
        acp::on_receive_notification!(),
    );

    let cwd = repo.clone();
    let (kept, discarded) = timeout(
        STEP,
        client.connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
            cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                .block_task()
                .await?;
            // No `_meta`: the launch defaults alone must make the edit reachable.
            let session = cx
                .send_request(NewSessionRequest::new(cwd.clone()))
                .block_task()
                .await?;
            let kept = cx
                .send_request(text_prompt(&session.session_id, EDIT_FILES))
                .block_task()
                .await?;
            // An explicit `_meta.workbee.keepWorktree` still wins over the launch default.
            let session = cx
                .send_request(
                    NewSessionRequest::new(cwd)
                        .meta(workbee_meta(json!({ "keepWorktree": false }))),
                )
                .block_task()
                .await?;
            let discarded = cx
                .send_request(text_prompt(&session.session_id, EDIT_FILES))
                .block_task()
                .await?;
            Ok::<_, acp::Error>((kept, discarded))
        }),
    )
    .await
    .expect("ACP client script must finish")
    .expect("ACP client connection must succeed");
    timeout(STEP, agent_task)
        .await
        .expect("agent must stop after the client disconnects")
        .expect("agent task must join")
        .expect("agent connection must end cleanly");

    let kept_telemetry = telemetry(&kept);
    let worktree = kept_telemetry["worktreePath"]
        .as_str()
        .unwrap_or_else(|| panic!("editor telemetry must name the worktree: {kept_telemetry}"));
    assert_eq!(
        std::fs::read_to_string(Path::new(worktree).join("NOTE.md")).expect("kept edit"),
        "new\n"
    );
    let branch = kept_telemetry["branchName"].as_str().expect("branch");

    let reports: Vec<String> = text_chunks(&sink.take())
        .into_iter()
        .filter(|text| text.starts_with("\n\nWorkBee editor result"))
        .collect();
    assert_eq!(
        reports.len(),
        2,
        "one hand-off per editor turn: {reports:?}"
    );
    let report = &reports[0];
    assert!(
        report.contains(&format!("- worktree: {worktree}")),
        "{report}"
    );
    assert!(report.contains(&format!("- branch: {branch}")), "{report}");
    assert!(report.contains("  M README.md\n"), "{report}");
    assert!(report.contains("  ? NOTE.md\n"), "{report}");
    assert!(report.contains("not committed"), "{report}");
    assert!(reports[1].contains("discarded"), "{}", reports[1]);
    assert!(reports[1].contains("--keep-worktree"), "{}", reports[1]);

    let discarded_worktree = telemetry(&discarded)["worktreePath"]
        .as_str()
        .map(PathBuf::from)
        .expect("the discarded turn still names its worktree");
    let deadline = Instant::now() + STEP;
    while discarded_worktree.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !discarded_worktree.exists(),
        "a worktree that is not kept must be removed"
    );

    harness.stop().await;
}

#[tokio::test]
async fn set_config_option_keeps_a_required_read_only_session_read_only() {
    let harness = Harness::start().await;
    let workspace = harness.workspace();
    let runner = Arc::clone(&harness.runner);
    let defaults = AcpDefaults::new(AcpConfig {
        default_read_only: true,
        require_read_only: true,
        ..AcpConfig::default()
    })
    .expect("defaults");

    let (session, switched, budget, escalate, meta_escalate, response) =
        with_client!(harness.agent_with(defaults), |cx| {
            let session = cx
                .send_request(NewSessionRequest::new(workspace.clone()))
                .block_task()
                .await?;
            let id = session.session_id.clone();
            let switched = cx
                .send_request(SetSessionConfigOptionRequest::new(
                    id.clone(),
                    "profile",
                    "verifier",
                ))
                .block_task()
                .await?;
            let budget = cx
                .send_request(SetSessionConfigOptionRequest::new(
                    id.clone(),
                    "budget",
                    "quick",
                ))
                .block_task()
                .await?;
            let escalate = cx
                .send_request(SetSessionConfigOptionRequest::new(
                    id.clone(),
                    "readOnly",
                    SessionConfigOptionValue::boolean(false),
                ))
                .block_task()
                .await
                .expect_err("a read-write session is refused by --require-read-only");
            let meta_escalate = cx
                .send_request(
                    NewSessionRequest::new(workspace)
                        .meta(workbee_meta(json!({ "readOnly": false }))),
                )
                .block_task()
                .await
                .expect_err("_meta.workbee.readOnly is bounded by --require-read-only too");
            let response = cx
                .send_request(text_prompt(&id, "verify"))
                .block_task()
                .await?;
            Ok::<_, acp::Error>((session, switched, budget, escalate, meta_escalate, response))
        });

    let advertised = new_session_options(&session);
    assert!(
        !has_option(&advertised, "readOnly"),
        "a required read-only agent must not advertise a read-write switch: {advertised:?}"
    );
    assert!(
        !has_option(&advertised, "profile"),
        "the deprecated profile select must not be advertised: {advertised:?}"
    );
    // The deprecated `profile` value id is still accepted and folds into read-only.
    assert!(!has_option(&switched.config_options, "readOnly"));
    assert_eq!(select_option(&budget.config_options, "budget").0, "quick");
    for err in [&escalate, &meta_escalate] {
        assert!(
            format!("{err:?}").contains("--require-read-only"),
            "unexpected error: {err:?}"
        );
    }

    let observed = runner.observed_run();
    assert_eq!(observed.limits.profile, PolicyProfile::Scout);
    // strict_config: the read-only ceiling is 4 steps / 30 s / 2 000 tokens; quick is 1/3
    // rounded up on steps and keeps the full context window (context scaling is opt-in).
    assert_eq!(observed.limits.max_steps, 2);
    assert_eq!(observed.limits.timeout_secs, 10);
    assert_eq!(observed.limits.max_context_tokens, 2_000);
    let telemetry = telemetry(&response);
    assert_eq!(telemetry["budget"], json!("quick"));
    assert_eq!(telemetry["profile"], json!("scout"));

    harness.stop().await;
}

#[tokio::test]
async fn prompt_directives_set_tracking_narrow_scope_and_never_reach_the_model() {
    let harness = Harness::start().await;
    let repo = harness.repo();
    let runner = Arc::clone(&harness.runner);
    let meta = workbee_meta(json!({ "profile": "editor", "scopePaths": ["src/**"] }));

    let (first, second) = with_client!(harness.agent(), |cx| {
        let session = cx
            .send_request(NewSessionRequest::new(repo).meta(meta))
            .block_task()
            .await?;
        let first = cx
            .send_request(text_prompt(
                &session.session_id,
                "<!-- workbee: {\"tags\":{\"workId\":\"SW-42\",\"team\":\"core\"},\
                 \"scopePaths\":[\"src/auth\"],\"skills\":[\"rust-idioms\"],\
                 \"projectId\":\"P-7\",\"maxSteps\":999,\"timeoutSecs\":9999} -->\nFix the login bug.",
            ))
            .block_task()
            .await?;
        let second = cx
            .send_request(text_prompt(&session.session_id, "Now add a test."))
            .block_task()
            .await?;
        Ok::<_, acp::Error>((first, second))
    });

    let runs = runner.observed_runs();
    assert_eq!(runs.len(), 2);
    let (turn1, turn2) = (&runs[0], &runs[1]);
    assert_eq!(turn1.prompt, "Fix the login bug.");
    assert!(!turn1.prompt.contains("workbee"));
    assert_eq!(turn1.limits.profile, PolicyProfile::Editor);
    assert_eq!(
        turn1.limits.max_steps, 6,
        "maxSteps from a directive is ignored"
    );
    assert_eq!(
        turn1.limits.timeout_secs, 30,
        "timeoutSecs from a directive is ignored"
    );
    assert_eq!(turn1.limits.skills, ["rust-idioms".to_string()]);
    assert_eq!(
        turn1.scope_paths,
        ["src/auth".to_string(), "src/auth/**".to_string()]
    );
    assert_eq!(turn1.work_id.as_deref(), Some("SW-42"));
    assert_eq!(turn1.project_id.as_deref(), Some("P-7"));
    assert_eq!(turn1.tags.get("team").map(String::as_str), Some("core"));

    let telemetry1 = telemetry(&first);
    assert_eq!(telemetry1["workId"], json!("SW-42"));
    assert_eq!(
        telemetry1["tags"],
        json!({ "team": "core", "workId": "SW-42" })
    );
    let mut ignored: Vec<String> = telemetry1["ignoredDirectives"]
        .as_array()
        .expect("ignoredDirectives array")
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .unwrap_or_default()
                .split(':')
                .next()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    ignored.sort();
    assert_eq!(ignored, ["maxSteps", "timeoutSecs"]);

    // Tracking persists; the per-turn scope narrowing and skills do not. The follow-up replays
    // the first turn (`[acp] carry_turns`) without its directive, and the new request comes last
    // so the carried history stays a stable prefix for the provider cache.
    assert!(
        turn2
            .prompt
            .ends_with("---\nCurrent request:\nNow add a test."),
        "{}",
        turn2.prompt
    );
    assert!(
        turn2.prompt.contains("[turn 1 request]"),
        "{}",
        turn2.prompt
    );
    assert!(!turn2.prompt.contains("workbee:"), "{}", turn2.prompt);
    assert_eq!(turn2.work_id.as_deref(), Some("SW-42"));
    assert_eq!(turn2.project_id.as_deref(), Some("P-7"));
    assert_eq!(turn2.tags.get("team").map(String::as_str), Some("core"));
    assert_eq!(turn2.scope_paths, ["src/**".to_string()]);
    assert!(turn2.limits.skills.is_empty());
    assert_eq!(telemetry(&second)["workId"], json!("SW-42"));
    assert_eq!(telemetry(&second)["ignoredDirectives"], json!([]));

    harness.stop().await;
}

#[tokio::test]
async fn prompt_directives_cannot_escalate_profile_or_widen_scope() {
    let harness = Harness::start().await;
    let workspace = harness.workspace();
    let runner = Arc::clone(&harness.runner);
    let meta = workbee_meta(json!({ "profile": "scout", "scopePaths": ["docs/**"] }));

    let response = with_client!(harness.agent(), |cx| {
        let session = cx
            .send_request(NewSessionRequest::new(workspace).meta(meta))
            .block_task()
            .await?;
        cx.send_request(text_prompt(
            &session.session_id,
            "<!-- workbee: {\"profile\":\"editor\",\"useWorktree\":true,\
             \"scopePaths\":[\"../outside\", \"src\"]} --> escalate please",
        ))
        .block_task()
        .await
    });

    let observed = runner.observed_run();
    assert_eq!(observed.prompt, "escalate please");
    assert_eq!(observed.limits.profile, PolicyProfile::Scout);
    assert!(!observed.limits.use_worktree);
    assert_eq!(observed.scope_paths, ["docs/**".to_string()]);
    let telemetry = telemetry(&response);
    assert_eq!(telemetry["profile"], json!("scout"));
    let ignored = telemetry["ignoredDirectives"].to_string();
    for field in ["profile", "useWorktree", "scopePaths"] {
        assert!(
            ignored.contains(field),
            "{field} must be reported as ignored: {ignored}"
        );
    }

    harness.stop().await;
}

#[tokio::test]
async fn a_max_steps_turn_that_produced_a_report_ends_gracefully() {
    // The step ceiling stops the loop, but the turn still delivered the model's report, so the
    // client must not render the turn as a failure. The precise reason stays in `_meta.telemetry`.
    let harness = Harness::start().await;
    let workspace = harness.workspace();

    let response = with_client!(harness.agent(), |cx| {
        let session = cx
            .send_request(NewSessionRequest::new(workspace))
            .block_task()
            .await?;
        cx.send_request(text_prompt(&session.session_id, MAX_STEPS))
            .block_task()
            .await
    });

    assert_eq!(response.stop_reason, acp::v1::schema::StopReason::EndTurn);
    let telemetry = telemetry(&response);
    assert_eq!(telemetry["stopReason"], json!("max_steps"));
    assert_eq!(telemetry["acpStopReason"], json!("end_turn"));
    assert_eq!(telemetry["gracefulMaxSteps"], json!(true));

    harness.stop().await;
}

#[tokio::test]
async fn graceful_max_steps_can_be_turned_off_for_strict_workflows() {
    let harness = Harness::start().await;
    let workspace = harness.workspace();
    let defaults = AcpDefaults::new(AcpConfig {
        graceful_max_steps_as_end_turn: false,
        ..Default::default()
    })
    .expect("defaults");

    let response = with_client!(harness.agent_with(defaults), |cx| {
        let session = cx
            .send_request(NewSessionRequest::new(workspace))
            .block_task()
            .await?;
        cx.send_request(text_prompt(&session.session_id, MAX_STEPS))
            .block_task()
            .await
    });

    assert_eq!(
        response.stop_reason,
        acp::v1::schema::StopReason::MaxTurnRequests
    );
    let telemetry = telemetry(&response);
    assert_eq!(telemetry["stopReason"], json!("max_steps"));
    assert_eq!(telemetry["acpStopReason"], json!("max_turn_requests"));
    assert!(
        telemetry.get("gracefulMaxSteps").is_none(),
        "a strict ceiling is not reported as a graceful end of turn"
    );

    harness.stop().await;
}

/// A broker that stops mid-turn must name the reason in the JSON-RPC `message`, not only in `data`.
///
/// A harness that renders just `message` showed every broker stop as a bare "Internal error", which
/// made a shared daemon exiting look like an LLM provider fault. This asserts the error the client
/// actually receives: internal error code, a message naming the stop and the reason, and the broker
/// session that was interrupted.
#[tokio::test]
async fn a_broker_that_stops_mid_turn_names_the_reason_in_the_error_message() {
    let harness = Harness::start().await;
    let workspace = harness.workspace();
    let canonical_cwd = std::fs::canonicalize(&workspace).expect("canonical workspace");
    let runner = Arc::clone(&harness.runner);
    let agent = harness.agent();
    let (agent_end, client_end) = Channel::duplex();
    let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });
    let sink = Arc::new(UpdateSink::default());
    let observes = Arc::clone(&sink);
    let settles = Arc::clone(&sink);
    let client = Client.v1().on_receive_notification(
        async move |notification: SessionNotification, _cx: ConnectionTo<Agent>| {
            observes.push(notification.update);
            Ok(())
        },
        acp::on_receive_notification!(),
    );

    let broker = Arc::clone(
        harness
            .handle
            .broker
            .lock()
            .expect("broker lock")
            .as_ref()
            .expect("the harness must own a live broker"),
    );
    let cwd = canonical_cwd;
    let error = timeout(
        STEP,
        client.connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
            cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                .block_task()
                .await?;
            let session = cx
                .send_request(NewSessionRequest::new(cwd))
                .block_task()
                .await?;
            // `HOLD` blocks until cancelled, so the turn is streaming when the broker goes away.
            let pending = cx.send_request(text_prompt(&session.session_id, HOLD));
            runner.wait_started().await;
            // Wait for the first streamed update: the turn is subscribed to broker events by then,
            // so the shutdown lands while the prompt is streaming rather than before it.
            settles.wait_first().await;
            // The shared daemon exits under the running turn, exactly like an operator stop or an
            // idle timeout that raced a client.
            broker.shutdown();
            let failed = pending
                .block_task()
                .await
                .expect_err("a turn whose broker stopped must fail");
            Ok::<_, acp::Error>(failed)
        }),
    )
    .await
    .expect("ACP client script must finish")
    .expect("ACP client connection must succeed");
    let _ = timeout(STEP, agent_task).await;

    assert_eq!(
        error.code,
        ErrorCode::INTERNAL_ERROR,
        "the stop must keep the internal error code: {error:?}"
    );
    assert!(
        error.message.contains("WorkBee broker stopped"),
        "the message itself must say the broker stopped: {}",
        error.message
    );
    assert!(
        error.message.contains("signal"),
        "the message must carry the stop reason: {}",
        error.message
    );
    assert!(
        error.message.contains("sess_"),
        "the message must name the interrupted broker session: {}",
        error.message
    );

    harness.stop().await;
}

/// One execute_code turn with two file edits and a preset run arrives as an outer execute card
/// plus per-action child cards linked back to it by `_meta.workbee.parentToolCallId`.
#[tokio::test]
async fn sandbox_actions_reach_the_client_as_child_cards_with_parent_meta() {
    let harness = Harness::start().await;
    let workspace = harness.workspace();
    let canonical_cwd = std::fs::canonicalize(&workspace).expect("canonical workspace");
    let agent = harness.agent();
    let sink = Arc::new(UpdateSink::default());
    let observes = Arc::clone(&sink);
    let (agent_end, client_end) = Channel::duplex();
    let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });
    let client = Client.v1().on_receive_notification(
        async move |notification: SessionNotification, _cx: ConnectionTo<Agent>| {
            observes.push(notification.update);
            Ok(())
        },
        acp::on_receive_notification!(),
    );

    let cwd = canonical_cwd;
    timeout(
        STEP,
        client.connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
            cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                .block_task()
                .await?;
            let session = cx
                .send_request(NewSessionRequest::new(cwd))
                .block_task()
                .await?;
            cx.send_request(text_prompt(&session.session_id, SANDBOX_ACTIONS))
                .block_task()
                .await
        }),
    )
    .await
    .expect("ACP client script must finish")
    .expect("ACP client connection must succeed");
    timeout(STEP, agent_task)
        .await
        .expect("agent must stop after the client disconnects")
        .expect("agent task must join")
        .expect("agent connection must end cleanly");

    let updates = sink.take();
    let calls: Vec<_> = updates
        .iter()
        .filter_map(|update| match update {
            SessionUpdate::ToolCall(call) => Some(call.clone()),
            _ => None,
        })
        .collect();
    let outer_id = ToolCallId::new("call_exec_1");
    let outer = calls
        .iter()
        .find(|call| call.tool_call_id == outer_id)
        .expect("the outer execute card");
    assert_eq!(
        outer.kind,
        ToolKind::Other,
        "an execute card would render as the generic `Ran command`"
    );
    assert_eq!(outer.title, "Sandbox step");
    assert_eq!(
        outer.raw_input,
        Some(json!({ "code": "return 'scripted';" })),
        "the script stays expandable on the outer card"
    );

    let edits: Vec<_> = calls
        .iter()
        .filter(|call| call.kind == ToolKind::Edit)
        .collect();
    assert_eq!(edits.len(), 2, "one edit card per file: {calls:?}");
    for (card, path) in edits.iter().zip(["/workspace/a.rs", "/workspace/b.rs"]) {
        assert_eq!(card.status, ToolCallStatus::InProgress);
        assert_eq!(card.locations[0].path, PathBuf::from(path));
        assert_eq!(card.locations[0].line, Some(1));
        assert!(card.content.is_empty(), "no diff before the result");
        let parent = card
            .meta
            .as_ref()
            .and_then(|meta| meta.get("workbee"))
            .and_then(|workbee| workbee.get("parentToolCallId"));
        assert_eq!(parent, Some(&json!("call_exec_1")), "{card:?}");

        let settled = updates
            .iter()
            .find_map(|update| match update {
                SessionUpdate::ToolCallUpdate(update)
                    if update.tool_call_id == card.tool_call_id =>
                {
                    Some(update)
                }
                _ => None,
            })
            .expect("every edit card must settle through a tool_call_update");
        assert_eq!(settled.fields.status, Some(ToolCallStatus::Completed));
        let Some([ToolCallContent::Diff(diff)]) = settled.fields.content.as_deref() else {
            panic!("expected one diff on {settled:?}");
        };
        assert_eq!(diff.path, PathBuf::from(path));
        assert!(diff.old_text.is_some() && !diff.new_text.is_empty());
    }

    let preset = calls
        .iter()
        .find(|call| call.tool_call_id != outer_id && call.kind == ToolKind::Execute)
        .expect("the preset card");
    assert_eq!(preset.status, ToolCallStatus::InProgress);
    assert_eq!(preset.title, "runPreset /workspace");
    let preset_settled = updates
        .iter()
        .find_map(|update| match update {
            SessionUpdate::ToolCallUpdate(update) if update.tool_call_id == preset.tool_call_id => {
                Some(update)
            }
            _ => None,
        })
        .expect("the preset card must settle");
    assert_eq!(
        preset_settled.fields.content,
        Some(vec![ToolCallContent::Content(Content::new(
            ContentBlock::Text(TextContent::new("preset output"))
        ))])
    );

    // The outer card settles with the read-only call count in its `_meta`.
    let outer_finished = updates
        .iter()
        .find_map(|update| match update {
            SessionUpdate::ToolCallUpdate(update) if update.tool_call_id == outer_id => {
                Some(update)
            }
            _ => None,
        })
        .expect("the outer card must settle");
    assert_eq!(
        outer_finished.fields.status,
        Some(ToolCallStatus::Completed)
    );
    assert_eq!(
        outer_finished.fields.title.as_deref(),
        Some("Sandbox: 2 reads · 2 changes · 1 command"),
        "the settled card summarizes the step instead of keeping the generic title"
    );
    assert_eq!(
        outer_finished
            .meta
            .as_ref()
            .and_then(|meta| meta.get("workbee"))
            .and_then(|workbee| workbee.get("readOnlyCalls")),
        Some(&json!(2))
    );

    harness.stop().await;
}

/// The command assembled by the code-mode observer survives the broker event and the ACP mapping,
/// which is what T3 Code reads as `rawInput.command`.
#[test]
fn preset_action_events_reach_acp_with_the_real_command() {
    let args = json!({ "preset": "cargo", "args": ["test", "-p", "x"] });
    let events = workbee_codemode::action_events("runPreset", &args, None, None, 1, 0, None);
    let action = BrokerSandboxAction {
        session_id: "sess_test".to_string(),
        run_id: "run_test".to_string(),
        parent_call_id: "call_exec_1".to_string(),
        workspace_root: PathBuf::from("/workspace"),
        action: events[0].clone(),
    };
    let update = workbee_acp::mapping::sandbox_action_update(&action);
    let SessionUpdate::ToolCall(call) = update else {
        panic!("expected a tool_call, got {update:?}");
    };
    assert_eq!(
        call.tool_call_id,
        ToolCallId::new("call_exec_1:sandbox-1-0")
    );
    assert_eq!(call.title, "Run preset cargo test -p x");
    assert_eq!(
        call.raw_input,
        Some(json!({ "command": "cargo test -p x" }))
    );
}

/// Ask titles the scripted client saw; reused to assert the prompt content.
#[derive(Debug, Default)]
struct AskedSink {
    titles: Mutex<Vec<String>>,
}

/// Runs one editor turn whose runner asks for a publish confirmation.
async fn confirm_turn(
    approve: bool,
    confirm_enabled: bool,
) -> (PromptResponse, Vec<ObservedRun>, Vec<String>, Vec<bool>) {
    let harness = Harness::start().await;
    let repo = harness.repo();
    let runner = Arc::clone(&harness.runner);
    let defaults = AcpDefaults::new(AcpConfig {
        default_read_only: false,
        require_read_only: false,
        scope_to_cwd: true,
        keep_worktree: true,
        confirm_publish_pr: confirm_enabled,
        ..Default::default()
    })
    .expect("defaults");
    let agent = harness.agent_with(defaults);
    let asked = Arc::new(AskedSink::default());
    let (agent_end, client_end) = Channel::duplex();
    let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });
    let asked_for_handler = Arc::clone(&asked);
    let client = Client
        .v1()
        .on_receive_notification(
            async move |_notification: SessionNotification, _cx: ConnectionTo<Agent>| Ok(()),
            acp::on_receive_notification!(),
        )
        .on_receive_request(
            move |request: RequestPermissionRequest,
                  responder: acp::v1::Responder<RequestPermissionResponse>,
                  _cx| {
                let asked = Arc::clone(&asked_for_handler);
                async move {
                    let approve = approve;
                    let title = request.tool_call.fields.title.clone().unwrap_or_default();
                    asked.titles.lock().expect("asked lock").push(title);
                    let outcome = if approve {
                        RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                            "allow_once",
                        ))
                    } else {
                        RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                            "reject_once",
                        ))
                    };
                    let _ = responder.respond(RequestPermissionResponse::new(outcome));
                    Ok::<(), acp::Error>(())
                }
            },
            acp::on_receive_request!(),
        );
    let cwd = repo.clone();
    let response = timeout(
        STEP,
        client.connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
            cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                .block_task()
                .await?;
            let session = cx
                .send_request(NewSessionRequest::new(cwd))
                .block_task()
                .await?;
            cx.send_request(text_prompt(&session.session_id, ASK_CONFIRM_REPORT))
                .block_task()
                .await
        }),
    )
    .await
    .expect("ACP client script must finish")
    .expect("ACP client connection must succeed");
    timeout(STEP, agent_task)
        .await
        .expect("agent must stop after the client disconnects")
        .expect("agent task must join")
        .expect("agent connection must end cleanly");
    let runs = runner.observed_runs();
    let titles = asked.titles.lock().expect("asked lock").clone();
    let answers = runner.confirmation_answers();
    assert_eq!(
        runner.pending_confirmations(),
        0,
        "every ask is removed once answered"
    );
    harness.stop().await;
    (response, runs, titles, answers)
}

#[tokio::test]
async fn publish_confirmation_approval_completes_the_turn() {
    let (response, runs, titles, answers) = confirm_turn(true, true).await;
    assert_eq!(answers, vec![true], "the runner must receive the approval");
    assert!(!titles.is_empty(), "expected a permission ask, got none");
    let ask = &titles[0];
    assert!(ask.contains("feat/test"), "branch in ask: {ask}");
    assert!(ask.contains("2 changed files"), "count in ask: {ask}");
    assert!(ask.contains("feat: test"), "commit/pr title in ask: {ask}");
    assert_eq!(response.stop_reason, acp::v1::schema::StopReason::EndTurn);
    assert_eq!(runs.len(), 1);
    assert_eq!(
        runs[0].tags.get(CONFIRM_PUBLISH_PR_TAG).map(String::as_str),
        Some("1"),
        "ACP mark reaches the runner through tags"
    );
}

#[tokio::test]
async fn publish_confirmation_rejection_fails_closed() {
    let (_response, runs, titles, answers) = confirm_turn(false, true).await;
    assert_eq!(titles.len(), 1, "the ask still happens: {titles:?}");
    assert_eq!(
        answers,
        vec![false],
        "a rejection must reach the runner as false"
    );
    assert_eq!(runs.len(), 1);
    assert_eq!(
        runs[0].tags.get(CONFIRM_PUBLISH_PR_TAG).map(String::as_str),
        Some("1")
    );
}

#[tokio::test]
async fn publish_confirmation_stays_off_by_default() {
    // The scripted runner asks unconditionally (it knows nothing of the switch); what must stay
    // off is the ACP mark that would arm the real publish path's confirmation gate.
    let (_response, runs, _titles, _answers) = confirm_turn(true, false).await;
    assert_eq!(runs.len(), 1);
    assert!(
        !runs[0].tags.contains_key(CONFIRM_PUBLISH_PR_TAG),
        "no mark while confirm is off"
    );
}

#[tokio::test]
async fn publish_confirmation_fails_closed_when_the_client_disconnects() {
    let harness = Harness::start().await;
    let repo = harness.repo();
    let runner = Arc::clone(&harness.runner);
    let defaults = AcpDefaults::new(AcpConfig {
        default_read_only: false,
        require_read_only: false,
        scope_to_cwd: true,
        keep_worktree: true,
        confirm_publish_pr: true,
        ..Default::default()
    })
    .expect("defaults");
    let agent = harness.agent_with(defaults);
    let asked = Arc::new(Notify::new());
    let (agent_end, client_end) = Channel::duplex();
    let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });
    let asked_for_handler = Arc::clone(&asked);
    let client = Client
        .v1()
        .on_receive_notification(
            async move |_notification: SessionNotification, _cx: ConnectionTo<Agent>| Ok(()),
            acp::on_receive_notification!(),
        )
        .on_receive_request(
            move |_request: RequestPermissionRequest,
                  responder: acp::v1::Responder<RequestPermissionResponse>,
                  _cx| {
                let asked = Arc::clone(&asked_for_handler);
                async move {
                    // Never answer: the user walks away and the client disconnects with the
                    // ask still open.
                    tokio::spawn(async move {
                        let _held = responder;
                        std::future::pending::<()>().await;
                    });
                    asked.notify_one();
                    Ok::<(), acp::Error>(())
                }
            },
            acp::on_receive_request!(),
        );
    let cwd = repo.clone();
    let asked_for_script = Arc::clone(&asked);
    timeout(
        STEP,
        client.connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
            cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                .block_task()
                .await?;
            let session = cx
                .send_request(NewSessionRequest::new(cwd))
                .block_task()
                .await?;
            let _prompt = cx.send_request(text_prompt(&session.session_id, ASK_CONFIRM_REPORT));
            asked_for_script.notified().await;
            Ok(())
        }),
    )
    .await
    .expect("ACP client script must finish")
    .expect("ACP client connection must succeed");
    let _ = timeout(STEP, agent_task)
        .await
        .expect("agent must stop after the client disconnects");

    // Well inside the scripted runner's own 15 s give-up deadline: the disconnect itself must
    // release the ask, not a timeout.
    let deadline = Instant::now() + Duration::from_secs(5);
    while runner.pending_confirmations() > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        runner.pending_confirmations(),
        0,
        "a disconnect must drop the open ask"
    );
    assert!(
        !runner.confirmation_answers().contains(&true),
        "a disconnect must never approve: {:?}",
        runner.confirmation_answers()
    );
    harness.stop().await;
}

#[tokio::test]
async fn inline_png_is_staged_and_reaches_the_scripted_runner_by_content_address() {
    const PNG_BASE64: &str = "iVBORw0KGgp0ZXN0";
    const PNG_SHA256: &str = "7428e98493880d020400580e2ce7e49cb21b3c55d4dd09d6c401c54e1d7d0817";

    let harness = Harness::start().await;
    let cwd = std::fs::canonicalize(harness.workspace()).expect("canonical workspace");
    let runner = Arc::clone(&harness.runner);
    let agent = harness.agent();
    let (agent_end, client_end) = Channel::duplex();
    let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });

    let client = Client.v1();
    let initialize = timeout(
        STEP,
        client.connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
            let initialize = cx
                .send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                .block_task()
                .await?;
            let session = cx
                .send_request(NewSessionRequest::new(cwd))
                .block_task()
                .await?;
            let pending = cx.send_request(PromptRequest::new(
                session.session_id,
                vec![
                    ContentBlock::Text(TextContent::new("review this screenshot")),
                    ContentBlock::Image(ImageContent::new(PNG_BASE64, "image/png")),
                ],
            ));
            runner.wait_started().await;
            pending.block_task().await?;
            Ok::<_, acp::Error>(initialize)
        }),
    )
    .await
    .expect("ACP client script must finish")
    .expect("ACP client connection must succeed");
    timeout(STEP, agent_task)
        .await
        .expect("agent must stop after the client disconnects")
        .expect("agent task must join")
        .expect("agent connection must end cleanly");

    assert!(
        initialize.agent_capabilities.prompt_capabilities.image,
        "inline images must be advertised when enabled"
    );
    let observed = harness.runner.observed_run();
    assert_eq!(observed.images.len(), 1, "{observed:?}");
    assert_eq!(observed.images[0].sha256, PNG_SHA256);
    assert_eq!(observed.images[0].mime, "image/png");
    assert_eq!(observed.images[0].bytes.len(), 12);
    let staged = harness
        .layout
        .data_dir()
        .join("attachments")
        .join(format!("{PNG_SHA256}.png"));
    assert!(staged.is_file(), "attachment must exist at {staged:?}");
    assert!(
        observed
            .prompt
            .contains("[image: image/png, 12 bytes, sha256:7428e9849388]"),
        "prompt must carry a safe summary: {}",
        observed.prompt
    );
    assert!(
        !observed.prompt.contains(PNG_BASE64),
        "base64 must never enter the task prompt"
    );
    harness.stop().await;
}

#[tokio::test]
async fn non_allowlisted_image_degrades_to_a_placeholder_without_images() {
    const PNG_BASE64: &str = "iVBORw0KGgp0ZXN0";

    let harness = Harness::start().await;
    let cwd = std::fs::canonicalize(harness.workspace()).expect("canonical workspace");
    let runner = Arc::clone(&harness.runner);
    let agent = harness.agent();
    let (agent_end, client_end) = Channel::duplex();
    let agent_task = tokio::spawn(async move { agent.connect_to(agent_end).await });

    let client = Client.v1();
    timeout(
        STEP,
        client.connect_with(client_end, async move |cx: ConnectionTo<Agent>| {
            cx.send_request(InitializeRequest::new(acp::schema::ProtocolVersion::V1))
                .block_task()
                .await?;
            let session = cx
                .send_request(NewSessionRequest::new(cwd))
                .block_task()
                .await?;
            let pending = cx.send_request(PromptRequest::new(
                session.session_id,
                vec![
                    ContentBlock::Text(TextContent::new("review this screenshot")),
                    ContentBlock::Image(ImageContent::new(PNG_BASE64, "image/svg+xml")),
                ],
            ));
            runner.wait_started().await;
            pending.block_task().await?;
            Ok::<_, acp::Error>(())
        }),
    )
    .await
    .expect("ACP client script must finish")
    .expect("ACP client connection must succeed");
    timeout(STEP, agent_task)
        .await
        .expect("agent must stop after the client disconnects")
        .expect("agent task must join")
        .expect("agent connection must end cleanly");

    let observed = harness.runner.observed_run();
    assert!(observed.images.is_empty(), "{observed:?}");
    assert!(
        observed
            .prompt
            .contains("[image omitted: MIME type not allowed: image/svg+xml]"),
        "prompt must explain the degradation: {}",
        observed.prompt
    );
    assert_eq!(
        std::fs::read_dir(harness.layout.data_dir().join("attachments"))
            .map(|entries| entries.count())
            .unwrap_or(0),
        0,
        "a rejected image must not be staged"
    );
    harness.stop().await;
}
