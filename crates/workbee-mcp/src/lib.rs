//! Thin Orchestrator MCP server exposing only the 4 fixed swarm orchestration tools.

/// Fixed set of MCP tools exposed by `workbee mcp`.
/// Configuration mutation tools are intentionally forbidden.
pub const ORCHESTRATOR_TOOLS: [&str; 4] =
    ["bee_spawn", "bee_status", "bee_cancel", "bee_broker_info"];
