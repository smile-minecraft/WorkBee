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
use workbee_broker::protocol::SpawnSessionParams;
use workbee_broker::{BrokerClient, BrokerLauncher};
use workbee_core::WorkbeeConfig;

use crate::ORCHESTRATOR_TOOLS;
use crate::ceiling::{
    ValidatedSpawnTask, validate_and_clamp_spawn_task, validate_and_clamp_status, validate_cancel,
};
use crate::error::McpServerError;
use crate::schema::{
    BeeBrokerInfoInput, BeeCancelInput, BeeSpawnInput, BeeSpawnItem, BeeStatusInput,
    orchestrator_tools,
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

    async fn handle_spawn(&self, input: BeeSpawnInput) -> Result<CallToolResult, McpServerError> {
        if input.tasks.is_empty() {
            return Err(McpServerError::InvalidInput(
                "tasks must contain at least one task".to_string(),
            ));
        }

        // Validate and clamp the entire batch before touching the broker so an invalid entry
        // never leaves partially spawned orphan sessions.
        let mut validated: Vec<ValidatedSpawnTask> = Vec::with_capacity(input.tasks.len());
        for (index, task) in input.tasks.into_iter().enumerate() {
            let checked = validate_and_clamp_spawn_task(task, &self.config).map_err(|err| {
                match err {
                    McpServerError::CeilingViolation(msg) => {
                        McpServerError::CeilingViolation(format!("tasks[{index}]: {msg}"))
                    }
                    McpServerError::InvalidInput(msg) => {
                        McpServerError::InvalidInput(format!("tasks[{index}]: {msg}"))
                    }
                    other => other,
                }
            })?;
            validated.push(checked);
        }

        let mut client = self.connect_broker().await?;
        let mut items = Vec::with_capacity(validated.len());
        for entry in validated {
            let receipt = client
                .spawn_session(SpawnSessionParams {
                    task: entry.spawn_task,
                })
                .await?;
            items.push(BeeSpawnItem {
                session_id: receipt.session_id,
                work_id: receipt.work_id,
                worktree_path: receipt.worktree_path,
                branch_name: receipt.branch_name,
                state: receipt.state,
                effective_limits: receipt.effective_limits,
                clamped: entry.clamped,
            });
        }

        let json_text = serde_json::to_string(&items)?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json_text)]))
    }

    async fn handle_status(&self, input: BeeStatusInput) -> Result<CallToolResult, McpServerError> {
        let params = validate_and_clamp_status(input, &self.config)?;
        let mut client = self.connect_broker().await?;
        let status = client.get_status(params).await?;
        json_object_result(&status)
    }

    async fn handle_cancel(&self, input: BeeCancelInput) -> Result<CallToolResult, McpServerError> {
        let params = validate_cancel(input)?;
        let mut client = self.connect_broker().await?;
        let result = client.cancel_session(params).await?;
        json_object_result(&result)
    }

    async fn handle_broker_info(
        &self,
        _input: BeeBrokerInfoInput,
    ) -> Result<CallToolResult, McpServerError> {
        let mut client = self.connect_broker().await?;
        let info = client.broker_info().await?;
        json_object_result(&info)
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
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let tool_name = request.name.as_ref();
        let args = request.arguments.unwrap_or_default();

        let result = match tool_name {
            name if name == ORCHESTRATOR_TOOLS[0] => {
                let input: BeeSpawnInput = parse_args(tool_name, args)?;
                self.handle_spawn(input).await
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

fn json_object_result<T: serde::Serialize>(value: &T) -> Result<CallToolResult, McpServerError> {
    let serialized = serde_json::to_value(value)?;
    let text = serde_json::to_string(&serialized)?;
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    result.structured_content = Some(serialized);
    Ok(result)
}
