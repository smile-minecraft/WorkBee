//! `rmcp` `ServerHandler` implementation for `workbee mcp`.

use std::sync::Arc;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::IntoTransport;
use rmcp::{ErrorData as McpError, ServerHandler, ServiceExt};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use workbee_broker::protocol::{CancelSessionParams, SpawnSessionParams};
use workbee_broker::{BrokerClient, BrokerLauncher};
use workbee_core::WorkbeeConfig;

use crate::ORCHESTRATOR_TOOLS;
use crate::ceiling::{
    validate_and_clamp_spawn_task, validate_and_clamp_status, validate_batch_bounds,
    validate_cancel, validate_spawn_batch,
};
use crate::error::McpServerError;
use crate::schema::{
    BeeBrokerInfoInput, BeeCancelInput, BeeSpawnFailure, BeeSpawnInput, BeeSpawnItem,
    BeeSpawnResultItem, BeeStatusInput, orchestrator_tools,
};

/// Thin Orchestrator MCP server forwarding strictly validated swarm calls to the local broker.
#[derive(Debug, Clone)]
pub struct OrchestratorMcpServer {
    launcher: Arc<BrokerLauncher>,
    config: Arc<WorkbeeConfig>,
    tools: Arc<Vec<Tool>>,
}

impl OrchestratorMcpServer {
    /// Creates a server configured from the current process environment (`WORKBEE_CONFIG`,
    /// `WORKBEE_DATA_DIR`, and `WORKBEE_RUNTIME_DIR`).
    pub fn from_env() -> Result<Self, McpServerError> {
        let loaded = WorkbeeConfig::load()?;
        let launcher = BrokerLauncher::from_env();
        Ok(Self::new(launcher, loaded.config))
    }

    /// Creates a server with an injected [`BrokerLauncher`] and [`WorkbeeConfig`].
    pub fn new(launcher: BrokerLauncher, config: WorkbeeConfig) -> Self {
        Self {
            launcher: Arc::new(launcher),
            config: Arc::new(config),
            tools: Arc::new(orchestrator_tools()),
        }
    }

    /// Returns the injected broker launcher.
    pub fn launcher(&self) -> &BrokerLauncher {
        &self.launcher
    }

    /// Returns the configuration ceilings enforced at the MCP boundary.
    pub fn config(&self) -> &WorkbeeConfig {
        &self.config
    }

    /// Serves this MCP server over standard input/output (`workbee mcp`).
    pub async fn serve_stdio(self) -> Result<(), McpServerError> {
        self.serve_transport(rmcp::transport::stdio()).await
    }

    /// Serves this MCP server over any `rmcp` transport (such as `tokio::io::duplex` in tests).
    pub async fn serve_transport<T, E, A>(self, transport: T) -> Result<(), McpServerError>
    where
        T: IntoTransport<RoleServer, E, A>,
        E: std::error::Error + Send + Sync + 'static,
    {
        let running = self
            .serve(transport)
            .await
            .map_err(|err| McpServerError::Transport(err.to_string()))?;
        running
            .waiting()
            .await
            .map_err(|err| McpServerError::Transport(err.to_string()))?;
        Ok(())
    }

    async fn connect_broker(&self) -> Result<BrokerClient, McpServerError> {
        self.launcher
            .connect_or_spawn()
            .await
            .map_err(McpServerError::from)
    }

