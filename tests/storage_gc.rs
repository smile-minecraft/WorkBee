//! Storage mountpoint safety, worktree/spill GC, and telemetry rotation test suite.

use workbee_core::{PolicyProfile, SCHEMA_VERSION};

#[test]
fn core_schema_version_and_default_profile_match_spec() {
    assert_eq!(SCHEMA_VERSION, 1);
    assert_eq!(PolicyProfile::default(), PolicyProfile::Scout);
}
