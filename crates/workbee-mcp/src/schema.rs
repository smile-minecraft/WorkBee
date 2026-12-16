//! Strict JSON Schema definitions for the fixed 4-tool Orchestrator MCP surface.
//!
//! Every tool input struct uses `#[serde(deny_unknown_fields)]` so privilege-escalation
//! fields (such as `allowInPlace`, `allowNetwork`, or config mutation keys) are rejected
//! deterministically at deserialization time.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use rmcp::model::{Tool, ToolAnnotations};
use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use workbee_broker::protocol::{DetailLevel, EffectiveLimits, SessionState, WaitMode};
use workbee_core::{PolicyProfile, Tags};

use crate::ORCHESTRATOR_TOOLS;

/// Deprecated execution-profile name accepted by `bee_spawn`.
///
/// Kept as a compatibility alias of `readOnly`: `scout` and `verifier` mean `readOnly: true`
/// and `editor` means `readOnly: false`. New callers should send `readOnly` instead.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProfileArg {
    /// Deprecated alias of `readOnly: true`.
    Scout,
    /// Deprecated alias of `readOnly: false`: edit files in an isolated git worktree (or in place
    /// in non-git directories and allowed feature branches) and publish PRs via `tools.publishPr`.
    #[default]
    Editor,
    /// Deprecated alias of `readOnly: true`.
    Verifier,
}

impl From<ProfileArg> for PolicyProfile {
    fn from(value: ProfileArg) -> Self {
        match value {
            ProfileArg::Scout => PolicyProfile::Scout,
            ProfileArg::Editor => PolicyProfile::Editor,
            ProfileArg::Verifier => PolicyProfile::Verifier,
        }
    }
}

impl From<PolicyProfile> for ProfileArg {
    fn from(value: PolicyProfile) -> Self {
        match value {
            PolicyProfile::Scout => ProfileArg::Scout,
            PolicyProfile::Editor => ProfileArg::Editor,
            PolicyProfile::Verifier => ProfileArg::Verifier,
        }
    }
}

/// Wait mode accepted by `bee_status`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WaitModeArg {
    /// Wait until every requested session has settled.
    #[default]
    All,
    /// Wait until at least one requested session has settled.
    Any,
}

impl From<WaitModeArg> for WaitMode {
    fn from(value: WaitModeArg) -> Self {
        match value {
            WaitModeArg::All => WaitMode::All,
            WaitModeArg::Any => WaitMode::Any,
        }
    }
}

/// Detail level accepted by `bee_status`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DetailArg {
    /// One summary line plus deterministic fields per bee.
    Compact,
    /// Everything: full summary, telemetry, prompt preview, dependency notes.
    #[default]
    Full,
}

impl From<DetailArg> for DetailLevel {
    fn from(value: DetailArg) -> Self {
        match value {
            DetailArg::Compact => DetailLevel::Compact,
            DetailArg::Full => DetailLevel::Full,
        }
    }
}

/// Input arguments for `bee_spawn`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BeeSpawnInput {
    /// Non-empty batch of subagent tasks to spawn asynchronously via the local broker.
    pub tasks: Vec<BeeSpawnTaskInput>,
    /// Optional label naming who dispatches this batch (for example `claude-code` or the
    /// orchestrator's thread name). Operators see it in `workbee status`; it grants nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
    /// When `true`, reject or roll back the entire batch if any single task fails validation or
    /// broker admission. Defaults to `false` so valid tasks still spawn while failed tasks report
    /// per-entry errors.
    #[serde(default)]
    pub atomic: bool,
}

