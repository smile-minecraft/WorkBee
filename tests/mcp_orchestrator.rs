//! Orchestrator MCP (`workbee mcp`) integration test suite.

#[test]
fn mcp_exposes_only_fixed_four_orchestrator_tools() {
    assert_eq!(
        workbee_mcp::ORCHESTRATOR_TOOLS,
        ["bee_spawn", "bee_status", "bee_cancel", "bee_broker_info"]
    );
}
