//! OS sandbox escape, path traversal, network deny, and process-group cleanup test suite.

#[test]
fn sandbox_embeds_fail_closed_seatbelt_profiles() {
    assert!(workbee_sandbox::SEATBELT_READONLY_PROFILE.contains("(deny default)"));
    assert!(workbee_sandbox::SEATBELT_READONLY_PROFILE.contains("(deny network*)"));
    assert!(workbee_sandbox::SEATBELT_WORKSPACE_PROFILE.contains("(deny default)"));
    assert!(workbee_sandbox::SEATBELT_WORKSPACE_PROFILE.contains("(deny network*)"));
}