/// Single subagent task entry inside `bee_spawn.tasks`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BeeSpawnTaskInput {
    /// Optional external project identifier forwarded to telemetry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Optional external work item identifier forwarded to telemetry and branch naming.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    /// Absolute path to the target repository or workspace directory.
    pub cwd: String,
    /// Deprecated alias of `readOnly`: `scout`/`verifier` mean read-only, `editor` means
    /// read-write. Naming both `readOnly` and `profile` with contradictory values is rejected
    /// as `invalid_request`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<ProfileArg>,
    /// Read-only switch. `true` runs the worker against a read-only workspace: no file mutation,
    /// no worktree, no `publishPr`, and only read-only and verification upstream MCP tools.
    /// `false` (the default) runs the full read, edit, verify, publish loop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    /// Glob allowlist restricting `editor` writes inside the workspace or worktree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope_paths: Vec<String>,
    /// Task objective handed to the subagent.
    pub prompt: String,
    /// Optional model identifier override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Explicit skill names injected into the dynamic tail (capped by `rules.max_explicit_skills`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    /// Optional acceptance criteria injected into the dynamic task prompt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acceptance: Vec<String>,
    /// Whether an `editor` session uses an isolated git worktree (defaults to isolated worktree on
    /// primary git checkouts, reusing linked feature worktrees, and in-place in non-git dirs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_worktree: Option<bool>,
    /// Whether an `editor` worktree is retained after completion for verification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_worktree: Option<bool>,
    /// Requested step budget, clamped to the profile ceiling in `config.toml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps: Option<u32>,
    /// Requested wall-clock timeout in seconds, clamped to `limits.default_timeout_secs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Requested context token budget, clamped to `limits.max_context_tokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_context_tokens: Option<usize>,
    /// Optional explicit git branch name for an `editor` worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_name: Option<String>,
    /// Opaque orchestration tags forwarded verbatim to telemetry and `bee_status`.
    ///
    /// `workId`/`projectId` tags are promoted into the first-class fields only when those are
    /// omitted; a conflicting first-class value always wins.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tags: Tags,
    /// Optional batch id grouping related tasks. Omit it and the broker generates one,
    /// returning it per spawned session so the whole batch can be braked with `bee_cancel`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    /// Whether an `editor` bee may commit, push, and open a PR through `tools.publishPr`.
    ///
    /// Defaults to `false` (overridable by `[permissions] mcp_allow_publish_pr_default`): a
    /// parallel swarm leaves one clean branch per bee for the orchestrator to integrate.
    /// Set `true` only when the bee should publish its own PR; the
    /// `[permissions] allow_publish_pr` ceiling in `config.toml` always wins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_publish_pr: Option<bool>,
    /// Optional JSON Schema the bee's final answer must satisfy.
    ///
    /// The broker validates the final summary turn against it, retries once on a mismatch, and
    /// reports the validated JSON as `structuredOutput` (or `structuredOutputError`). The schema
    /// must be a JSON object of at most 16 KiB and 32 levels deep; unknown keywords are
    /// annotations, and the documented keyword subset is enforced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
}

impl BeeSpawnTaskInput {
    /// Resolves the unified `readOnly` switch, folding the deprecated `profile` alias.
    ///
    /// A task that names neither defaults to read-write (`readOnly: false`), which is what the
    /// historical `profile: "editor"` default meant. Naming both with contradictory values is an
    /// error rather than a silent winner, so a caller can never widen a session by accident.
    pub fn resolved_read_only(&self) -> Result<bool, String> {
        let alias = self.profile.map(|profile| {
            let policy: PolicyProfile = profile.into();
            policy.is_read_only()
        });
        match (self.read_only, alias) {
            (Some(read_only), Some(alias)) if read_only != alias => Err(format!(
                "readOnly={read_only} contradicts profile=\"{}\"",
                match self.profile {
                    Some(ProfileArg::Scout) => "scout",
                    Some(ProfileArg::Verifier) => "verifier",
                    _ => "editor",
                }
            )),
            (Some(read_only), _) => Ok(read_only),
            (None, Some(alias)) => Ok(alias),
            (None, None) => Ok(false),
        }
    }
}

/// Non-blocking admission receipt returned per task by `bee_spawn`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BeeSpawnItem {
    /// Canonical `sess_<ULID>` identifier.
    pub session_id: String,
    /// Echoed external work identifier, when provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    /// Echoed external project identifier, when provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Echoed opaque orchestration tags, when provided.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tags: Tags,
    /// Batch the session was admitted under (generated when the task omitted one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    /// Isolated worktree path when created for an `editor` task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<PathBuf>,
    /// Git branch checked out inside the worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_name: Option<String>,
    /// Initial session state (`queued` or `running`).
    pub state: SessionState,
    /// Effective limits actually applied after clamping to `config.toml` ceilings.
    pub effective_limits: EffectiveLimits,
    /// Names of any fields clamped down to `config.toml` ceilings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clamped: Vec<String>,
}

/// Per-task failure entry returned in non-atomic `bee_spawn` batches when an individual task
/// failed validation or broker admission while sibling tasks succeeded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BeeSpawnFailure {
    /// Zero-based index of the failed task in `bee_spawn.tasks`.
    pub index: usize,
    /// Echoed external work identifier, when provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    /// Echoed external project identifier, when provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Human-readable reason the task was not spawned.
    pub error: String,
}

/// Single slot in a `bee_spawn` response array: either an admitted session receipt or a per-task
/// error (in non-atomic mode).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BeeSpawnResultItem {
    Admitted(Box<BeeSpawnItem>),
    Failed(BeeSpawnFailure),
}