    async fn handle_spawn(
        &self,
        input: BeeSpawnInput,
        client: Option<&rmcp::model::Implementation>,
    ) -> Result<CallToolResult, McpServerError> {
        let label = crate::ceiling::validate_caller_label(input.caller)?;
        let caller = workbee_broker::local_caller(
            workbee_broker::protocol::CallerKind::Mcp,
            client.map(|info| info.name.clone()),
            client.map(|info| info.version.clone()),
            label,
        );

        if input.atomic {
            let validated = validate_spawn_batch(input.tasks, &self.config)?;
            let mut broker = self.connect_broker().await?;
            let mut items: Vec<BeeSpawnItem> = Vec::with_capacity(validated.len());
            for entry in validated {
                let project_id = entry.spawn_task.project_id.clone();
                let tags = entry.spawn_task.tags.clone();
                let mut task = entry.spawn_task;
                task.caller = Some(caller.clone());
                let receipt = match broker.spawn_session(SpawnSessionParams { task }).await {
                    Ok(receipt) => receipt,
                    Err(err) => {
                        rollback_spawned(&mut broker, &items).await;
                        return Err(err.into());
                    }
                };
                items.push(BeeSpawnItem {
                    session_id: receipt.session_id,
                    work_id: receipt.work_id,
                    project_id,
                    tags,
                    batch_id: receipt.batch_id,
                    worktree_path: receipt.worktree_path,
                    branch_name: receipt.branch_name,
                    state: receipt.state,
                    effective_limits: receipt.effective_limits,
                    clamped: entry.clamped,
                });
            }
            return json_result(&items);
        }

        // Default non-atomic mode: validate each task independently so one invalid or
        // broker-rejected entry does not discard sibling tasks.
        validate_batch_bounds(input.tasks.len(), &self.config)?;
        let mut results: Vec<BeeSpawnResultItem> = Vec::with_capacity(input.tasks.len());
        let mut broker: Option<BrokerClient> = None;

        for (index, raw_task) in input.tasks.into_iter().enumerate() {
            let fallback_work_id = raw_task.work_id.clone();
            let fallback_project_id = raw_task.project_id.clone();
            let entry = match validate_and_clamp_spawn_task(raw_task, &self.config) {
                Ok(entry) => entry,
                Err(err) => {
                    results.push(BeeSpawnResultItem::Failed(BeeSpawnFailure {
                        index,
                        work_id: fallback_work_id,
                        project_id: fallback_project_id,
                        error: err.to_string(),
                    }));
                    continue;
                }
            };

            if broker.is_none() {
                broker = Some(self.connect_broker().await?);
            }
            let client = broker.as_mut().expect("broker connected");
            let project_id = entry.spawn_task.project_id.clone();
            let work_id = entry.spawn_task.work_id.clone();
            let tags = entry.spawn_task.tags.clone();
            let mut task = entry.spawn_task;
            task.caller = Some(caller.clone());
            match client.spawn_session(SpawnSessionParams { task }).await {
                Ok(receipt) => {
                    results.push(BeeSpawnResultItem::Admitted(Box::new(BeeSpawnItem {
                        session_id: receipt.session_id,
                        work_id: receipt.work_id,
                        project_id,
                        tags,
                        batch_id: receipt.batch_id,
                        worktree_path: receipt.worktree_path,
                        branch_name: receipt.branch_name,
                        state: receipt.state,
                        effective_limits: receipt.effective_limits,
                        clamped: entry.clamped,
                    })));
                }
                Err(err) => {
                    results.push(BeeSpawnResultItem::Failed(BeeSpawnFailure {
                        index,
                        work_id,
                        project_id,
                        error: err.to_string(),
                    }));
                }
            }
        }

        json_result(&results)
    }

    async fn handle_status(&self, input: BeeStatusInput) -> Result<CallToolResult, McpServerError> {
        let params = validate_and_clamp_status(input, &self.config)?;
        let client = self.connect_broker().await?;
        let status = client.get_status(params).await?;
        json_result(&status)
    }

    async fn handle_cancel(&self, input: BeeCancelInput) -> Result<CallToolResult, McpServerError> {
        let params = validate_cancel(input)?;
        let client = self.connect_broker().await?;
        let result = client.cancel_session(params).await?;
        json_result(&result)
    }

    async fn handle_broker_info(
        &self,
        _input: BeeBrokerInfoInput,
    ) -> Result<CallToolResult, McpServerError> {
        let client = self.connect_broker().await?;
        let info = client.broker_info().await?;
        json_result(&info)
    }
}

impl ServerHandler for OrchestratorMcpServer {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::default();
        info.server_info.name = "workbee-mcp".to_string();
        info.server_info.version = env!("CARGO_PKG_VERSION").to_string();
        info.capabilities = ServerCapabilities::builder().enable_tools().build();
        info.instructions = Some(
            "Thin WorkBee orchestrator exposing only 4 fixed swarm tools: \
             bee_spawn, bee_status, bee_cancel, and bee_broker_info. \
             All limits are enforced by local config.toml."
                .to_string(),
        );
        info
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult {
            tools: (*self.tools).clone(),
            ..ListToolsResult::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let tool_name = request.name.as_ref();
        let args = request.arguments.unwrap_or_default();

        let result = match tool_name {
            name if name == ORCHESTRATOR_TOOLS[0] => {
                let input: BeeSpawnInput = parse_args(tool_name, args)?;
                let peer = context.peer.peer_info();
                self.handle_spawn(input, peer.as_deref().map(|info| &info.client_info))
                    .await
            }
            name if name == ORCHESTRATOR_TOOLS[1] => {
                let input: BeeStatusInput = parse_args(tool_name, args)?;
                self.handle_status(input).await
            }
            name if name == ORCHESTRATOR_TOOLS[2] => {
                let input: BeeCancelInput = parse_args(tool_name, args)?;
                self.handle_cancel(input).await
            }
            name if name == ORCHESTRATOR_TOOLS[3] => {
                let input: BeeBrokerInfoInput = parse_args(tool_name, args)?;
                self.handle_broker_info(input).await
            }
            other => Err(McpServerError::UnknownTool(other.to_string())),
        };

        result.map(Into::into).map_err(McpError::from)
    }
}

fn parse_args<T: DeserializeOwned>(
    tool_name: &str,
    args: Map<String, Value>,
) -> Result<T, McpServerError> {
    serde_json::from_value(Value::Object(args)).map_err(|err| {
        McpServerError::InvalidInput(format!("invalid arguments for {tool_name}: {err}"))
    })
}

