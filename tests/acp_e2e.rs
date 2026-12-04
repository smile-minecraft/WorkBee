//! End-to-end ACP v1 integration test suite.

#[test]
fn acp_agent_identity_matches_spec() {
    assert_eq!(workbee_acp::AGENT_NAME, "workbee");
    assert!(!workbee_acp::AGENT_VERSION.is_empty());
}
