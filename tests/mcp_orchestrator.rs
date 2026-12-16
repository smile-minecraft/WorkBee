//! Orchestrator MCP (`workbee mcp`) end-to-end suite.
//!
//! Every test boots a real UDS broker on a private `/tmp` runtime directory with a deterministic
//! session runner (no LLM, no network), serves `OrchestratorMcpServer` over an in-memory duplex
//! transport, and drives it with an `rmcp` client exactly as an orchestrator agent would.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::{RoleClient, RunningService, ServiceError};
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
use tokio::task::JoinHandle;
use tokio::time::timeout;

use workbee_broker::protocol::{EffectiveLimits, SessionOutcome, SessionTelemetrySummary};
use workbee_broker::session::{SessionMeter, SessionRunner, SessionTask};
use workbee_broker::worktree::completed_commit;
use workbee_broker::{
    Broker, BrokerClient, BrokerConfig, BrokerError, BrokerLauncher, BrokerSpawner,
    FixedMemoryProbe, RuntimePaths,
};
use workbee_core::{
    CacheMetrics, CodeModeMetrics, GuardrailMetrics, MissingDataDirPolicy, RetentionConfig,
    RunTelemetry, SCHEMA_VERSION, StopReason, StorageLayout, TelemetryWriter, TokenMetrics,
    WorkbeeConfig, generate_run_id,
};
use workbee_mcp::{ORCHESTRATOR_TOOLS, OrchestratorMcpServer};

const STEP: Duration = Duration::from_secs(10);

/// Deterministic runner: `hold` blocks until cancelled, `telemetry` commits and records, anything
/// else completes immediately.
#[derive(Debug)]
struct ScriptedRunner {
    observed: Mutex<Vec<(String, EffectiveLimits)>>,
    telemetry_path: PathBuf,
}

impl ScriptedRunner {
    fn new(telemetry_path: PathBuf) -> Self {
        Self {
            observed: Mutex::new(Vec::new()),
            telemetry_path,
        }
    }

    /// Commits inside the worktree, then appends a v1 record exactly as the agent loop does.
    ///
    /// The broker's only telemetry writer is `AgentLoopRunner`, which needs an LLM endpoint this
    /// suite must never start, so the runner writes through the same `TelemetryWriter` the agent
    /// loop uses: the on-disk contract stays real while the test stays deterministic.
    fn record_and_complete(&self, task: &SessionTask) -> Result<SessionOutcome, BrokerError> {
        let worktree = task.worktree_path.as_deref();
        if let Some(worktree) = worktree {
            commit_all(worktree);
        }
        let now = chrono::Utc::now();
        let tokens = TokenMetrics {
            input: 11,
            cache_read: 2,
            cache_write: 1,
            output: 5,
        };
        let record = RunTelemetry {
            schema_version: SCHEMA_VERSION,
            run_id: generate_run_id(),
            session_id: task.session_id.clone(),
            project_id: task.project_id.clone(),
            work_id: task.work_id.clone(),
            project_root: task.repo_root.to_string_lossy().into_owned(),
            worktree_path: worktree.map(|path| path.to_string_lossy().into_owned()),
            branch_name: task.branch_name.clone(),
            base_commit: task.base_commit.clone(),
            completed_commit: worktree
                .and_then(|path| completed_commit(path, task.base_commit.as_deref())),
            tags: task.tags.clone(),
            harness: "workbee".to_string(),
            harness_version: env!("CARGO_PKG_VERSION").to_string(),
            model: task
                .model
                .clone()
                .unwrap_or_else(|| "scripted-model".to_string()),
            profile: task.limits.profile,
            prompt_prefix_hash: format!("blake3:{}", "0".repeat(64)),
            started_at: now,
            ended_at: now,
            duration_ms: 0,
            stop_reason: StopReason::Completed,
            steps: 1,
            max_steps: task.limits.max_steps,
            tokens,
            cache: CacheMetrics::default(),
            code_mode: CodeModeMetrics::default(),
            guardrails: GuardrailMetrics::default(),
        };
        TelemetryWriter::new(self.telemetry_path.clone(), &RetentionConfig::default())
            .append(&record)?;
        Ok(SessionOutcome {
            stop_reason: StopReason::Completed,
            steps: 1,
            summary: Some(format!("done: {}", task.prompt)),
            telemetry_summary: Some(SessionTelemetrySummary {
                steps: 1,
                max_steps: task.limits.max_steps,
                duration_ms: 0,
                exec_queue_wait_ms: 0,
                ram_throttle_ms: 0,
                broker_read_cache_hits: 0,
                broker_read_cache_misses: 0,
                tokens,
            }),
            pr_url: None,

            stop_detail: None,
            structured_output: None,
            structured_output_error: None,
        })
    }
}

impl SessionRunner for ScriptedRunner {
    async fn run(
        &self,
        task: SessionTask,
        meter: Arc<SessionMeter>,
    ) -> Result<SessionOutcome, BrokerError> {
        self.observed
            .lock()
            .expect("observed lock")
            .push((task.session_id.clone(), task.limits.clone()));
        meter.set_steps(1);
        if task.prompt == "hold" {
            task.cancel.cancelled().await;
            return Ok(SessionOutcome {
                stop_reason: StopReason::Cancelled,
                steps: 1,
                summary: Some("cancelled by orchestrator".to_string()),
                telemetry_summary: None,
                pr_url: None,

                stop_detail: None,
                structured_output: None,
                structured_output_error: None,
            });
        }
        if task.prompt == "telemetry" {
            return self.record_and_complete(&task);
        }
        if task.prompt == "edit"
            && let Some(worktree) = &task.worktree_path
        {
            // A worktree the session never changed is removed even when kept.
            std::fs::write(worktree.join("EDITED.md"), "edited\n").expect("edit worktree");
        }
        Ok(SessionOutcome::completed(
            1,
            format!("done: {}", task.prompt),
        ))
    }
}