/// Cancels sessions admitted earlier in a batch that the broker later refused to finish.
async fn rollback_spawned(client: &mut BrokerClient, admitted: &[BeeSpawnItem]) {
    if admitted.is_empty() {
        return;
    }
    let params = CancelSessionParams {
        session_ids: admitted
            .iter()
            .map(|item| item.session_id.clone())
            .collect(),
        batch_ids: Vec::new(),
        cleanup_worktrees: true,
    };
    if let Err(err) = client.cancel_session(params).await {
        tracing::warn!(error = %err, "failed to roll back a partially admitted bee_spawn batch");
    }
}

fn json_result<T: serde::Serialize>(value: &T) -> Result<CallToolResult, McpServerError> {
    let serialized = serde_json::to_value(value)?;
    let text = serde_json::to_string(&serialized)?;
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    result.structured_content = Some(serialized);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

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
    use workbee_broker::protocol::{SessionOutcome, ShutdownParams};
    use workbee_broker::{
        BrokerBuilder, BrokerConfig, BrokerError, BrokerLauncher, RuntimePaths, SessionMeter,
        SessionRunner, SessionTask,
    };
    use workbee_core::{
        MissingDataDirPolicy, RetentionConfig, StopReason, StorageLayout, WorkbeeConfig,
    };

    use super::*;
    use crate::schema::BeeSpawnTaskInput;

    #[derive(Debug)]
    struct InstantRunner;

    impl SessionRunner for InstantRunner {
        async fn run(
            &self,
            _task: SessionTask,
            _meter: Arc<SessionMeter>,
        ) -> Result<SessionOutcome, BrokerError> {
            Ok(SessionOutcome {
                stop_reason: StopReason::Completed,
                steps: 1,
                summary: Some("ok".to_string()),
                telemetry_summary: None,
                pr_url: None,
                structured_output: None,
                structured_output_error: None,
                stop_detail: None,
            })
        }
    }

    fn task_input(cwd: &std::path::Path, prompt: &str) -> BeeSpawnTaskInput {
        BeeSpawnTaskInput {
            project_id: Some("proj".to_string()),
            work_id: Some("W-1".to_string()),
            cwd: cwd.display().to_string(),
            profile: None,
            read_only: None,
            scope_paths: Vec::new(),
            prompt: prompt.to_string(),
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
            allow_publish_pr: None,
            output_schema: None,
        }
    }

    #[tokio::test]
    async fn non_atomic_batch_spawns_valid_tasks_and_reports_failed_entries() {
        let tmp = short_tempdir().expect("tmp");
        let runtime = RuntimePaths::new(tmp.path().join("rt"));
        let data_dir = tmp.path().join("data");
        let layout = StorageLayout::resolve(
            data_dir,
            MissingDataDirPolicy::Fail,
            RetentionConfig::default(),
        )
        .expect("layout");
        layout.ensure_dirs().expect("dirs");

        let config = WorkbeeConfig::default();
        let mut broker_cfg = BrokerConfig::new(layout).with_workbee_config(&config);
        broker_cfg.runtime = runtime.clone();
        let broker = BrokerBuilder::new(broker_cfg)
            .runner(Arc::new(InstantRunner))
            .publish_confirmations(workbee_broker::agent::confirmations::shared())
            .build()
            .expect("broker");
        let handle = tokio::spawn(async move { broker.run().await });

        for _ in 0..50 {
            if runtime.socket_path().exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let server = OrchestratorMcpServer::new(BrokerLauncher::new(runtime.clone()), config);
        let work_dir = tmp.path().join("plain");
        std::fs::create_dir_all(&work_dir).expect("mkdir");

        let good = task_input(&work_dir, "do good work");
        let mut bad = task_input(&work_dir, "invalid max steps");
        bad.work_id = Some("W-bad".to_string());
        bad.max_steps = Some(0);

        let result = server
            .handle_spawn(
                BeeSpawnInput {
                    tasks: vec![good.clone(), bad.clone()],
                    caller: Some("test".to_string()),
                    atomic: false,
                },
                None,
            )
            .await
            .expect("non-atomic batch returns per-entry results");
        let structured = result.structured_content.expect("structured");
        let entries: Vec<BeeSpawnResultItem> =
            serde_json::from_value(structured).expect("parse entries");
        assert_eq!(entries.len(), 2);
        assert!(matches!(entries[0], BeeSpawnResultItem::Admitted(_)));
        match &entries[1] {
            BeeSpawnResultItem::Failed(failure) => {
                assert_eq!(failure.index, 1);
                assert_eq!(failure.work_id.as_deref(), Some("W-bad"));
                assert!(failure.error.contains("maxSteps"), "{}", failure.error);
            }
            other => panic!("expected failure entry, got {other:?}"),
        }

        let err = server
            .handle_spawn(
                BeeSpawnInput {
                    tasks: vec![good, bad],
                    caller: Some("test".to_string()),
                    atomic: true,
                },
                None,
            )
            .await
            .expect_err("atomic mode rejects the whole batch");
        assert!(err.to_string().contains("tasks[1]"), "{err}");

        if let Ok(client) = BrokerClient::connect(&runtime).await {
            let _ = client.shutdown(ShutdownParams { force: true }).await;
        }
        let _ = handle.await;
    }
}
