//! Embedded QuickJS Code Mode limits, pre-flight rejection, and host-call cap test suite.

#[test]
fn codemode_hard_limits_match_spec() {
    assert_eq!(
        workbee_codemode::SANDBOX_MEMORY_LIMIT_BYTES,
        16 * 1024 * 1024
    );
    assert_eq!(workbee_codemode::MAX_SCRIPT_BYTES, 16 * 1024);
    assert_eq!(workbee_codemode::MAX_HOST_CALLS, 12);
    assert_eq!(workbee_codemode::SANDBOX_TIMEOUT_SECS, 10);
}