/// Spawner that must never run: the broker under test is already listening.
#[derive(Debug, Default)]
struct CountingSpawner {
    calls: AtomicUsize,
}

impl BrokerSpawner for CountingSpawner {
    fn spawn(&self, _runtime: &RuntimePaths) -> Result<(), BrokerError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Err(BrokerError::SpawnFailed(
            "tests never launch a broker process".to_string(),
        ))
    }
}

/// Ceilings deliberately far below the built-in defaults so clamping is observable.
fn strict_config() -> WorkbeeConfig {
    let mut config = WorkbeeConfig::default();
    config.limits.max_io_concurrency = 4;
    config.limits.max_exec_concurrency = 2;
    config.limits.default_max_steps = 6;
    config.limits.scout_max_steps = Some(4);
    config.limits.default_timeout_secs = 30;
    config.limits.max_context_tokens = 2_000;
    config.rules.max_explicit_skills = 1;
    config
}

struct Harness {
    client: RunningService<RoleClient, ()>,
    broker: Arc<Broker>,
    broker_task: JoinHandle<Result<(), BrokerError>>,
    server_task: JoinHandle<()>,
    runner: Arc<ScriptedRunner>,
    spawner: Arc<CountingSpawner>,
    data_dir: PathBuf,
    tmp: TempDir,
}

impl Harness {
    async fn start() -> Self {
        let tmp = short_tempdir().expect("short /tmp dir for the UDS path");
        let runtime = RuntimePaths::new(tmp.path().join("run"));
        let layout = StorageLayout::resolve(
            tmp.path().join("data"),
            MissingDataDirPolicy::Fail,
            RetentionConfig::default(),
        )
        .expect("resolve data dir");
        layout.ensure_dirs().expect("ensure data dirs");
        let data_dir = layout.data_dir().to_path_buf();

        let config = strict_config();
        let broker_config = BrokerConfig::new(layout)
            .with_workbee_config(&config)
            .with_runtime(runtime.clone())
            .with_idle_timeout(None)
            .with_worktree_gc_interval(None)
            .with_ram_check_interval(Duration::from_secs(3600));
        let runner = Arc::new(ScriptedRunner::new(data_dir.join("telemetry.jsonl")));
        let broker = Broker::builder(broker_config)
            .runner(Arc::clone(&runner) as _)
            .publish_confirmations(workbee_broker::agent::confirmations::shared())
            .memory_probe(Arc::new(FixedMemoryProbe::new(0.75)))
            .build()
            .expect("build broker");
        let broker_task = tokio::spawn(Arc::clone(&broker).run());
        wait_for_socket(&runtime).await;

        let spawner = Arc::new(CountingSpawner::default());
        let launcher = BrokerLauncher::new(runtime)
            .with_spawner(Arc::clone(&spawner) as _)
            .with_startup_timeout(Duration::from_millis(200));
        let server = OrchestratorMcpServer::new(launcher, config);

        let (server_io, client_io) = tokio::io::duplex(1 << 16);
        let server_task = tokio::spawn(async move {
            // The server ends with a transport error once the client disconnects at teardown.
            let _ = server.serve_transport(server_io).await;
        });
        let client = timeout(STEP, ().serve(client_io))
            .await
            .expect("MCP initialize must finish")
            .expect("MCP client handshake");

        Self {
            client,
            broker,
            broker_task,
            server_task,
            runner,
            spawner,
            data_dir,
            tmp,
        }
    }

    async fn call(&self, tool: &str, args: Value) -> Result<CallToolResult, ServiceError> {
        let Value::Object(arguments) = args else {
            panic!("tool arguments must be a JSON object");
        };
        let mut params = CallToolRequestParams::new(tool.to_string());
        params.arguments = Some(arguments);
        timeout(STEP, self.client.call_tool(params))
            .await
            .expect("tool call must not hang")
    }

    async fn call_ok(&self, tool: &str, args: Value) -> Value {
        let result = self
            .call(tool, args)
            .await
            .unwrap_or_else(|err| panic!("{tool} failed: {err}"));
        assert_ne!(result.is_error, Some(true), "{tool} reported a tool error");
        // The JSON text block reaches every client; rmcp drops non-object `structuredContent`
        // for peers on older protocol versions, so it is only cross-checked when present.
        let text = result
            .content
            .first()
            .and_then(|block| block.as_text())
            .unwrap_or_else(|| panic!("{tool} must return a JSON text block"));
        let payload: Value = serde_json::from_str(&text.text)
            .unwrap_or_else(|err| panic!("{tool} returned non-JSON text: {err}"));
        if let Some(structured) = result.structured_content {
            assert_eq!(
                structured, payload,
                "{tool} text and structured output differ"
            );
        }
        payload
    }

    async fn call_err(&self, tool: &str, args: Value) -> String {
        match self.call(tool, args).await {
            Err(ServiceError::McpError(error)) => error.message.to_string(),
            Err(other) => panic!("{tool}: expected an MCP error, got transport error {other}"),
            Ok(result) => panic!("{tool}: expected rejection, got {result:?}"),
        }
    }

