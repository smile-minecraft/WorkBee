//! OS-level sandboxing and process-group lifecycle management for WorkBee.

/// Embedded macOS Seatbelt read-only profile template.
pub const SEATBELT_READONLY_PROFILE: &str = include_str!("../../../profiles/seatbelt-readonly.sb");

/// Embedded macOS Seatbelt workspace-writable profile template.
pub const SEATBELT_WORKSPACE_PROFILE: &str =
    include_str!("../../../profiles/seatbelt-workspace.sb");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_seatbelt_profiles_are_non_empty_and_deny_network() {
        assert!(SEATBELT_READONLY_PROFILE.contains("(deny default)"));
        assert!(SEATBELT_READONLY_PROFILE.contains("(deny network*)"));
        assert!(SEATBELT_WORKSPACE_PROFILE.contains("(deny default)"));
        assert!(SEATBELT_WORKSPACE_PROFILE.contains("(deny network*)"));
        assert!(SEATBELT_WORKSPACE_PROFILE.contains("(param \"WORKSPACE\")"));
    }
}
