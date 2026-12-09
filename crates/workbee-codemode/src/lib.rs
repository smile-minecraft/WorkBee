//! Embedded QuickJS-NG (`rquickjs`) Code Mode execution engine, pre-flight validation,
//! profile-filtered tool index, and downstream MCP bridge.

pub mod action_observer;
pub mod engine;
pub mod error;
pub mod host;
pub mod mcp;
pub mod metrics;
pub mod preflight;
pub mod registry;
pub mod sandbox;

pub use action_observer::{
    MAX_OBSERVED_ACTIONS, SandboxActionEvent, SandboxActionKind, SandboxActionObserver,
    SandboxActionPhase, action_events,
};
pub use engine::{CodeModeEngine, ExecuteCodeOutput, ExecuteCodeRequest, ExecuteCodeResponse};
pub use error::{CodeModeError, PreflightRejection, PreflightRejectionKind};
pub use host::{
    ApplyPatchRequest, DeleteFileRequest, DiagnosticsRequest, EditFileRequest, GitDiffRequest,
    GitLogRequest, GitRestoreRequest, GitShowRequest, HostFuture, HostTools, ListFilesRequest,
    MoveFileRequest, PublishPrRequest, ReadFileRequest, ReadSkillRequest, ReadSpillRequest,
    RunPresetRequest, SearchTextRequest, WriteFileRequest, validate_git_commit_rev,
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

/// Default memory cap per `execute_code` sandbox context (64 MiB; configurable via `[code_mode]`).
pub const SANDBOX_MEMORY_LIMIT_BYTES: usize = 64 * 1024 * 1024;

/// Default script size limit accepted by pre-flight validation (64 KiB; configurable via `[code_mode]`).
pub const MAX_SCRIPT_BYTES: usize = 64 * 1024;

/// Default maximum host tool/MCP calls allowed within a single `execute_code` invocation.
pub const MAX_HOST_CALLS: usize = 64;

/// Default maximum execution time per `execute_code` invocation in seconds.
pub const SANDBOX_TIMEOUT_SECS: u64 = 60;

/// Default maximum number of concise TypeScript signatures returned by `search_tools`.
pub const MAX_SEARCH_RESULTS: usize = 16;

/// Canonical meta-tool name for tool discovery.
pub const TOOL_NAME_SEARCH_TOOLS: &str = "search_tools";

/// Canonical meta-tool name for sandboxed JavaScript execution.
pub const TOOL_NAME_EXECUTE_CODE: &str = "execute_code";
