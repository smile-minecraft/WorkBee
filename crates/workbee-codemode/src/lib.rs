//! Embedded QuickJS-NG (`rquickjs`) Code Mode execution engine, pre-flight validation,
//! profile-filtered tool index, and downstream MCP bridge.

pub mod engine;
pub mod error;
pub mod host;
pub mod mcp;
pub mod metrics;
pub mod preflight;
pub mod registry;
pub mod sandbox;

pub use engine::{CodeModeEngine, ExecuteCodeOutput, ExecuteCodeRequest, ExecuteCodeResponse};
pub use error::{CodeModeError, PreflightRejection, PreflightRejectionKind};
pub use host::{
    ApplyPatchRequest, EditFileRequest, HostFuture, HostTools, ListFilesRequest, PublishPrRequest,
    ReadFileRequest, ReadSkillRequest, ReadSpillRequest, RunPresetRequest, SearchTextRequest,
};
pub use mcp::{
    DiscoveredMcpTool, McpBridge, McpServerStdioConfig, McpToolKindConfig, classify_mcp_tool,
    sanitize_js_ident,
};
pub use metrics::CodeModeMetricsCollector;
pub use preflight::run_preflight;
pub use registry::{
    BuiltinTool, SearchToolsRequest, SearchToolsResponse, SymbolStatus, ToolEntry, ToolNamespace,
    ToolRegistry, ToolSearchHit,
};
pub use sandbox::SandboxConfig;

/// Hard memory cap per `execute_code` sandbox context (16 MiB).
pub const SANDBOX_MEMORY_LIMIT_BYTES: usize = 16 * 1024 * 1024;

/// Hard script size limit accepted by pre-flight validation (16 KiB).
pub const MAX_SCRIPT_BYTES: usize = 16 * 1024;

/// Maximum host tool/MCP calls allowed within a single `execute_code` invocation.
pub const MAX_HOST_CALLS: usize = 12;

/// Maximum execution time per `execute_code` invocation in seconds.
pub const SANDBOX_TIMEOUT_SECS: u64 = 10;

/// Maximum number of concise TypeScript signatures returned by `search_tools`.
pub const MAX_SEARCH_RESULTS: usize = 8;

/// Canonical meta-tool name for tool discovery.
pub const TOOL_NAME_SEARCH_TOOLS: &str = "search_tools";

/// Canonical meta-tool name for sandboxed JavaScript execution.
pub const TOOL_NAME_EXECUTE_CODE: &str = "execute_code";