    async fn broker_info(&self) -> Value {
        self.call_ok("bee_broker_info", json!({})).await
    }

    fn observed_limits(&self, session_id: &str) -> EffectiveLimits {
        self.runner
            .observed
            .lock()
            .expect("observed lock")
            .iter()
            .find(|(id, _)| id == session_id)
            .map(|(_, limits)| limits.clone())
            .unwrap_or_else(|| panic!("runner never saw {session_id}"))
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

    async fn stop(self) {
        let Self {
            client,
            broker,
            broker_task,
            server_task,
            spawner,
            tmp,
            ..
        } = self;
        assert_eq!(
            spawner.calls.load(Ordering::SeqCst),
            0,
            "the MCP server must reuse the running broker instead of launching one"
        );
        client.cancel().await.expect("close MCP client");
        timeout(STEP, server_task)
            .await
            .expect("MCP server must stop after disconnect")
            .expect("MCP server task");
        broker.shutdown();
        timeout(STEP, broker_task)
            .await
            .expect("broker must stop")
            .expect("broker task")
            .expect("broker run");
        drop(tmp);
    }
}

async fn wait_for_socket(runtime: &RuntimePaths) {
    let deadline = Instant::now() + STEP;
    loop {
        match BrokerClient::connect(runtime).await {
            Ok(_) => return,
            Err(BrokerError::NotRunning) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(err) => panic!("broker never became reachable: {err}"),
        }
    }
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

fn path_str(path: &Path) -> String {
    path.to_str().expect("utf-8 test path").to_string()
}

/// Commits one file in `dir` so a session worktree advances its `HEAD`.
fn commit_all(dir: &Path) {
    let run = |args: &[&str]| {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    };
    std::fs::write(dir.join("work.txt"), "work\n").expect("write work");
    run(&["add", "."]);
    run(&["commit", "--quiet", "-m", "session work"]);
}

fn session_ids(spawned: &Value) -> Vec<String> {
    spawned
        .as_array()
        .expect("bee_spawn returns an array")
        .iter()
        .map(|item| item["sessionId"].as_str().expect("sessionId").to_string())
        .collect()
}

fn sessions_by_id(status: &Value) -> Map<String, Value> {
    status["sessions"]
        .as_array()
        .expect("sessions array")
        .iter()
        .map(|session| {
            (
                session["sessionId"]
                    .as_str()
                    .expect("sessionId")
                    .to_string(),
                session.clone(),
            )
        })
        .collect()
}

#[tokio::test]
async fn tools_list_exposes_exactly_the_four_orchestrator_tools() {
    let harness = Harness::start().await;

    let tools = timeout(STEP, harness.client.list_all_tools())
        .await
        .expect("tools/list must not hang")
        .expect("tools/list");
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_ref()).collect();
    assert_eq!(names, ORCHESTRATOR_TOOLS);
    assert_eq!(
        names,
        ["bee_spawn", "bee_status", "bee_cancel", "bee_broker_info"]
    );

    // Negative allowlist: nothing that could edit config, widen the sandbox, or open the network.
    for name in &names {
        for forbidden in [
            "config", "sandbox", "network", "limit", "allow", "set_", "update",
        ] {
            assert!(
                !name.contains(forbidden),
                "tool {name} must not look like a {forbidden} mutation"
            );
        }
    }

    for tool in &tools {
        assert_eq!(
            tool.input_schema.get("additionalProperties"),
            Some(&Value::Bool(false)),
            "{} must reject unknown top-level arguments",
            tool.name
        );
    }

    let spawn = tools
        .iter()
        .find(|tool| tool.name == "bee_spawn")
        .expect("bee_spawn");
    let schema = Value::Object((*spawn.input_schema).clone());
    let task_schema = schema
        .pointer("/$defs/BeeSpawnTaskInput")
        .expect("task schema definition");
    let task_fields: BTreeSet<&str> = task_schema["properties"]
        .as_object()
        .expect("task properties")
        .keys()
        .map(String::as_str)
        .collect();
    let allowed: BTreeSet<&str> = [
        "projectId",
        "workId",
        "cwd",
        "profile",
        "readOnly",
        "scopePaths",
        "prompt",
        "model",
        "skills",
        "acceptance",
        "useWorktree",
        "keepWorktree",
        "maxSteps",
        "timeoutSecs",
        "maxContextTokens",
        "branchName",
        "tags",
        "batchId",
        "allowPublishPr",
        "outputSchema",
    ]
    .into_iter()
    .collect();
    assert_eq!(task_fields, allowed);
    assert_eq!(task_schema["additionalProperties"], Value::Bool(false));

    let info = tools
        .iter()
        .find(|tool| tool.name == "bee_broker_info")
        .expect("bee_broker_info");
    let annotations = info.annotations.as_ref().expect("annotations");
    assert_eq!(annotations.read_only_hint, Some(true));
    assert_eq!(annotations.destructive_hint, Some(false));
    let info_props = info
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
        .map(Map::len)
        .unwrap_or(0);
    assert_eq!(info_props, 0, "bee_broker_info takes no parameters");

    for hidden in [
        "set_config",
        "update_limits",
        "enable_network",
        "spawn_session",
    ] {
        let message = harness.call_err(hidden, json!({})).await;
        assert!(message.contains(hidden), "{hidden}: {message}");
    }

    harness.stop().await;
}

#[tokio::test]
async fn batch_spawn_returns_immediately_and_status_waits_for_all() {
    let harness = Harness::start().await;
    let workspace = harness.workspace();
    let repo = harness.repo();

    let spawned = harness
        .call_ok(
            "bee_spawn",
            json!({
                "tasks": [
                    { "cwd": path_str(&workspace), "prompt": "scan", "profile": "scout", "workId": "W-scout" },
                    { "cwd": path_str(&workspace), "prompt": "verify", "profile": "verifier" },
                    {
                        "cwd": path_str(&repo),
                        "prompt": "edit",
                        "profile": "editor",
                        "workId": "W-edit",
                        "scopePaths": ["src/**"],
                        "keepWorktree": true
                    }
                ]
            }),
        )
        .await;

    let items = spawned.as_array().expect("array");
    assert_eq!(items.len(), 3);
    for item in items {
        assert!(
            item["sessionId"].as_str().expect("id").starts_with("sess_"),
            "{item}"
        );
        let state = item["state"].as_str().expect("state");
        assert!(matches!(state, "queued" | "running"), "{state}");
    }
    assert_eq!(items[0]["workId"], "W-scout");
    assert_eq!(items[0]["effectiveLimits"]["profile"], "scout");
    assert!(items[0].get("worktreePath").is_none());
    // The deprecated `profile` alias folds into the unified read-only switch, whose
    // compatibility profile is `scout`.
    assert_eq!(items[1]["effectiveLimits"]["profile"], "scout");

    let editor = &items[2];
    assert_eq!(editor["workId"], "W-edit");
    let worktree = PathBuf::from(editor["worktreePath"].as_str().expect("editor worktree"));
    assert!(worktree.is_dir(), "worktree must exist right after spawn");
    let branch = editor["branchName"].as_str().expect("editor branch");
    assert!(branch.starts_with("workbee/sess_"), "{branch}");
    assert!(
        !branch.contains("W-edit"),
        "external workId must not leak into branch: {branch}"
    );

    let ids = session_ids(&spawned);
    let status = harness
        .call_ok(
            "bee_status",
            json!({ "sessionIds": ids, "wait": true, "waitMode": "all", "waitTimeoutSecs": 10 }),
        )
        .await;
    let sessions = sessions_by_id(&status);
    assert_eq!(sessions.len(), 3);
    for id in &ids {
        let session = &sessions[id];
        assert_eq!(session["state"], "finished", "{session}");
        assert_eq!(session["stopReason"], "completed");
        assert_eq!(session["steps"], 1);
        assert!(
            session["summary"]
                .as_str()
                .expect("summary")
                .starts_with("done: "),
            "{session}"
        );
        assert!(session["telemetrySummary"].is_object(), "{session}");
    }
    let edited = &sessions[&ids[2]];
    assert_eq!(edited["worktreePath"], editor["worktreePath"]);
    assert_eq!(edited["branchName"], branch);
    assert!(worktree.is_dir(), "keepWorktree=true retains the worktree");

    let queue = &status["queue"];
    assert_eq!(queue["io"]["limit"], 4);
    assert_eq!(queue["exec"]["limit"], 2);
    assert!(queue["ramFreeRatio"].is_number());

    harness.stop().await;
}

#[tokio::test]
async fn status_wait_any_returns_on_first_settled_and_cancel_cleans_worktrees() {
    let harness = Harness::start().await;
    let workspace = harness.workspace();
    let repo = harness.repo();

    let spawned = harness
        .call_ok(
            "bee_spawn",
            json!({
                "tasks": [
                    { "cwd": path_str(&workspace), "prompt": "quick" },
                    {
                        "cwd": path_str(&repo),
                        "prompt": "hold",
                        "profile": "editor",
                        "keepWorktree": true
                    }
                ]
            }),
        )
        .await;
    let ids = session_ids(&spawned);
    let held_worktree = PathBuf::from(
        spawned[1]["worktreePath"]
            .as_str()
            .expect("held editor worktree"),
    );
    assert!(held_worktree.is_dir());

    let any = harness
        .call_ok(
            "bee_status",
            json!({ "sessionIds": ids, "wait": true, "waitMode": "any", "waitTimeoutSecs": 10 }),
        )
        .await;
    let sessions = sessions_by_id(&any);
    assert_eq!(sessions[&ids[0]]["state"], "finished");
    assert_eq!(sessions[&ids[1]]["state"], "running");
    assert_eq!(sessions[&ids[1]]["cancelRequested"], false);

    // A bounded `all` wait on a held session must return at its timeout instead of hanging.
    let started = Instant::now();
    let bounded = harness
        .call_ok(
            "bee_status",
            json!({ "sessionIds": [ids[1]], "wait": true, "waitMode": "all", "waitTimeoutSecs": 1 }),
        )
        .await;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(sessions_by_id(&bounded)[&ids[1]]["state"], "running");

    let cancelled = harness
        .call_ok(
            "bee_cancel",
            json!({ "sessionIds": [ids[1], "sess_unknown"], "cleanupWorktrees": true }),
        )
        .await;
    let outcomes = cancelled["cancellations"]
        .as_array()
        .expect("cancellations");
    assert_eq!(outcomes.len(), 2);
    assert_eq!(outcomes[0]["sessionId"], ids[1]);
    assert_eq!(outcomes[0]["cancelled"], true);
    assert_eq!(outcomes[0]["state"], "finished");
    assert_eq!(outcomes[0]["worktreeRemoved"], true);
    assert_eq!(outcomes[1]["cancelled"], false);
    assert!(
        outcomes[1]["error"]
            .as_str()
            .expect("error")
            .contains("not found")
    );
    assert!(
        !held_worktree.exists(),
        "cleanupWorktrees=true must remove the worktree synchronously"
    );

    let after = harness
        .call_ok("bee_status", json!({ "sessionIds": [ids[1]] }))
        .await;
    let held = &sessions_by_id(&after)[&ids[1]];
    assert_eq!(held["stopReason"], "cancelled");
    assert_eq!(held["cancelRequested"], true);
    assert!(held.get("worktreePath").is_none(), "{held}");

    let info = harness.broker_info().await;
    assert_eq!(info["activeSessions"], 0);

    harness.stop().await;
}

#[tokio::test]
async fn spawn_parameters_are_clamped_to_config_ceilings_end_to_end() {
    let harness = Harness::start().await;
    let workspace = harness.workspace();
    let repo = harness.repo();

    let spawned = harness
        .call_ok(
            "bee_spawn",
            json!({
                "tasks": [
                    {
                        "cwd": path_str(&workspace),
                        "prompt": "unbounded scout",
                        "profile": "scout",
                        "maxSteps": 10_000,
                        "timeoutSecs": 86_400,
                        "maxContextTokens": 10_000_000,
                        "useWorktree": true,
                        "keepWorktree": true
                    },
                    {
                        "cwd": path_str(&repo),
                        "prompt": "unbounded editor",
                        "profile": "editor",
                        "maxSteps": 500,
                        "skills": ["one"]
                    },
                    { "cwd": path_str(&workspace), "prompt": "narrow", "maxSteps": 2, "timeoutSecs": 5 }
                ]
            }),
        )
        .await;
    let items = spawned.as_array().expect("array");

    let scout = &items[0];
    assert_eq!(
        scout["effectiveLimits"]["profile"], "scout",
        "explicit scout profile is respected"
    );
    assert_eq!(scout["effectiveLimits"]["maxSteps"], 4);
    assert_eq!(scout["effectiveLimits"]["timeoutSecs"], 30);
    assert_eq!(scout["effectiveLimits"]["maxContextTokens"], 2_000);
    assert_eq!(scout["effectiveLimits"]["useWorktree"], false);
    assert_eq!(scout["effectiveLimits"]["keepWorktree"], false);
    assert_eq!(
        scout["clamped"],
        json!([
            "maxSteps",
            "timeoutSecs",
            "maxContextTokens",
            "useWorktree",
            "keepWorktree"
        ])
    );
    assert!(scout.get("worktreePath").is_none());

    let editor = &items[1];
    assert_eq!(editor["effectiveLimits"]["maxSteps"], 6);
    assert_eq!(editor["effectiveLimits"]["useWorktree"], true);
    assert_eq!(editor["effectiveLimits"]["keepWorktree"], true);
    assert_eq!(editor["clamped"], json!(["maxSteps"]));

    let narrow = &items[2];
    assert_eq!(
        narrow["effectiveLimits"]["profile"], "editor",
        "omitted profile defaults to editor"
    );
    assert_eq!(narrow["effectiveLimits"]["maxSteps"], 2);
    assert_eq!(narrow["effectiveLimits"]["timeoutSecs"], 5);
    assert!(
        narrow.get("clamped").is_none(),
        "narrowing is never reported as clamping"
    );

    let ids = session_ids(&spawned);
    harness
        .call_ok("bee_status", json!({ "sessionIds": ids, "wait": true }))
        .await;
    // The runner, not just the receipt, must see the clamped ceilings.
    let seen = harness.observed_limits(&ids[0]);
    assert_eq!(
        (seen.max_steps, seen.timeout_secs, seen.max_context_tokens),
        (4, 30, 2_000)
    );
    assert!(!seen.use_worktree);
    assert_eq!(harness.observed_limits(&ids[1]).max_steps, 6);
    assert_eq!(harness.observed_limits(&ids[2]).max_steps, 2);

    harness.stop().await;
}

#[tokio::test]
async fn ceiling_violations_reject_the_whole_batch_without_orphan_sessions() {
    let harness = Harness::start().await;
    let workspace = path_str(&harness.workspace());
    let repo = path_str(&harness.repo());
    let valid = json!({ "cwd": workspace, "prompt": "hold" });

    let rejected = [
        (
            json!({ "cwd": workspace, "prompt": "x", "skills": ["a", "b"] }),
            "exceeding config ceiling of 1",
        ),
        (
            json!({ "cwd": repo, "prompt": "x", "profile": "editor", "useWorktree": false }),
            "isolated git worktree",
        ),
        (
            json!({ "cwd": repo, "prompt": "x", "profile": "editor", "allowInPlace": true }),
            "unknown field `allowInPlace`",
        ),
        (
            json!({ "cwd": workspace, "prompt": "x", "allowNetwork": true }),
            "unknown field `allowNetwork`",
        ),
        (
            json!({ "cwd": workspace, "prompt": "x", "profile": "admin" }),
            "unknown variant `admin`",
        ),
        (
            json!({ "cwd": repo, "prompt": "x", "profile": "editor", "scopePaths": ["../**"] }),
            "parent-directory traversal",
        ),
        (
            json!({ "cwd": repo, "prompt": "x", "profile": "editor", "branchName": "--upload-pack=x" }),
            "invalid git branchName",
        ),
        (
            json!({ "cwd": "relative/dir", "prompt": "x" }),
            "must be an absolute path",
        ),
        (
            json!({ "cwd": workspace, "prompt": "x", "maxSteps": 0 }),
            "maxSteps must be at least 1",
        ),
    ];

    for (bad, expected) in rejected {
        let message = harness
            .call_err(
                "bee_spawn",
                json!({ "tasks": [valid.clone(), bad.clone()], "atomic": true }),
            )
            .await;
        assert!(message.contains(expected), "{bad}: {message}");
    }

    let oversized: Vec<Value> = (0..5).map(|_| valid.clone()).collect();
    let message = harness
        .call_err("bee_spawn", json!({ "tasks": oversized }))
        .await;
    assert!(
        message.contains("exceeding config ceiling of 4"),
        "{message}"
    );

    let message = harness.call_err("bee_spawn", json!({ "tasks": [] })).await;
    assert!(message.contains("at least one task"), "{message}");

    let message = harness
        .call_err(
            "bee_spawn",
            json!({ "tasks": [valid.clone()], "maxIoConcurrency": 99 }),
        )
        .await;
    assert!(
        message.contains("unknown field `maxIoConcurrency`"),
        "{message}"
    );

    let message = harness
        .call_err(
            "bee_status",
            json!({ "sessionIds": ["sess_x"], "waitTimeoutSecs": 0, "wait": true }),
        )
        .await;
    assert!(
        message.contains("waitTimeoutSecs must be at least 1"),
        "{message}"
    );

    let message = harness
        .call_err("bee_cancel", json!({ "sessionIds": [] }))
        .await;
    assert!(
        message.contains("at least one sessionId or batchId"),
        "{message}"
    );

    // Every rejection happened before the broker admitted anything.
    let info = harness.broker_info().await;
    assert_eq!(info["activeSessions"], 0, "{info}");
    assert_eq!(info["retainedSessions"], 0, "{info}");
    assert!(harness.runner.observed.lock().expect("observed").is_empty());

    harness.stop().await;
}

#[tokio::test]
async fn broker_refusal_mid_batch_rolls_back_admitted_sessions() {
    let harness = Harness::start().await;
    let repo = harness.repo();

    // Two tasks in the same atomic batch requesting the same explicit branch name: the first
    // succeeds and creates the worktree/branch, and the second is refused by the broker, rolling
    // back the admitted first session.
    let message = harness
        .call_err(
            "bee_spawn",
            json!({
                "atomic": true,
                "tasks": [
                    { "cwd": path_str(&repo), "prompt": "hold", "profile": "editor", "branchName": "feat/dup-atomic" },
                    { "cwd": path_str(&repo), "prompt": "edit", "profile": "editor", "branchName": "feat/dup-atomic" }
                ]
            }),
        )
        .await;
    assert!(
        message.contains("worktree")
            || message.contains("branch")
            || message.contains("already exists"),
        "{message}"
    );

    let info = harness.broker_info().await;
    assert_eq!(
        info["activeSessions"], 0,
        "the admitted `hold` session must be cancelled by the rollback: {info}"
    );
    assert_eq!(info["retainedSessions"], 1, "{info}");

    harness.stop().await;
}

#[tokio::test]
async fn broker_info_is_a_read_only_capacity_snapshot() {
    let harness = Harness::start().await;

    let first = harness.broker_info().await;
    assert_eq!(first["protocolVersion"], 1);
    assert_eq!(first["dataDirStatus"], "ready");
    assert_eq!(first["dataDirEphemeral"], false);
    assert_eq!(first["activeSessions"], 0);
    assert_eq!(first["ramFreeRatio"], 0.75);
    assert_eq!(first["queue"]["io"]["limit"], 4);
    assert_eq!(first["queue"]["io"]["available"], 4);
    assert_eq!(first["queue"]["exec"]["limit"], 2);
    assert_eq!(first["queue"]["exec"]["available"], 2);
    assert_eq!(
        first["allowedProfiles"],
        json!(["scout", "editor", "verifier"])
    );
    let presets = first["allowedPresets"].as_array().expect("presets");
    assert_eq!(presets.len(), 3);
    let scout_presets = presets
        .iter()
        .find(|entry| entry["profile"] == "scout")
        .expect("scout presets");
    assert!(
        scout_presets["presets"]
            .as_array()
            .expect("preset list")
            .iter()
            .any(|preset| preset == "rg"),
        "{scout_presets}"
    );
    let data_dir = first["dataDir"].as_str().expect("dataDir");
    assert!(data_dir.ends_with("/data"), "{data_dir}");

    let message = harness
        .call_err("bee_broker_info", json!({ "maxIoConcurrency": 99 }))
        .await;
    assert!(message.contains("unknown field"), "{message}");

    let second = harness.broker_info().await;
    for key in [
        "queue",
        "allowedProfiles",
        "allowedPresets",
        "minFreeRamRatio",
        "activeSessions",
        "retainedSessions",
        "dataDir",
    ] {
        assert_eq!(first[key], second[key], "bee_broker_info changed {key}");
    }

    harness.stop().await;
}

/// `readOnly` and the deprecated `profile` alias resolve to one session mode, and a
/// contradiction is refused instead of silently widening a session.
#[tokio::test]
async fn read_only_switch_and_deprecated_profile_alias_resolve_one_session_mode() {
    let harness = Harness::start().await;
    let workspace = harness.workspace();
    let repo = harness.repo();

    let spawned = harness
        .call_ok(
            "bee_spawn",
            json!({
                "tasks": [
                    {
                        "cwd": path_str(&workspace),
                        "prompt": "scan",
                        "readOnly": true,
                        "workId": "W-ro"
                    },
                    {
                        "cwd": path_str(&repo),
                        "prompt": "edit",
                        "readOnly": false,
                        "scopePaths": ["src/**"],
                        "workId": "W-rw"
                    },
                    {
                        "cwd": path_str(&workspace),
                        "prompt": "verify",
                        "profile": "verifier",
                        "workId": "W-alias"
                    }
                ]
            }),
        )
        .await;

    let items = spawned.as_array().expect("array");
    assert_eq!(items.len(), 3);

    assert_eq!(items[0]["effectiveLimits"]["profile"], "scout");
    assert!(
        items[0].get("worktreePath").is_none(),
        "a read-only worker never gets a worktree: {}",
        items[0]
    );

    assert_eq!(items[1]["effectiveLimits"]["profile"], "editor");
    assert!(
        items[1]["worktreePath"].as_str().is_some(),
        "readOnly=false runs in an isolated worktree: {}",
        items[1]
    );

    // The deprecated alias still works and folds into the read-only switch.
    assert_eq!(items[2]["effectiveLimits"]["profile"], "scout");
    assert!(
        items[2].get("worktreePath").is_none(),
        "the profile alias is read-only: {}",
        items[2]
    );

    // Non-atomic mode reports a rejected task as a per-entry failure, not a whole-call error.
    let rejected = harness
        .call_ok(
            "bee_spawn",
            json!({
                "tasks": [{
                    "cwd": path_str(&workspace),
                    "prompt": "contradiction",
                    "readOnly": true,
                    "profile": "editor"
                }]
            }),
        )
        .await;
    let rejected_items = rejected.as_array().expect("array");
    assert_eq!(rejected_items.len(), 1, "{rejected}");
    assert_eq!(rejected_items[0]["index"], 0);
    assert!(
        rejected_items[0]["error"]
            .as_str()
            .is_some_and(|error| error.contains("contradicts")),
        "{rejected}"
    );
    assert!(rejected_items[0].get("sessionId").is_none(), "{rejected}");

    let ids = session_ids(&spawned);
    let status = harness
        .call_ok(
            "bee_status",
            json!({
                "sessionIds": ids,
                "wait": true,
                "waitMode": "all",
                "waitTimeoutSecs": 10
            }),
        )
        .await;
    for id in &ids {
        let session = &sessions_by_id(&status)[id];
        assert_eq!(session["state"], "finished", "{session}");
    }

    harness.stop().await;
}

/// Environment marker the parent half uses to hand a pristine temp `HOME` to the child half.
const PRISTINE_HOME_ENV: &str = "WORKBEE_TEST_PRISTINE_HOME";

/// Spawn → status → `telemetry.jsonl` must work with no WorkBee or SmileWork configuration at all.
///
/// The test re-executes itself with a cleared environment and a throwaway `HOME`, so nothing from
/// the developer machine (a real `~/.config/workbee`, SmileWork tokens, or a stale data dir) can
/// influence the run. A child process is used instead of `set_var` because process-wide environment
/// mutation is unsafe in the 2024 edition and would race every other test in this binary.
#[tokio::test]
async fn spawn_status_and_telemetry_need_no_smilework_config_under_a_pristine_home() {
    if let Some(home) = std::env::var_os(PRISTINE_HOME_ENV) {
        assert_spawn_status_and_telemetry(PathBuf::from(home)).await;
        return;
    }

    let tmp = short_tempdir().expect("short /tmp dir");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).expect("pristine home");
    let output = Command::new(std::env::current_exe().expect("current test binary"))
        .args([
            "--exact",
            "spawn_status_and_telemetry_need_no_smilework_config_under_a_pristine_home",
            "--test-threads",
            "1",
        ])
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", &home)
        .env(PRISTINE_HOME_ENV, &home)
        // Keep the caller's temp root: inside a sandbox it is the only writable temp dir.
        .envs(std::env::var_os("TMPDIR").map(|dir| ("TMPDIR", dir)))
        .output()
        .expect("re-exec the integration test under a pristine environment");
    assert!(
        output.status.success(),
        "the child run under a pristine HOME failed:\n--- stdout ---\n{}\n--- stderr ---\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "the child must actually run the hermetic test, not filter it out:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        std::fs::read_dir(&home).expect("pristine home").count(),
        0,
        "nothing may be created under HOME: no WorkBee data and no SmileWork config is needed"
    );
}

