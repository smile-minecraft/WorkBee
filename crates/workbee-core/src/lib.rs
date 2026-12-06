//! Core types, configuration, external-drive mount safety, policy & path guard,
//! deterministic KV-cache frozen prefix, weak-model guardrails, spill protection,
//! and shared v1 telemetry/transcript contracts for WorkBee.

use serde::{Deserialize, Serialize};

pub mod branch;
pub mod budget;
pub mod config;
pub mod error;
pub mod guard;
pub mod llm_config;
pub mod mcp_config;
pub mod policy;
pub mod prompt;
pub mod spill;
pub mod storage;
pub mod tags;
pub mod telemetry;
pub mod transcript;

pub use branch::{
    BranchNameError, is_protected_branch, validate_branch_name, validate_branch_syntax,
};
pub use budget::{Budget, BudgetLimits, BudgetOverride, BudgetsConfig};
pub use config::{
    AcpConfig, CodeModeConfig, ENV_WORKBEE_CONFIG, ENV_WORKBEE_DATA_DIR, EnvOverrides,
    GuardrailsConfig, LimitsConfig, LoadedConfig, MissingDataDirPolicy, PermissionsConfig,
    PresetsConfig, RetentionConfig, RulesConfig, StorageConfig, TranscriptsMode, WorkbeeConfig,
    expand_tilde,
};
pub use error::CoreError;
pub use guard::{
    DEFAULT_LOOP_BREAKER_THRESHOLD, DEFAULT_NOOP_THRESHOLD, LoopBreaker, LoopBreakerDecision,
    NoOpDecision, NoOpGuard, error_fingerprint, normalize_error,
};
pub use llm_config::{
    ApiKeySource, BrokerSettings, DEFAULT_LLM_MODEL, ENV_WORKBEE_LLM_API_KEY,
    ENV_WORKBEE_LLM_BASE_URL, ENV_WORKBEE_LLM_MODEL, LlmConfig, LlmEndpointOverride, LlmPricing,
    LlmProfiles, ResolvedLlmEndpoint,
};
pub use mcp_config::{
    DEFAULT_MCP_CONNECT_TIMEOUT_SECS, MAX_MCP_CONNECT_TIMEOUT_SECS, MCP_BASE_ENV, McpConfig,
    McpServerConfig,
};
pub use policy::{
    McpToolKind, PolicyConfig, PolicyEngine, PresetAllowlist, SCOUT_PRESETS, SensitivePathPolicy,
    describe_presets, escape_glob_literal, is_sensitive_path, resolve_and_validate_path,
    resolve_and_validate_path_with_policy,
};
pub use prompt::{
    BYTES_PER_TOKEN, DEFAULT_SYSTEM_PROMPT, DynamicTaskPrompt, FrozenPrefix, LoadedRules,
    LoadedSkill, PrefixCheckResult, PrefixHashGuard, RulesSource, canonicalize_json,
    estimate_tokens, fixed_tool_schemas_json, format_blake3_hash, load_explicit_skills,
    load_project_rules, truncate_to_tokens,
};
pub use spill::{
    DEFAULT_PREVIEW_LINES, DEFAULT_SPILL_THRESHOLD_BYTES, SessionSpillGuard, SpillOutcome,
    SpillPreview,
};
pub use storage::{
    EPHEMERAL_FALLBACK_DIR, GcReport, MountChecker, StorageLayout, SystemMountChecker,
    extract_macos_volume_root, worktree_keep_marker,
};
pub use tags::{
    MAX_TAG_KEY_LEN, MAX_TAG_VALUE_LEN, MAX_TAGS, Tags, promote_tracking_ids, validate_tags,
};
pub use telemetry::{
    CacheMetrics, CodeModeMetrics, GuardrailMetrics, RunTelemetry, TelemetryAppendResult,
    TelemetryWriter, TokenMetrics, generate_run_id, generate_session_id, is_valid_blake3_hash,
    is_valid_run_id,
};
pub use transcript::{TranscriptEntry, TranscriptWriter, should_persist_transcript};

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
