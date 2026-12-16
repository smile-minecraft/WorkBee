//! Core types, configuration, external-drive mount safety, policy & path guard,
//! deterministic KV-cache frozen prefix, weak-model guardrails, spill protection,
//! and shared v1 telemetry/transcript contracts for WorkBee.

use serde::{Deserialize, Serialize};

pub mod branch;
pub mod budget;
pub mod config;
pub mod error;
pub mod fan_in;
pub mod guard;
pub mod llm_config;
pub mod managed;
pub mod managed_mcp;
pub mod mcp_config;
pub mod platform;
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
pub use config::{ACP_IMAGE_MIME_TYPES, image_placeholder, image_summary, is_allowed_image_mime};
pub use config::{
    AcpConfig, CodeModeConfig, CompactionConfig, CompactionMode, DepPrewarmFallback,
    ENV_WORKBEE_CONFIG, ENV_WORKBEE_DATA_DIR, ENV_WORKBEE_MAX_CONTEXT_TOKENS, EnvOverrides,
    GuardrailsConfig, LimitsConfig, LoadedConfig, MissingDataDirPolicy, PermissionsConfig,
    PresetsConfig, RetentionConfig, RulesConfig, StorageConfig, TranscriptsMode, WorkbeeConfig,
    WorktreeConfig, expand_tilde,
};
pub use error::CoreError;
pub use fan_in::{
    MAX_OUTPUT_SCHEMA_BYTES, MAX_OUTPUT_SCHEMA_DEPTH, MAX_STRUCTURED_FALLBACK_CHARS,
    MAX_STRUCTURED_OUTPUT_BYTES, MIN_GIT_MERGE_TREE_VERSION, extract_json_candidate,
    git_supports_merge_tree, parse_git_version, parse_structured_output, validate_json,
    validate_output_schema,
};
pub use guard::{
    DEFAULT_LOOP_BREAKER_THRESHOLD, DEFAULT_NOOP_THRESHOLD, LoopBreaker, LoopBreakerDecision,
    NoOpDecision, NoOpGuard, error_fingerprint, normalize_error,
};
pub use llm_config::{
    ApiKeySource, BrokerSettings, DEFAULT_LLM_MODEL, ENV_WORKBEE_LLM_API_KEY,
    ENV_WORKBEE_LLM_BASE_URL, ENV_WORKBEE_LLM_MODEL, LlmConfig, LlmEndpointOverride, LlmPricing,
    LlmProfiles, PlaintextApiKey, ResolvedLlmEndpoint, is_loopback_base_url,
};
pub use managed_mcp::{MANAGED_MCP_FILE, ManagedMcpReport, import_managed_mcp};
pub use mcp_config::{
    DEFAULT_MCP_CONNECT_TIMEOUT_SECS, MAX_MCP_CONNECT_TIMEOUT_SECS, MCP_BASE_ENV, McpConfig,
    McpPolicyConfig, McpServerConfig, is_valid_http_header, is_valid_server_name, mask_mcp_secrets,
    url_secret_values,
};
pub use platform::{WslKind, classify_wsl, windows_drive_mount};
pub use policy::{
    McpToolKind, NetworkAccess, PolicyConfig, PolicyEngine, PresetAllowlist, SCOUT_PRESETS,
    SensitivePathPolicy, describe_presets, escape_glob_literal, is_mutating_preset,
    is_sensitive_path, resolve_and_validate_path, resolve_and_validate_path_with_policy,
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
    ATTACHMENTS_DIR_NAME, EPHEMERAL_FALLBACK_DIR, GcReport, MountChecker, StorageLayout,
    SystemMountChecker, extract_macos_volume_root, worktree_keep_marker,
};
pub use tags::{
    MAX_TAG_KEY_LEN, MAX_TAG_VALUE_LEN, MAX_TAGS, Tags, promote_tracking_ids, validate_tags,
};
pub use telemetry::{
    CacheMetrics, CodeModeMetrics, GuardrailMetrics, RunTelemetry, TelemetryAppendResult,
    TelemetryWriter, TokenMetrics, generate_batch_id, generate_run_id, generate_session_id,
    is_valid_blake3_hash, is_valid_run_id, validate_batch_id,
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
    /// No progress at all (stream chunk, tool call, or child output) for the configured
    /// `[limits].stall_timeout_secs`; the blocking I/O was cancelled by the stall watchdog.
    Stalled,
    LoopBreaker,
    Cancelled,
    PolicyDenied,
    /// The context window could not be freed: consecutive compactions reclaimed less than
    /// `[compaction].min_reclaim_ratio`, or a non-zero `max_compactions` was reached while the
    /// context stayed over the compaction trigger. The session wraps up gracefully instead of
    /// letting the provider reject the next request with HTTP 400.
    ContextExhausted,
    Failed,
}

/// Step ceiling of one session: either a hard bound or no bound at all.
///
/// The wire representation stays a plain `u32` where `0` means unlimited, so telemetry, ACP
/// telemetry and the broker IPC keep their existing shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StepLimit {
    /// No step ceiling; the session runs until it finishes, stalls, or hits the wall clock.
    Unlimited,
    /// At most this many steps before the loop requests a summary.
    Bounded(u32),
}

impl StepLimit {
    /// Interprets the canonical `u32` form (`0` = unlimited).
    pub const fn from_raw(raw: u32) -> Self {
        if raw == 0 {
            StepLimit::Unlimited
        } else {
            StepLimit::Bounded(raw)
        }
    }

    /// Canonical `u32` form (`0` = unlimited).
    pub const fn as_raw(self) -> u32 {
        match self {
            StepLimit::Unlimited => 0,
            StepLimit::Bounded(bound) => bound,
        }
    }

    /// `true` when `steps` has reached a hard bound.
    pub const fn reached(self, steps: u32) -> bool {
        match self {
            StepLimit::Unlimited => false,
            StepLimit::Bounded(bound) => steps >= bound,
        }
    }

    /// Steps left before the bound, or `None` when the limit is unlimited.
    pub const fn remaining(self, steps: u32) -> Option<u32> {
        match self {
            StepLimit::Unlimited => None,
            StepLimit::Bounded(bound) => Some(bound.saturating_sub(steps)),
        }
    }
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
            (StopReason::Stalled, "\"stalled\""),
            (StopReason::LoopBreaker, "\"loop_breaker\""),
            (StopReason::Cancelled, "\"cancelled\""),
            (StopReason::PolicyDenied, "\"policy_denied\""),
            (StopReason::ContextExhausted, "\"context_exhausted\""),
            (StopReason::Failed, "\"failed\""),
        ];

        for (reason, expected) in cases {
            let serialized = serde_json::to_string(&reason).expect("serialize stop reason");
            assert_eq!(serialized, expected);
        }
    }

    #[test]
    fn step_limits_round_trip_through_the_canonical_u32_form() {
        assert_eq!(StepLimit::from_raw(0), StepLimit::Unlimited);
        assert_eq!(StepLimit::from_raw(96), StepLimit::Bounded(96));
        assert_eq!(StepLimit::Unlimited.as_raw(), 0);
        assert_eq!(StepLimit::Bounded(128).as_raw(), 128);

        assert!(!StepLimit::Unlimited.reached(u32::MAX));
        assert_eq!(StepLimit::Unlimited.remaining(7), None);
        assert!(!StepLimit::Bounded(4).reached(3));
        assert!(StepLimit::Bounded(4).reached(4));
        assert!(StepLimit::Bounded(4).reached(9));
        assert_eq!(StepLimit::Bounded(4).remaining(3), Some(1));
        assert_eq!(StepLimit::Bounded(4).remaining(9), Some(0));
    }
}