/// Child half of [`spawn_status_and_telemetry_need_no_smilework_config_under_a_pristine_home`].
async fn assert_spawn_status_and_telemetry(home: PathBuf) {
    assert_eq!(
        std::env::var_os("HOME").as_deref(),
        Some(home.as_os_str()),
        "the child must run with the pristine temp HOME"
    );
    assert_eq!(
        std::fs::read_dir(&home).expect("pristine home").count(),
        0,
        "the child starts with an empty HOME"
    );

    let harness = Harness::start().await;
    let repo = harness.repo();

    let spawned = harness
        .call_ok(
            "bee_spawn",
            json!({
                "tasks": [{
                    "cwd": path_str(&repo),
                    "prompt": "telemetry",
                    "profile": "editor",
                    "scopePaths": ["src/**"],
                    "keepWorktree": true,
                    "tags": { "workId": "W-e2e", "projectId": "proj-e2e", "pr": "42" }
                }]
            }),
        )
        .await;
    let receipt = &spawned.as_array().expect("bee_spawn returns an array")[0];
    assert_eq!(
        receipt["workId"], "W-e2e",
        "an empty first-class workId is promoted from the tag"
    );
    assert_eq!(receipt["projectId"], "proj-e2e");
    assert_eq!(receipt["tags"]["pr"], "42");
    let mut ids = session_ids(&spawned);
    let id = ids.remove(0);
    let worktree = PathBuf::from(receipt["worktreePath"].as_str().expect("editor worktree"));
    assert!(worktree.is_dir(), "the editor session runs in a worktree");

    let status = harness
        .call_ok(
            "bee_status",
            json!({
                "sessionIds": [id.clone()],
                "wait": true,
                "waitMode": "all",
                "waitTimeoutSecs": 10
            }),
        )
        .await;
    let session = {
        let mut sessions = sessions_by_id(&status);
        sessions.remove(&id).expect("session status")
    };
    assert_eq!(session["sessionId"], id.as_str());
    assert_eq!(session["state"], "finished");
    assert_eq!(session["profile"], "editor");
    assert_eq!(session["worktreePath"], receipt["worktreePath"]);
    assert_eq!(session["projectId"], "proj-e2e");
    assert_eq!(session["workId"], "W-e2e");
    assert_eq!(
        session["tags"],
        json!({ "pr": "42", "projectId": "proj-e2e", "workId": "W-e2e" }),
        "tags are echoed verbatim next to the promoted ids"
    );
    let base = session["baseCommit"]
        .as_str()
        .expect("worktree session reports its base commit")
        .to_string();
    let completed = session["completedCommit"]
        .as_str()
        .expect("the runner committed, so the session reports a completed commit")
        .to_string();
    assert_ne!(
        completed, base,
        "completedCommit only appears once HEAD moved"
    );
    assert_eq!(completed.len(), 40, "commits are full SHAs: {completed}");
    assert_eq!(session["telemetrySummary"]["tokens"]["input"], 11);
    assert_eq!(session["telemetrySummary"]["tokens"]["output"], 5);

    // The same opaque tags must reach the on-disk v1 record, not just the MCP reply.
    let telemetry = std::fs::read_to_string(harness.data_dir.join("telemetry.jsonl"))
        .expect("the telemetry writer appended a record");
    let records: Vec<Value> = telemetry
        .lines()
        .map(|line| serde_json::from_str(line).expect("telemetry.jsonl is line-delimited JSON"))
        .collect();
    let record = records
        .iter()
        .find(|record| record["sessionId"].as_str() == Some(id.as_str()))
        .expect("one record per run");
    assert_eq!(record["schemaVersion"], 1);
    assert_eq!(record["tags"]["pr"], "42");
    assert_eq!(record["tags"]["workId"], "W-e2e");
    assert_eq!(record["projectId"], "proj-e2e");
    assert_eq!(record["workId"], "W-e2e");
    assert_eq!(record["baseCommit"], base.as_str());
    assert_eq!(record["completedCommit"], completed.as_str());
    assert_eq!(record["tokens"]["input"], 11);

    harness.stop().await;
    assert_eq!(
        std::fs::read_dir(&home).expect("pristine home").count(),
        0,
        "the whole run neither needed nor wrote anything under HOME"
    );
}

