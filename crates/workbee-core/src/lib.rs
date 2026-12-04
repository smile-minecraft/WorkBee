//! Core types, policy profiles, configuration, storage governance, and shared v1 schemas.

use serde::{Deserialize, Serialize};

/// Shared telemetry and transcript schema version aligned with SmileWork v0.5.
pub const SCHEMA_VERSION: u32 = 1;

/// Execution permission profile. Defaults to fail-closed `Scout`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyProfile {
    #[default]
    Scout,
    Editor,
    Verifier,
}

/// Canonical session termination reasons shared with SmileWork v0.5.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    Completed,
    MaxSteps,
    Timeout,
    LoopBreaker,
    Cancelled,
    PolicyDenied,
    Failed,
}

/// Canonical transcript entry roles shared with SmileWork v0.5.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptRole {
    System,
    User,
    Assistant,
    Tool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_profile_defaults_to_fail_closed_scout() {
        assert_eq!(PolicyProfile::default(), PolicyProfile::Scout);
    }

    #[test]
    fn stop_reason_serializes_to_canonical_values() {
        let cases = [
            (StopReason::Completed, "\"completed\""),
            (StopReason::MaxSteps, "\"max_steps\""),
            (StopReason::Timeout, "\"timeout\""),
            (StopReason::LoopBreaker, "\"loop_breaker\""),
            (StopReason::Cancelled, "\"cancelled\""),
            (StopReason::PolicyDenied, "\"policy_denied\""),
            (StopReason::Failed, "\"failed\""),
        ];

        for (reason, expected) in cases {
            let serialized = serde_json::to_string(&reason).expect("serialize stop reason");
            assert_eq!(serialized, expected);
        }
    }
}