/// Input arguments for `bee_status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BeeStatusInput {
    /// Session identifiers to query. May be omitted when `batchId` is given.
    #[serde(default)]
    pub session_ids: Vec<String>,
    /// Batch identifier whose retained sessions are all reported. Mutually exclusive with
    /// `sessionIds`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    /// `"compact"` (one summary line plus deterministic fields) or `"full"` (everything).
    /// Defaults to `"compact"` when querying a `batchId` and `"full"` for a `sessionIds` query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<DetailArg>,
    /// When `true`, wait until `waitMode` is satisfied or `waitTimeoutSecs` elapses.
    #[serde(default)]
    pub wait: bool,
    /// Wait condition: `"all"` (default) waits for all sessions; `"any"` returns on the first settled one.
    #[serde(default)]
    pub wait_mode: WaitModeArg,
    /// Optional wait timeout in seconds, clamped to `limits.default_timeout_secs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_timeout_secs: Option<u64>,
}

/// Input arguments for `bee_cancel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BeeCancelInput {
    /// Session identifiers to cancel immediately.
    #[serde(default)]
    pub session_ids: Vec<String>,
    /// Batch identifiers whose live sessions are all cancelled (whole-batch braking).
    #[serde(default)]
    pub batch_ids: Vec<String>,
    /// When `true`, synchronously remove the corresponding git worktrees.
    #[serde(default)]
    pub cleanup_worktrees: bool,
}

/// Input arguments for `bee_broker_info` (strictly empty, read-only).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BeeBrokerInfoInput {}

/// Builds the fixed 4-tool MCP descriptor list with deterministic JSON schemas.
pub fn orchestrator_tools() -> Vec<Tool> {
    let tools = vec![
        Tool::new(
            ORCHESTRATOR_TOOLS[0],
            "Spawn one or more WorkBee subagent sessions asynchronously via the local broker. \
             All task parameters are strictly clamped to or rejected against local config.toml ceilings. \
             Each task may carry an optional outputSchema; the bee's final answer is then validated \
             against it and reported as structuredOutput.",
            schema_object::<BeeSpawnInput>(),
        )
        .with_annotations(
            ToolAnnotations::new()
                .read_only(false)
                .destructive(false)
                .idempotent(false)
                .open_world(false),
        ),
        Tool::new(
            ORCHESTRATOR_TOOLS[1],
            "Inspect live status, steps, stopReason, stopDetail, worktreePath, branchName, summary, \
             changedFiles, presetRuns, structuredOutput, telemetrySummary, mergeConflicts, and broker \
             queue state for WorkBee sessions, with optional all/any blocking wait. Query by \
             sessionIds or by batchId (never both); detail defaults to compact for a batch query \
             and full for a sessionIds query.",
            schema_object::<BeeStatusInput>(),
        )
        .with_annotations(
            ToolAnnotations::new()
                .read_only(true)
                .destructive(false)
                .idempotent(true)
                .open_world(false),
        ),
        Tool::new(
            ORCHESTRATOR_TOOLS[2],
            "Immediately cancel running WorkBee sessions (LLM stream, QuickJS sandbox, and child process group) \
             and optionally remove their isolated git worktrees.",
            schema_object::<BeeCancelInput>(),
        )
        .with_annotations(
            ToolAnnotations::new()
                .read_only(false)
                .destructive(true)
                .idempotent(true)
                .open_world(false),
        ),
        Tool::new(
            ORCHESTRATOR_TOOLS[3],
            "Read-only snapshot of local broker I/O and Exec concurrency permits, active sessions, \
             host free RAM ratio, data_dir mount status, and allowed profiles/presets.",
            schema_object::<BeeBrokerInfoInput>(),
        )
        .with_annotations(
            ToolAnnotations::new()
                .read_only(true)
                .destructive(false)
                .idempotent(true)
                .open_world(false),
        ),
    ];

    debug_assert_eq!(tools.len(), ORCHESTRATOR_TOOLS.len());
    tools
}

fn schema_object<T: JsonSchema>() -> Arc<Map<String, Value>> {
    let root = schema_for!(T);
    let value = serde_json::to_value(root).unwrap_or_else(|_| Value::Object(Map::new()));
    let mut map = match value {
        Value::Object(obj) => obj,
        _ => Map::new(),
    };
    map.entry("type".to_string())
        .or_insert_with(|| Value::String("object".to_string()));
    map.entry("additionalProperties".to_string())
        .or_insert(Value::Bool(false));
    Arc::new(map)
}