/// A call in flight when the broker stops must name the stop in the MCP error message.
///
/// A dead daemon looks like this on the wire: the socket accepts the connection and then closes it
/// mid-request. The tool error has to say the broker stopped and how to bring it back, instead of
/// leaving an orchestrator with an unattributed transport failure.
#[tokio::test]
async fn a_call_in_flight_when_the_broker_stops_names_the_reason() {
    let tmp = short_tempdir().expect("short /tmp dir for the UDS path");
    let runtime = RuntimePaths::new(tmp.path().join("run"));
    runtime.ensure_dir().expect("runtime dir");
    let listener = tokio::net::UnixListener::bind(runtime.socket_path()).expect("bind");

    // One connection is accepted and closed without a response: the broker died under the call.
    let peer = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });

    let spawner = Arc::new(CountingSpawner::default());
    let launcher = BrokerLauncher::new(runtime)
        .with_spawner(Arc::clone(&spawner) as _)
        .with_startup_timeout(Duration::from_millis(200));
    let server = OrchestratorMcpServer::new(launcher, strict_config());
    let (server_io, client_io) = tokio::io::duplex(1 << 16);
    let server_task = tokio::spawn(async move {
        let _ = server.serve_transport(server_io).await;
    });
    let client = timeout(STEP, ().serve(client_io))
        .await
        .expect("MCP initialize must finish")
        .expect("MCP client handshake");

    let mut params = CallToolRequestParams::new("bee_broker_info".to_string());
    params.arguments = Some(Map::new());
    let error = timeout(STEP, client.call_tool(params))
        .await
        .expect("the tool call must not hang")
        .expect_err("a broker that vanished mid-call must fail the tool call");
    let message = match error {
        ServiceError::McpError(error) => error.message.to_string(),
        other => panic!("expected an MCP error, got a transport error {other}"),
    };
    assert!(
        message.contains("WorkBee broker stopped"),
        "the tool error must say the broker stopped: {message}"
    );
    assert!(
        message.contains("workbee broker start"),
        "the tool error must say how to bring it back: {message}"
    );
    assert_eq!(
        spawner.calls.load(Ordering::SeqCst),
        0,
        "an in-flight stop must not be reported by launching another daemon first"
    );

    client.cancel().await.expect("close MCP client");
    timeout(STEP, server_task)
        .await
        .expect("MCP server must stop after disconnect")
        .expect("MCP server task");
    let _ = timeout(STEP, peer).await;
}
