//! Configuration loading and `data_dir` precedence resolution.
//!
//! All fields have deterministic defaults aligned with `.project-doc/workbee-v1-spec.md` §8.1.
//! Missing config files fall back cleanly to defaults.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::PolicyProfile;
use crate::StepLimit;
use crate::budget::BudgetsConfig;
use crate::error::CoreError;
use crate::llm_config::{
    BrokerSettings, ENV_WORKBEE_LLM_BASE_URL, ENV_WORKBEE_LLM_MODEL, LlmConfig,
};
use crate::managed_mcp::ManagedMcpReport;
use crate::mcp_config::McpConfig;
use crate::storage::StorageLayout;

/// Environment variable overriding `storage.data_dir`.
pub const ENV_WORKBEE_DATA_DIR: &str = "WORKBEE_DATA_DIR";

/// Environment variable overriding the default config file path (`~/.config/workbee/config.toml`).
pub const ENV_WORKBEE_CONFIG: &str = "WORKBEE_CONFIG";

/// Environment variable overriding `[limits] max_context_tokens`.
pub const ENV_WORKBEE_MAX_CONTEXT_TOKENS: &str = "WORKBEE_MAX_CONTEXT_TOKENS";

/// Environment variable overriding `[acp] confirm_publish_pr`.
pub const ENV_WORKBEE_CONFIRM_PUBLISH_PR: &str = "WORKBEE_CONFIRM_PUBLISH_PR";

/// MIME types accepted for inline ACP image input.
pub const ACP_IMAGE_MIME_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];

/// Returns whether `mime` is an accepted inline image MIME type.
///
/// MIME comparisons are case-insensitive, but the value is otherwise used exactly as supplied
/// after trimming so it can be mirrored into provider payloads and file extensions.
pub fn is_allowed_image_mime(mime: &str) -> bool {
    ACP_IMAGE_MIME_TYPES
        .iter()
        .any(|allowed| mime.eq_ignore_ascii_case(allowed))
}

/// Returns the safe textual summary used wherever image bytes must not be written.
pub fn image_summary(mime: &str, bytes: usize, sha256: &str) -> String {
    let prefix: String = sha256.chars().take(12).collect();
    format!("[image: {mime}, {bytes} bytes, sha256:{prefix}]")
}

/// Returns the text placeholder used when an image block is rejected.
pub fn image_placeholder(reason: &str) -> String {
    format!("[image omitted: {reason}]")
}

/// Behavior when a macOS `/Volumes/<Vol>/...` data directory is not mounted.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissingDataDirPolicy {
    /// Fail immediately without creating any directory under `/Volumes/`.
    #[default]
    Fail,
    /// Fall back to `/tmp/workbee-ephemeral/` without creating any directory under `/Volumes/`.
    FallbackTmp,
}

/// Persistence mode for per-session transcripts (`<data_dir>/transcripts/<sessionId>.jsonl`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptsMode {
    /// Persist transcripts only when `stopReason != "completed"`.
    #[default]
    FailuresOnly,
    /// Persist transcripts for every session.
    All,
    /// Disable transcript persistence completely.
    Off,
}

/// Top-level WorkBee configuration (`~/.config/workbee/config.toml`).
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorkbeeConfig {
    pub limits: LimitsConfig,
    pub budgets: BudgetsConfig,
    pub rules: RulesConfig,
    pub storage: StorageConfig,
    pub presets: PresetsConfig,
    pub permissions: PermissionsConfig,
    pub code_mode: CodeModeConfig,
    pub guardrails: GuardrailsConfig,
    pub compaction: CompactionConfig,
    pub acp: AcpConfig,
    pub worktree: WorktreeConfig,
    pub mcp: McpConfig,
    pub llm: LlmConfig,
    pub broker: BrokerSettings,
}

/// Resource and execution ceilings (`[limits]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LimitsConfig {
    pub max_io_concurrency: usize,
    pub max_exec_concurrency: usize,
    pub min_free_ram_ratio: f64,
    /// Step ceiling shared by every worker. `0` (or `"unlimited"`) removes the ceiling and the
    /// session then runs until it finishes, stalls, or hits the wall-clock timeout.
    #[serde(deserialize_with = "deserialize_max_steps")]
    pub default_max_steps: u32,
    /// Deprecated step ceiling for read-only workers. When set it overrides
    /// `default_max_steps` for `readOnly = true` sessions; when unset every worker shares
    /// `default_max_steps`.
    #[serde(deserialize_with = "deserialize_max_steps_option")]
    pub scout_max_steps: Option<u32>,
    pub default_timeout_secs: u64,
    /// Wall-clock ceiling for one `tools.runPreset` command. A run is also cut off by the
    /// session's remaining time, whichever comes first.
    pub preset_timeout_secs: u64,
    /// Longest stretch without any progress (LLM stream chunk, tool call, child output) before
    /// the stall watchdog cancels the blocking I/O and closes the session with
    /// [`crate::StopReason::Stalled`]. `0` disables the watchdog.
    pub stall_timeout_secs: u64,
    /// Seconds reserved at the end of `default_timeout_secs` for one final summary turn instead
    /// of a hard cancel.
    pub timeout_wrapup_reserve_secs: u64,
    pub max_context_tokens: usize,
    /// Tokens (input + output) per UTC day above which new sessions are refused; `None` is
    /// unlimited. Checked at admission, charging each running session (and the new one) today's
    /// average per finished session; running sessions are never stopped, so the first wave of a day
    /// can overshoot by what it spends.
    pub daily_token_budget: Option<u64>,
    /// Optional USD ceiling for one session. Per-turn cost is accounted in real time; when the
    /// session crosses the ceiling it wraps up like a wall-clock timeout and is cancelled after a
    /// grace period. `None` is unlimited.
    pub session_usd_budget: Option<f64>,
    /// Optional USD ceiling for one batch (every session spawned under the same batch id).
    pub batch_usd_budget: Option<f64>,
    /// Optional USD ceiling for the UTC day; admission also refuses new sessions once the day's
    /// live total crosses it. `None` is unlimited.
    pub daily_usd_budget: Option<f64>,
    /// Ceiling of one AIMD endpoint bucket's concurrency window; `0` follows
    /// `max_io_concurrency`. The window starts at [`Self::aimd_initial_concurrency`] and is
    /// halved on rate limits, never below one.
    pub aimd_max_concurrency: usize,
    /// Window a bucket starts with; `0` starts at the bucket ceiling.
    pub aimd_initial_concurrency: usize,
    /// Cooldown after a rate-limit response without `Retry-After`.
    pub aimd_cooldown_ms: u64,
    /// Maximum random spread added to a bucket cooldown.
    pub aimd_jitter_ms: u64,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            max_io_concurrency: 32,
            max_exec_concurrency: 8,
            min_free_ram_ratio: 0.20,
            default_max_steps: 128,
            scout_max_steps: None,
            default_timeout_secs: 600,
            preset_timeout_secs: 300,
            stall_timeout_secs: 1_800,
            timeout_wrapup_reserve_secs: 30,
            max_context_tokens: 128_000,
            daily_token_budget: None,
            session_usd_budget: None,
            batch_usd_budget: None,
            daily_usd_budget: None,
            aimd_max_concurrency: 0,
            aimd_initial_concurrency: 0,
            aimd_cooldown_ms: 2_000,
            aimd_jitter_ms: 250,
        }
    }
}

/// Reads a step ceiling written either as an integer or as the string `"unlimited"`.
///
/// `0` and `"unlimited"` (case-insensitive) both mean "no step ceiling"; every other positive
/// integer is a hard bound. Anything else is a configuration error.
fn deserialize_max_steps<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(deserialize_max_steps_option(deserializer)?.unwrap_or(0))
}

/// Same as [`deserialize_max_steps`], for an optional `[budgets.<name>].max_steps` override.
pub(crate) fn deserialize_max_steps_option<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Number(f64),
        Text(String),
    }

    match Option::<Raw>::deserialize(deserializer)? {
        None => Ok(None),
        Some(Raw::Number(value)) => {
            if value.is_finite() && value >= 0.0 && value.fract() == 0.0 && value <= u32::MAX as f64
            {
                Ok(Some(value as u32))
            } else {
                Err(D::Error::custom(
                    "expected a non-negative integer step ceiling or \"unlimited\"",
                ))
            }
        }
        Some(Raw::Text(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "unlimited" | "unbounded" | "none" => Ok(Some(0)),
            other => other.parse::<u32>().map(Some).map_err(|_| {
                D::Error::custom(format!(
                    "expected a non-negative integer step ceiling or \"unlimited\", got '{text}'"
                ))
            }),
        },
    }
}

impl LimitsConfig {
    /// Returns the configured maximum step ceiling for the given [`PolicyProfile`]; `0` means no
    /// ceiling.
    ///
    /// Every worker shares `default_max_steps`; the deprecated `scout_max_steps` still overrides
    /// it for a read-only worker when it is set.
    pub fn max_steps_for(&self, profile: PolicyProfile) -> u32 {
        if profile.is_read_only() {
            self.scout_max_steps.unwrap_or(self.default_max_steps)
        } else {
            self.default_max_steps
        }
    }

    /// Returns the configured step ceiling for `profile` as a [`StepLimit`].
    pub fn step_limit_for(&self, profile: PolicyProfile) -> StepLimit {
        StepLimit::from_raw(self.max_steps_for(profile))
    }

    /// Clamps a requested `max_steps` against the ceiling for `profile`.
    ///
    /// `0` is the unlimited marker on both sides: an unlimited ceiling keeps whatever the caller
    /// asked for, and an "unlimited" request against a finite ceiling is capped at that ceiling
    /// (the ceiling never widens because a client asked for more).
    pub fn clamp_max_steps(&self, profile: PolicyProfile, requested: Option<u32>) -> u32 {
        let ceiling = self.max_steps_for(profile);
        match (ceiling, requested) {
            (0, None) => 0,
            (0, Some(value)) => value,
            (ceiling, None) => ceiling,
            (ceiling, Some(0)) => ceiling,
            (ceiling, Some(value)) => value.min(ceiling),
        }
    }

    /// Clamps a requested `timeout_secs` against `default_timeout_secs`.
    pub fn clamp_timeout_secs(&self, requested: Option<u64>) -> u64 {
        match requested {
            Some(val) if val > 0 => val.min(self.default_timeout_secs),
            _ => self.default_timeout_secs,
        }
    }

    /// Clamps a requested `max_context_tokens` against `max_context_tokens`.
    pub fn clamp_context_tokens(&self, requested: Option<usize>) -> usize {
        match requested {
            Some(val) if val > 0 => val.min(self.max_context_tokens),
            _ => self.max_context_tokens,
        }
    }
}

/// Project rules and explicit skill loading settings (`[rules]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RulesConfig {
    pub rules_file: PathBuf,
    pub rules_max_tokens: usize,
    pub fallback_agents_md: bool,
    pub skill_dirs: Vec<PathBuf>,
    pub max_explicit_skills: usize,
    /// Optional additional instructions appended to the frozen system prompt for every session.
    pub system_prompt_append: Option<String>,
}

impl Default for RulesConfig {
    fn default() -> Self {
        Self {
            rules_file: PathBuf::from(".workbee/RULES.md"),
            rules_max_tokens: 1_500,
            fallback_agents_md: false,
            skill_dirs: vec![
                PathBuf::from("~/.claude/skills"),
                PathBuf::from(".claude/skills"),
            ],
            max_explicit_skills: 8,
            system_prompt_append: None,
        }
    }
}

/// Storage root and external drive behavior (`[storage]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StorageConfig {
    pub data_dir: Option<PathBuf>,
    pub on_missing_data_dir: MissingDataDirPolicy,
    pub share_build_caches: bool,
    pub retention: RetentionConfig,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            data_dir: None,
            on_missing_data_dir: MissingDataDirPolicy::Fail,
            share_build_caches: true,
            retention: RetentionConfig::default(),
        }
    }
}

/// What happens when a dependency tree cannot be cloned copy-on-write into a new worktree
/// (`[worktree] dep_prewarm_fallback`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DepPrewarmFallback {
    /// Skip the tree and record a notice on the worktree instead of copying bytes.
    #[default]
    Skip,
    /// Copy the tree byte for byte even without copy-on-write support.
    Copy,
}

/// Dependency pre-warming for newly created editor worktrees (`[worktree]`).
///
/// Git never tracks `node_modules/` or `.venv/`, and the preset sandbox has no network, so a
/// fresh worktree otherwise cannot run JS/Python tests at all. When enabled, trees already
/// installed in the source checkout are cloned copy-on-write (APFS `clonefile` via `cp -c` on
/// macOS, reflink via `cp --reflink=always` on Linux) into the new worktree as independent
/// copies — never shared symlinks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorktreeConfig {
    /// Pre-warm `node_modules` and `.venv` trees from the source checkout when creating an
    /// editor worktree.
    pub prewarm_deps: bool,
    /// Behaviour when copy-on-write cloning is unavailable on either filesystem.
    pub dep_prewarm_fallback: DepPrewarmFallback,
}

impl Default for WorktreeConfig {
    fn default() -> Self {
        Self {
            prewarm_deps: true,
            dep_prewarm_fallback: DepPrewarmFallback::Skip,
        }
    }
}

/// Retention and GC limits (`[storage.retention]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetentionConfig {
    pub transcripts_mode: TranscriptsMode,
    pub transcripts_max_mb: u64,
    pub transcripts_max_days: u64,
    pub telemetry_max_mb: u64,
    pub telemetry_max_backups: u32,
    pub stale_worktree_ttl_mins: u64,
    /// TTL for worktrees a session asked to keep (`keep_worktree`); `0` never collects them.
    pub kept_worktree_ttl_mins: u64,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            transcripts_mode: TranscriptsMode::FailuresOnly,
            transcripts_max_mb: 50,
            transcripts_max_days: 7,
            telemetry_max_mb: 10,
            telemetry_max_backups: 1,
            stale_worktree_ttl_mins: 60,
            kept_worktree_ttl_mins: 1440,
        }
    }
}

/// Unified default preset allowlist available to every worker.
///
/// It is the union of the read-only inspection commands, the git read commands, and the build
/// and test commands the former per-profile defaults shipped, so one worker needs one list.
/// A read-only worker is refused the mutating entries (`git add`, `git commit`) at run time.
pub const DEFAULT_PRESET_ALLOW: [&str; 28] = [
    "rg",
    "git status",
    "git diff",
    "git log",
    "git branch",
    "git show",
    "git rev-parse",
    "git add",
    "git commit",
    "ls",
    "cat",
    "head",
    "tail",
    "wc",
    "fd",
    "cargo check",
    "cargo test",
    "cargo clippy",
    "cargo fmt",
    "bun test",
    "bun run",
    "npm test",
    "npm run",
    "pnpm test",
    "pnpm run",
    "pytest",
    "go test",
    "make",
];

/// Command preset allowlists and sandbox execution options (`[presets]`).
///
/// One worker runs one allowlist: `[presets].allow`. The former per-profile keys
/// (`scout`, `verifier`, `editor`) are still parsed and merged into that list with a
/// deprecation warning, so an existing `config.toml` keeps working unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PresetsConfig {
    /// Unified allowlist. `None` falls back to `DEFAULT_PRESET_ALLOW`.
    pub allow: Option<Vec<String>>,
    /// Deprecated per-profile allowlist; merged into `effective_allow`.
    pub scout: Vec<String>,
    /// Deprecated per-profile allowlist; merged into `effective_allow`.
    pub editor: Vec<String>,
    /// Deprecated per-profile allowlist; merged into `effective_allow`.
    pub verifier: Vec<String>,
    /// Allow shell entrypoints (`sh`, `bash`, `zsh`, etc.) when explicitly listed in a preset.
    pub allow_shell: bool,
    /// Additional host environment variable names forwarded to sandboxed preset commands.
    pub env_passthrough: Vec<String>,
}

impl PresetsConfig {
    /// Presets that only inspect the worktree and therefore cannot invalidate a read cache.
    ///
    /// Matching is by preset name: an entry also covers a preset whose name continues after a
    /// space, so `"git log"` covers `"git log --oneline"` when that exact string is allowlisted.
    /// The list is deliberately limited to commands whose own behaviour is read-only; a deployment
    /// that allowlists a wrapper around one of them is responsible for keeping it read-only, and a
    /// preset that turns out to write only costs query-result cache misses (file text is always
    /// revalidated against its `(mtime, size)` stamp).
    pub const READONLY_PRESETS: [&'static str; 13] = [
        "rg",
        "git status",
        "git diff",
        "git log",
        "git branch",
        "git show",
        "git rev-parse",
        "ls",
        "cat",
        "head",
        "tail",
        "wc",
        "fd",
    ];

    /// Returns `true` when running `preset` must not invalidate cached reads.
    pub fn is_readonly_preset(preset: &str) -> bool {
        let trimmed = preset.trim();
        if trimmed.is_empty() {
            return false;
        }
        Self::READONLY_PRESETS
            .iter()
            .any(|entry| matches_preset_name(trimmed, entry))
    }

    /// Deprecated per-profile keys this configuration still sets, as `[presets].<key>` names.
    pub fn deprecated_keys(&self) -> Vec<&'static str> {
        let mut keys = Vec::new();
        if !self.scout.is_empty() {
            keys.push("[presets].scout");
        }
        if !self.verifier.is_empty() {
            keys.push("[presets].verifier");
        }
        if !self.editor.is_empty() {
            keys.push("[presets].editor");
        }
        keys
    }

    /// The effective unified allowlist.
    ///
    /// 1. `allow` only: used as written.
    /// 2. Legacy keys only: every provided list is merged and deduplicated.
    /// 3. Both: the union, so no configured command is silently dropped.
    /// 4. Neither: `DEFAULT_PRESET_ALLOW`.
    pub fn effective_allow(&self) -> Vec<String> {
        let legacy = self
            .scout
            .iter()
            .chain(self.verifier.iter())
            .chain(self.editor.iter())
            .cloned()
            .collect::<Vec<_>>();
        let has_legacy = legacy.iter().any(|entry| !entry.trim().is_empty());
        match (&self.allow, has_legacy) {
            (Some(allow), false) => dedup_presets(allow.iter().cloned()),
            (Some(allow), true) => dedup_presets(allow.iter().cloned().chain(legacy)),
            (None, true) => dedup_presets(legacy),
            (None, false) => DEFAULT_PRESET_ALLOW
                .iter()
                .map(|entry| (*entry).to_string())
                .collect(),
        }
    }

    /// Appends `preset` to the unified allowlist, seeding it from the effective list first so the
    /// default entries survive.
    pub fn push_allow(&mut self, preset: &str) {
        let mut allow = self.effective_allow();
        if !allow.iter().any(|entry| entry == preset) {
            allow.push(preset.to_string());
        }
        self.allow = Some(allow);
        // The merged legacy lists are folded into the unified list now; keeping them would
        // reintroduce their entries on the next merge.
        self.scout.clear();
        self.verifier.clear();
        self.editor.clear();
    }
}

/// Trims, drops empties, and removes duplicates while keeping the first occurrence order.
fn dedup_presets(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in names {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.iter().any(|entry| entry == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// Returns `true` when `preset` is `entry`, or continues `entry` after a space.
fn matches_preset_name(preset: &str, entry: &str) -> bool {
    match preset.strip_prefix(entry) {
        Some(rest) => rest.is_empty() || rest.starts_with(' '),
        None => false,
    }
}

/// Configurable permission boundaries (`[permissions]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PermissionsConfig {
    /// Allow `editor` sessions to edit files in place when `cwd` is not a git repository.
    pub allow_non_git_editor: bool,
    /// Allow `editor` sessions to write in place inside a non-protected git feature branch or
    /// non-git directory when worktree isolation is not requested.
    pub allow_in_place_editor: bool,
    /// Allow in-place writes even when the current checkout is on `main`/`master`. Off by default
    /// so protected branches still receive an isolated worktree.
    pub allow_protected_branch_in_place: bool,
    /// Reuse an externally created linked git worktree on a feature branch (applies to both ACP
    /// and MCP).
    pub reuse_linked_worktree: bool,
    /// When an `editor` session omits `scopePaths`, default the write allowlist to the session
    /// `cwd` subtree (`**` at repo/non-git root, `<escaped-rel>/**` in a subdirectory).
    pub default_editor_scope_to_cwd: bool,
    /// Allow sandboxed preset commands to access the network (disabled by default).
    pub allow_network: bool,
    /// Allow sandboxed preset commands loopback-only networking (127.0.0.1 / ::1 TCP plus
    /// Unix-domain sockets under the session temp dir) without opening external access.
    /// macOS `Editor`/`Verifier` profiles only; `Scout` always stays fully denied, and Linux
    /// Landlock (ABI v4, port-only filtering) cannot honor it, so Linux behaves as if this
    /// were `false`. Off by default; `allow_network = true` takes precedence (full access).
    pub allow_loopback: bool,
    /// Additional filename/glob patterns blocked as sensitive paths.
    pub extra_sensitive_patterns: Vec<String>,
    /// Patterns explicitly exempted from the built-in sensitive-path guard.
    pub allow_sensitive_patterns: Vec<String>,
    /// Consecutive policy denials tolerated before aborting the session with `policy_denied`.
    pub max_consecutive_policy_denies: u32,
    /// Whether `search_tools` consumes a step from `max_steps` (off by default).
    pub search_tools_consumes_step: bool,
    /// With `search_tools_consumes_step = false`, how many `search_tools` calls per session are
    /// free; every later call consumes a step so a model cannot search forever.
    pub free_search_tools_calls: u32,
    /// Hard ceiling for `tools.publishPr`: when `false`, no transport or request field can
    /// enable publishing, whatever it asks for. Requests may only narrow inside this ceiling.
    pub allow_publish_pr: bool,
    /// Default for MCP `bee_spawn` tasks that omit `allowPublishPr`. Off by default so a
    /// parallel MCP-swarm leaves clean branches for the orchestrator to integrate instead of
    /// one pull request per bee.
    pub mcp_allow_publish_pr_default: bool,
    /// Default for ACP sessions whose client neither sends `_meta.workbee.allowPublishPr` nor
    /// flips the `allowPublishPr` session config option. On by default because ACP
    /// orchestrators such as T3 Code expect an `editor` bee to publish its own PR.
    pub acp_allow_publish_pr_default: bool,
}

impl Default for PermissionsConfig {
    fn default() -> Self {
        Self {
            allow_non_git_editor: true,
            allow_in_place_editor: true,
            allow_protected_branch_in_place: false,
            reuse_linked_worktree: true,
            default_editor_scope_to_cwd: true,
            allow_network: false,
            allow_loopback: false,
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            max_consecutive_policy_denies: 5,
            search_tools_consumes_step: false,
            free_search_tools_calls: 8,
            allow_publish_pr: true,
            mcp_allow_publish_pr_default: false,
            acp_allow_publish_pr_default: true,
        }
    }
}

impl PermissionsConfig {
    /// Effective sandbox network mode derived from `allow_network` / `allow_loopback`.
    /// `allow_network = true` always wins (full access); otherwise `allow_loopback = true`
    /// yields loopback-only mode, and the default is fully denied.
    pub fn network_access(&self) -> crate::policy::NetworkAccess {
        crate::policy::NetworkAccess::from_flags(self.allow_network, self.allow_loopback)
    }

    /// Resolves a requested `allowPublishPr` against the hard ceiling.
    ///
    /// The ceiling always wins: with `allow_publish_pr = false` every request resolves to
    /// `false`. Inside the ceiling an explicit request honours narrowing in both directions
    /// the transport permits; an omitted request falls back to the transport default. No
    /// request can widen past the ceiling.
    pub fn resolve_allow_publish_pr(
        &self,
        requested: Option<bool>,
        transport_default: bool,
    ) -> bool {
        self.allow_publish_pr && requested.unwrap_or(transport_default)
    }

    /// Effective `allowPublishPr` for an MCP `bee_spawn` task.
    pub fn mcp_allow_publish_pr(&self, requested: Option<bool>) -> bool {
        self.resolve_allow_publish_pr(requested, self.mcp_allow_publish_pr_default)
    }

    /// Effective `allowPublishPr` for an ACP session.
    pub fn acp_allow_publish_pr(&self, requested: Option<bool>) -> bool {
        self.resolve_allow_publish_pr(requested, self.acp_allow_publish_pr_default)
    }
}

/// Configurable Code Mode QuickJS sandbox and output spill limits (`[code_mode]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CodeModeConfig {
    /// QuickJS memory limit per `execute_code` invocation in MiB.
    pub memory_limit_mb: usize,
    /// Maximum JavaScript snippet size in bytes.
    pub max_script_bytes: usize,
    /// Maximum host tool / MCP calls per `execute_code` invocation.
    pub max_host_calls: usize,
    /// Wall-clock timeout for JS execution per `execute_code` invocation in seconds (paused while
    /// waiting on `runPreset`, `publishPr`, and downstream MCP calls).
    pub timeout_secs: u64,
    /// Maximum tool signatures returned by `search_tools`.
    pub max_search_results: usize,
    /// Byte threshold above which `execute_code` and `runPreset` output spills to disk.
    ///
    /// Defaults to [`crate::spill::DEFAULT_SPILL_THRESHOLD_BYTES`], the single source of truth for
    /// the 6 KB ceiling in `.project-doc/workbee-v1-spec.md` §6.2.
    pub spill_threshold_bytes: usize,
    /// Number of head/tail preview lines returned inline when an output spills.
    ///
    /// Defaults to [`crate::spill::DEFAULT_PREVIEW_LINES`].
    pub spill_preview_lines: usize,
    /// Maximum lines returned by a single `tools.readSpill` call.
    pub spill_read_max_lines: usize,
}

impl Default for CodeModeConfig {
    fn default() -> Self {
        Self {
            memory_limit_mb: 64,
            max_script_bytes: 65_536,
            max_host_calls: 64,
            timeout_secs: 60,
            max_search_results: 16,
            spill_threshold_bytes: crate::spill::DEFAULT_SPILL_THRESHOLD_BYTES,
            spill_preview_lines: crate::spill::DEFAULT_PREVIEW_LINES,
            spill_read_max_lines: 400,
        }
    }
}

/// Which layers the three-layer context compaction may use (`[compaction] mode`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionMode {
    /// Prune stale tool output, then hand the older turns to the model for a structured
    /// summary and fall back to the deterministic summary when that request fails.
    #[default]
    Hybrid,
    /// Skip pruning and go straight to the structured hand-off summary at the compaction
    /// trigger, still falling back to the deterministic summary when the request fails.
    LlmSummary,
    /// Never ask the model: prune stale tool output, then fold the older turns into the
    /// deterministic summary.
    Heuristic,
}

/// Three-layer automatic context compaction (`[compaction]`).
///
/// Every ratio is a fraction of the session's effective `max_context_tokens`, so one block works
/// for a 128K window and for a 300K or 1M one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CompactionConfig {
    /// Layers enabled for this deployment.
    pub mode: CompactionMode,
    /// Context fill at which stale tool output is replaced by stubs (`0.65`), which delays the
    /// full compaction and keeps the cacheable prefix alive longer.
    pub prune_trigger_ratio: f64,
    /// Context fill at which older turns are folded into a hand-off summary (`0.78`).
    pub compact_trigger_ratio: f64,
    /// Most recent turns kept verbatim as working memory across a prune or compaction (`2`).
    pub keep_recent_turns: usize,
    /// Share of the context ceiling the verbatim tail may occupy (`0.12`).
    pub tail_budget_ratio: f64,
    /// Hard ceiling of the verbatim tail in tokens (`16384`), so a compaction of a wide window
    /// cannot carry a whole share of it into the rebuilt conversation. The effective budget is
    /// `min(tail_budget_ratio * ceiling, max_tail_tokens)`; `0` leaves the ratio as the only
    /// bound. A block written before the key existed resolves to this default.
    #[serde(default = "default_max_tail_tokens")]
    pub max_tail_tokens: u32,
    /// Hard compaction ceiling per session; `0` means unlimited, for long runs with unlimited
    /// steps. A legacy non-zero `[guardrails].max_compactions` still caps the session.
    pub max_compactions: u32,
    /// A compaction that reclaims less than this share of the ceiling is ineffective. Two
    /// consecutive ineffective compactions still over the trigger end the session with
    /// [`crate::StopReason::ContextExhausted`].
    pub min_reclaim_ratio: f64,
    /// Least estimated tokens one Layer 1 pruning batch must free before it rewrites history
    /// (`4096`). A prune replaces the oldest tool output in place, which invalidates the
    /// provider's KV cache from the first rewritten message on, so a batch that would free less
    /// is deferred until enough stale output accumulated — or folded by the Layer 2 compaction
    /// that rebuilds the prefix once. `0` prunes whatever is reclaimable on every turn.
    #[serde(default = "default_min_prune_reclaim_tokens")]
    pub min_prune_reclaim_tokens: u32,
}

/// Default of `[compaction].min_prune_reclaim_tokens`.
///
/// An absolute token count, not a share of the ceiling: what a prune costs in cache invalidation
/// does not shrink with a smaller window. A configuration written before the key existed resolves
/// to this value, so pruning every reclaimable fragment stays a deliberate choice.
pub const DEFAULT_MIN_PRUNE_RECLAIM_TOKENS: u32 = 4_096;

/// Default of `[compaction].min_prune_reclaim_tokens`, applied to a block that omits the key.
fn default_min_prune_reclaim_tokens() -> u32 {
    DEFAULT_MIN_PRUNE_RECLAIM_TOKENS
}

/// Default of `[compaction].max_tail_tokens`.
///
/// An absolute token count, not a share of the ceiling: the working memory a compaction keeps
/// verbatim does not grow with the size of the window, so a 300K or 1M window must not carry
/// three times or ten times as much tail as a 128K one.
pub const DEFAULT_MAX_TAIL_TOKENS: u32 = 16_384;

/// Default of `[compaction].max_tail_tokens`, applied to a block that omits the key.
fn default_max_tail_tokens() -> u32 {
    DEFAULT_MAX_TAIL_TOKENS
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            mode: CompactionMode::Hybrid,
            prune_trigger_ratio: 0.65,
            compact_trigger_ratio: 0.78,
            keep_recent_turns: 2,
            tail_budget_ratio: 0.12,
            max_tail_tokens: DEFAULT_MAX_TAIL_TOKENS,
            max_compactions: 0,
            min_reclaim_ratio: 0.15,
            min_prune_reclaim_tokens: DEFAULT_MIN_PRUNE_RECLAIM_TOKENS,
        }
    }
}

impl CompactionConfig {
    /// Turns a ratio into a token count of `ceiling`.
    pub fn tokens_at(&self, ceiling: usize, ratio: f64) -> u64 {
        let scaled = (ceiling as f64) * ratio;
        if !scaled.is_finite() || scaled <= 0.0 {
            return 0;
        }
        scaled.round().min(ceiling as f64) as u64
    }

    /// Token budget of the verbatim tail: the tighter of the ratio share and the absolute cap.
    ///
    /// `max_tail_tokens = 0` disables the absolute cap, leaving the ratio as the only bound.
    pub fn tail_budget_tokens(&self, ceiling: usize) -> u64 {
        let ratio_budget = self.tokens_at(ceiling, self.tail_budget_ratio);
        match self.max_tail_tokens {
            0 => ratio_budget,
            cap => ratio_budget.min(u64::from(cap)),
        }
    }

    /// Fails closed on ratios and bounds that would make the three layers inconsistent.
    fn validate(&self) -> Result<(), CoreError> {
        for (name, value) in [
            ("prune_trigger_ratio", self.prune_trigger_ratio),
            ("compact_trigger_ratio", self.compact_trigger_ratio),
            ("tail_budget_ratio", self.tail_budget_ratio),
            ("min_reclaim_ratio", self.min_reclaim_ratio),
        ] {
            if !value.is_finite() || value <= 0.0 || value >= 1.0 {
                return Err(CoreError::Config(format!(
                    "[compaction].{name} must be a ratio strictly between 0 and 1"
                )));
            }
        }
        if self.prune_trigger_ratio > self.compact_trigger_ratio {
            return Err(CoreError::Config(
                "[compaction].prune_trigger_ratio must not exceed compact_trigger_ratio"
                    .to_string(),
            ));
        }
        if self.keep_recent_turns == 0 {
            return Err(CoreError::Config(
                "[compaction].keep_recent_turns must be greater than 0".to_string(),
            ));
        }
        Ok(())
    }
}

/// Configurable runtime guardrails (`[guardrails]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GuardrailsConfig {
    /// Consecutive identical error fingerprints before `LoopBreaker` trips.
    pub loop_breaker_threshold: u32,
    /// Consecutive identical tool calls before `NoOpGuard` blocks repeats.
    pub noop_threshold: u32,
    /// Legacy compaction ceiling (`0` = unlimited), kept so an existing configuration still
    /// parses. [`WorkbeeConfig::max_compactions`] takes the tighter of this and
    /// `[compaction].max_compactions`.
    pub max_compactions: u32,
    /// Consecutive unknown/disallowed preset calls before stopping with `policy_denied`.
    pub max_consecutive_preset_denies: u32,
}

impl Default for GuardrailsConfig {
    fn default() -> Self {
        Self {
            loop_breaker_threshold: 4,
            noop_threshold: 3,
            max_compactions: 0,
            max_consecutive_preset_denies: 5,
        }
    }
}

/// Launch defaults for ACP mode (`[acp]`).
///
/// Generic ACP clients cannot send `_meta.workbee`, so these settings decide what a session
/// starts with. `--default-read-only`, `--require-read-only`, `--scope-to-cwd`,
/// `--keep-worktree`, and `--reuse-linked-worktree` (and their `WORKBEE_*` environment
/// variables) override the matching key for one registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AcpConfig {
    /// Whether a session starts read-only (no workspace writes, no worktree, no publish) when
    /// the client names neither `readOnly` nor the deprecated `profile`. Defaults to `true`
    /// (fail-closed).
    pub default_read_only: bool,
    /// Refuse read-write sessions entirely: `readOnly = false` is rejected and the
    /// `readOnly` config option is not advertised. Defaults to `false`.
    pub require_read_only: bool,
    /// Deprecated alias of `default_read_only` (`scout`/`verifier` are read-only, `editor`
    /// is read-write). When set it wins over `default_read_only` and emits a deprecation warning.
    pub default_profile: Option<PolicyProfile>,
    /// Deprecated alias of `require_read_only`: `scout`/`verifier` forbid read-write sessions,
    /// `editor` allows them. Emits a deprecation warning.
    pub max_profile: Option<PolicyProfile>,
    /// Lock `editor` writes to the session `cwd` when no `scopePaths` are given.
    pub scope_to_cwd: bool,
    /// Keep an `editor` worktree after the turn so the caller can review and merge it.
    pub keep_worktree: bool,
    /// Reuse an externally created linked git worktree instead of nesting another one inside it.
    pub reuse_linked_worktree: bool,
    /// Earlier turns of the same ACP session replayed (prompt + result) into a new turn, so a
    /// follow-up question has context. `0` makes every turn independent.
    pub carry_turns: usize,
    /// Maximum characters replayed per carried turn request.
    pub carry_prompt_chars: usize,
    /// Maximum characters replayed for the newest carried turn's request.
    ///
    /// A steer or a follow-up question interrupts work that was asked for in a long prompt; the
    /// newest request stays readable in full so the next turn still knows what the task was,
    /// while older turns keep the smaller `carry_prompt_chars` budget.
    pub carry_last_prompt_chars: usize,
    /// Maximum characters replayed per carried turn result.
    pub carry_result_chars: usize,
    /// Report a `MaxSteps` turn that still produced a non-empty summary as `EndTurn` instead of
    /// `MaxTurnRequests`, so a client renders the finished report instead of a failed turn. The
    /// exact reason stays visible in `_meta.telemetry.stopReason`.
    pub graceful_max_steps_as_end_turn: bool,
    /// Ask the ACP client to confirm (`session/request_permission`) before an `editor` ACP bee
    /// pushes and opens its PR through `tools.publishPr`. Off by default; MCP `bee_spawn` bees
    /// never confirm. Confirmation is additive only: it cannot widen the
    /// `[permissions] allow_publish_pr` ceiling (`false` still blocks every publish).
    pub confirm_publish_pr: bool,
    /// Advertise inline image input to ACP clients and pass accepted images to the broker.
    pub images_enabled: bool,
    /// Maximum number of accepted images in one ACP prompt turn.
    pub max_images_per_turn: usize,
    /// Maximum decoded size of one inline image, in bytes.
    pub max_image_bytes: usize,
}

impl AcpConfig {
    /// Effective read-only default after folding the deprecated `default_profile`.
    pub fn effective_default_read_only(&self) -> bool {
        match self.default_profile {
            Some(profile) => profile.is_read_only(),
            None => self.default_read_only,
        }
    }

    /// Effective read-only requirement after folding the deprecated `max_profile`.
    pub fn effective_require_read_only(&self) -> bool {
        self.require_read_only || self.max_profile.is_some_and(PolicyProfile::is_read_only)
    }

    /// Deprecated keys this section still sets, as `[acp].<key>` names.
    pub fn deprecated_keys(&self) -> Vec<&'static str> {
        let mut keys = Vec::new();
        if self.default_profile.is_some() {
            keys.push("[acp].default_profile");
        }
        if self.max_profile.is_some() {
            keys.push("[acp].max_profile");
        }
        keys
    }
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            default_read_only: true,
            require_read_only: false,
            default_profile: None,
            max_profile: None,
            scope_to_cwd: true,
            keep_worktree: true,
            reuse_linked_worktree: true,
            carry_turns: 3,
            carry_prompt_chars: 2_000,
            carry_last_prompt_chars: 16_000,
            carry_result_chars: 4_000,
            graceful_max_steps_as_end_turn: true,
            confirm_publish_pr: false,
            images_enabled: true,
            max_images_per_turn: 4,
            max_image_bytes: 5_242_880,
        }
    }
}

/// Injectable environment inputs used for deterministic configuration resolution in tests.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EnvOverrides {
    pub workbee_data_dir: Option<PathBuf>,
    pub workbee_config: Option<PathBuf>,
    /// `WORKBEE_MANAGED_DIR`, the directory Magpie's Library writes (see [`crate::managed`]).
    pub workbee_managed_dir: Option<PathBuf>,
    pub home_dir: Option<PathBuf>,
    /// `WORKBEE_LLM_BASE_URL`, folded over `[llm] base_url`.
    pub llm_base_url: Option<String>,
    /// `WORKBEE_LLM_MODEL`, folded over `[llm] model`.
    pub llm_model: Option<String>,
    /// `WORKBEE_MAX_CONTEXT_TOKENS`, folded over `[limits] max_context_tokens`.
    pub max_context_tokens: Option<usize>,
    /// `WORKBEE_CONFIRM_PUBLISH_PR`, folded over `[acp] confirm_publish_pr`.
    pub confirm_publish_pr: Option<bool>,
}

/// Parses a boolean environment value: `1`/`true`/`yes`/`on` are true, `0`/`false`/`no`/`off`
/// are false; anything else (or empty) is ignored so a typo never silently enables confirmation.
fn parse_env_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

impl EnvOverrides {
    /// Captures `WORKBEE_DATA_DIR`, `WORKBEE_CONFIG`, the LLM overrides, and the user's home
    /// directory from the process.
    pub fn from_process_env() -> Self {
        let non_empty = |key: &str| {
            std::env::var(key)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        Self {
            workbee_data_dir: non_empty(ENV_WORKBEE_DATA_DIR).map(PathBuf::from),
            workbee_config: non_empty(ENV_WORKBEE_CONFIG).map(PathBuf::from),
            workbee_managed_dir: non_empty(crate::managed::ENV_WORKBEE_MANAGED_DIR)
                .map(PathBuf::from),
            home_dir: dirs::home_dir(),
            llm_base_url: non_empty(ENV_WORKBEE_LLM_BASE_URL),
            llm_model: non_empty(ENV_WORKBEE_LLM_MODEL),
            max_context_tokens: non_empty(ENV_WORKBEE_MAX_CONTEXT_TOKENS)
                .and_then(|raw| raw.parse::<usize>().ok()),
            confirm_publish_pr: non_empty(ENV_WORKBEE_CONFIRM_PUBLISH_PR)
                .and_then(|raw| parse_env_bool(&raw)),
        }
    }
}

/// Loaded configuration paired with the resolved (unvalidated) `data_dir` path and source config path.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedConfig {
    pub config: WorkbeeConfig,
    pub config_path: Option<PathBuf>,
    pub raw_data_dir: PathBuf,
    /// Directory Magpie's Library writes, when one could be resolved.
    ///
    /// Reported by `doctor` and `config show`; the instructions and skills it holds are already
    /// folded into `config.rules` and the frozen prefix by the time this exists.
    pub managed_dir: Option<PathBuf>,
    /// What Magpie's `managed/mcp.json` contributed, including why entries were skipped.
    ///
    /// The servers are already merged into `config.mcp.servers`; this is diagnostics only.
    pub mcp_import: ManagedMcpReport,
    /// Environment variables that replaced a value from the file, in a stable order.
    pub env_overrides: Vec<&'static str>,
}

impl LoadedConfig {
    /// Stable hash of everything that changes broker behaviour: the effective configuration
    /// (after environment overrides) and the resolved data directory.
    ///
    /// Clients compare it with `broker_info.configFingerprint` to detect a daemon that was
    /// started with different settings than their own. `[acp]` is left out: only the ACP process
    /// reads it, so editing it never needs a broker restart and must not raise the warning.
    pub fn fingerprint(&self) -> String {
        let mut config = serde_json::to_value(&self.config).unwrap_or_default();
        if let Some(sections) = config.as_object_mut() {
            sections.remove("acp");
        }
        let value = serde_json::json!({
            "config": config,
            "dataDir": self.raw_data_dir,
        });
        let canonical = crate::canonicalize_json(&value).unwrap_or_else(|_| value.to_string());
        crate::format_blake3_hash(canonical.as_bytes())
    }
}

impl WorkbeeConfig {
    /// Effective compaction ceiling: unlimited only when both settings are unlimited.
    ///
    /// `[compaction].max_compactions` is the canonical key (`0` = unlimited); the legacy
    /// `[guardrails].max_compactions` still caps a session when set, so an operator's existing
    /// bound keeps working and the tighter of the two wins.
    pub fn max_compactions(&self) -> u32 {
        match (
            self.compaction.max_compactions,
            self.guardrails.max_compactions,
        ) {
            (0, legacy) => legacy,
            (canonical, 0) => canonical,
            (canonical, legacy) => canonical.min(legacy),
        }
    }

    /// Advisory messages for deprecated configuration keys that still work.
    ///
    /// Each entry names the deprecated key and its replacement so the load path and
    /// `workbee doctor` print the same guidance. None of these keys is an error.
    pub fn deprecation_warnings(&self) -> Vec<String> {
        fn join(keys: &[&str]) -> String {
            keys.join(", ")
        }
        let mut warnings = Vec::new();
        let presets = self.presets.deprecated_keys();
        if !presets.is_empty() {
            warnings.push(format!(
                "{} deprecated; the lists are merged into [presets].allow",
                join(&presets)
            ));
        }
        let acp = self.acp.deprecated_keys();
        if !acp.is_empty() {
            warnings.push(format!(
                "{} deprecated; use [acp].default_read_only and [acp].require_read_only",
                join(&acp)
            ));
        }
        if self.limits.scout_max_steps.is_some() {
            warnings.push(
                "[limits].scout_max_steps is deprecated; it still overrides \
                 [limits].default_max_steps for read-only workers"
                    .to_string(),
            );
        }
        let mut profile_sections = Vec::new();
        if self.llm.profiles.scout.is_some() {
            profile_sections.push("[llm.profiles.scout]");
        }
        if self.llm.profiles.verifier.is_some() {
            profile_sections.push("[llm.profiles.verifier]");
        }
        if self.llm.profiles.editor.is_some() {
            profile_sections.push("[llm.profiles.editor]");
        }
        if !profile_sections.is_empty() {
            warnings.push(format!(
                "{} deprecated; a per-profile endpoint override still wins over [llm]",
                join(&profile_sections)
            ));
        }
        warnings
    }

    /// Effective context token ceiling for `profile`.
    ///
    /// `[llm.profiles.<profile>].max_context_tokens` (the model's real window) wins over
    /// `[limits].max_context_tokens`; neither is scaled down by the budget presets.
    pub fn context_token_ceiling(&self, profile: PolicyProfile) -> usize {
        self.llm
            .max_context_tokens_for(profile)
            .unwrap_or(self.limits.max_context_tokens)
            .max(1)
    }

    /// Renders a TOML parse error without echoing the offending source line.
    ///
    /// `toml::de::Error`'s `Display` includes the whole line that failed to parse, so a malformed
    /// `api_key` would print the key into a terminal, a log or an ACP transcript. Only the parser
    /// message and a line/column derived from the reported byte span are kept, and the message
    /// itself goes through [`Self::redact_quoted_values`] because serde quotes the offending value
    /// in it (`invalid type: integer `12345``), which is the key when the key was left unquoted.
    fn redacted_toml_error(err: &toml::de::Error, raw: &str) -> String {
        let message = Self::redact_quoted_values(err.message());
        let Some(span) = err.span() else {
            return message;
        };
        let offset = span.start.min(raw.len());
        let before = std::str::from_utf8(&raw.as_bytes()[..offset]).unwrap_or(raw);
        let line = before.bytes().filter(|byte| *byte == b'\n').count() + 1;
        let column = before
            .rsplit('\n')
            .next()
            .map_or(1, |text| text.chars().count() + 1);
        format!("{message} at line {line}, column {column}")
    }

    /// Masks every value a parser message quotes, keeping only the field and variant names.
    ///
    /// Double-quoted text is always a value. Backtick-quoted text is kept only when it is a plain
    /// identifier (`unknown field `apikey``, `expected one of `env`, `file``) so the message still
    /// says what to fix; anything else in backticks (a number, a date, punctuation) is a value.
    fn redact_quoted_values(message: &str) -> String {
        fn is_identifier(text: &str) -> bool {
            let mut chars = text.chars();
            chars
                .next()
                .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
        }
        let mut out = String::with_capacity(message.len());
        let mut rest = message;
        while let Some(start) = rest.find(['"', '`']) {
            let quote = rest[start..].chars().next().unwrap_or('"');
            let after = &rest[start + 1..];
            let Some(end) = after.find(quote) else {
                break;
            };
            let inner = &after[..end];
            out.push_str(&rest[..start]);
            out.push(quote);
            if quote == '`' && is_identifier(inner) {
                out.push_str(inner);
            } else {
                out.push_str("<redacted>");
            }
            out.push(quote);
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        out
    }

    /// Resolves this configuration's storage layout from the process environment.
    ///
    /// ACP needs the same validated `data_dir` as the broker so image attachments written by the
    /// client face are found by the daemon. No directory is created here.
    pub fn resolve_storage_layout(&self) -> Result<StorageLayout, CoreError> {
        let raw_data_dir = resolve_raw_data_dir(self, &EnvOverrides::from_process_env())?;
        StorageLayout::resolve(
            raw_data_dir,
            self.storage.on_missing_data_dir,
            self.storage.retention.clone(),
        )
    }

    /// Loads configuration from the current process environment.
    pub fn load() -> Result<LoadedConfig, CoreError> {
        Self::load_with_env(&EnvOverrides::from_process_env())
    }

    /// Loads configuration using explicit [`EnvOverrides`] for deterministic resolution.
    ///
    /// `data_dir` precedence:
    /// 1. `WORKBEE_DATA_DIR`
    /// 2. `storage.data_dir` from `WORKBEE_CONFIG` (or `~/.config/workbee/config.toml`)
    /// 3. `~/.workbee`
    pub fn load_with_env(env: &EnvOverrides) -> Result<LoadedConfig, CoreError> {
        let config_path = resolve_config_path(env);
        let config = match &config_path {
            Some(path) if path.exists() => {
                let raw = std::fs::read_to_string(path).map_err(|source| CoreError::Io {
                    path: path.clone(),
                    source,
                })?;
                toml::from_str::<WorkbeeConfig>(&raw).map_err(|err| {
                    CoreError::Config(format!(
                        "failed to parse {}: {}",
                        path.display(),
                        Self::redacted_toml_error(&err, &raw)
                    ))
                })?
            }
            _ => WorkbeeConfig::default(),
        };
        let mut config = config;
        let mut env_overrides = Vec::new();
        if let Some(url) = &env.llm_base_url {
            config.llm.base_url = Some(url.clone());
            env_overrides.push(ENV_WORKBEE_LLM_BASE_URL);
        }
        if let Some(model) = &env.llm_model {
            config.llm.model = model.clone();
            env_overrides.push(ENV_WORKBEE_LLM_MODEL);
        }
        if let Some(tokens) = env.max_context_tokens {
            if tokens == 0 {
                return Err(CoreError::Config(format!(
                    "{ENV_WORKBEE_MAX_CONTEXT_TOKENS} must be greater than 0"
                )));
            }
            config.limits.max_context_tokens = tokens;
            env_overrides.push(ENV_WORKBEE_MAX_CONTEXT_TOKENS);
        }
        if let Some(confirm) = env.confirm_publish_pr {
            config.acp.confirm_publish_pr = confirm;
            env_overrides.push(ENV_WORKBEE_CONFIRM_PUBLISH_PR);
        }
        let managed_dir = crate::managed::resolve_managed_dir(env);
        // Managed stdio servers join the normal MCP table before validation, so an operator's
        // `[mcp.policy]` is checked exactly like a local `[mcp.servers]` entry. Skipped entries
        // are reported, never fatal. Policy errors are reported first, against their own table.
        config.mcp.validate_policy()?;
        let mcp_import =
            crate::managed_mcp::import_managed_mcp(&mut config, managed_dir.as_deref());
        config.validate()?;

        // Magpie's Library writes skills as symbolic links into its own library, so the managed
        // directory goes first: a skill the user ticked in Magpie outranks a same-named skill in
        // the generic `.claude/skills` directories. A missing directory changes nothing.
        if let Some(skills) = crate::managed::managed_skill_dir(managed_dir.as_deref()) {
            config.rules.skill_dirs.retain(|dir| dir != &skills);
            config.rules.skill_dirs.insert(0, skills);
        }

        let raw_data_dir = resolve_raw_data_dir(&config, env)?;
        if env.workbee_data_dir.is_some() {
            env_overrides.push(ENV_WORKBEE_DATA_DIR);
        }
        Ok(LoadedConfig {
            config,
            config_path,
            raw_data_dir,
            managed_dir,
            mcp_import,
            env_overrides,
        })
    }

    /// Checks cross-field rules that the TOML schema cannot express.
    pub fn validate(&self) -> Result<(), CoreError> {
        self.budgets.validate()?;
        if self.acp.effective_require_read_only() && !self.acp.effective_default_read_only() {
            return Err(CoreError::Config(
                "[acp].require_read_only refuses read-write sessions but the default ACP session \
                 is read-write; set [acp].default_read_only = true or drop \
                 [acp].require_read_only"
                    .to_string(),
            ));
        }
        self.mcp.validate()?;
        self.llm.validate()?;
        if self.broker.log_level.trim().is_empty() {
            return Err(CoreError::Config(
                "[broker].log_level must not be empty".to_string(),
            ));
        }
        self.compaction.validate()?;
        if self.limits.preset_timeout_secs == 0 {
            return Err(CoreError::Config(
                "[limits].preset_timeout_secs must be greater than 0".to_string(),
            ));
        }
        if self.limits.max_context_tokens == 0 {
            return Err(CoreError::Config(
                "[limits].max_context_tokens must be greater than 0".to_string(),
            ));
        }
        if self.limits.daily_token_budget == Some(0) {
            return Err(CoreError::Config(
                "[limits].daily_token_budget must be greater than 0 (omit it for no limit)"
                    .to_string(),
            ));
        }
        for (name, cap) in [
            ("session_usd_budget", self.limits.session_usd_budget),
            ("batch_usd_budget", self.limits.batch_usd_budget),
            ("daily_usd_budget", self.limits.daily_usd_budget),
        ] {
            if cap.is_some_and(|cap| !cap.is_finite() || cap <= 0.0) {
                return Err(CoreError::Config(format!(
                    "[limits].{name} must be a finite number greater than 0 (omit it for no limit)"
                )));
            }
        }
        if self.permissions.max_consecutive_policy_denies == 0 {
            return Err(CoreError::Config(
                "[permissions].max_consecutive_policy_denies must be greater than 0".to_string(),
            ));
        }
        if self.code_mode.memory_limit_mb == 0 {
            return Err(CoreError::Config(
                "[code_mode].memory_limit_mb must be greater than 0".to_string(),
            ));
        }
        if self.code_mode.max_script_bytes == 0 {
            return Err(CoreError::Config(
                "[code_mode].max_script_bytes must be greater than 0".to_string(),
            ));
        }
        if self.code_mode.max_host_calls == 0 {
            return Err(CoreError::Config(
                "[code_mode].max_host_calls must be greater than 0".to_string(),
            ));
        }
        if self.code_mode.timeout_secs == 0 {
            return Err(CoreError::Config(
                "[code_mode].timeout_secs must be greater than 0".to_string(),
            ));
        }
        if self.code_mode.max_search_results == 0 {
            return Err(CoreError::Config(
                "[code_mode].max_search_results must be greater than 0".to_string(),
            ));
        }
        if self.code_mode.spill_threshold_bytes == 0 {
            return Err(CoreError::Config(
                "[code_mode].spill_threshold_bytes must be greater than 0".to_string(),
            ));
        }
        if self.code_mode.spill_preview_lines == 0 {
            return Err(CoreError::Config(
                "[code_mode].spill_preview_lines must be greater than 0".to_string(),
            ));
        }
        if self.code_mode.spill_read_max_lines == 0 {
            return Err(CoreError::Config(
                "[code_mode].spill_read_max_lines must be greater than 0".to_string(),
            ));
        }
        if self.guardrails.loop_breaker_threshold == 0 {
            return Err(CoreError::Config(
                "[guardrails].loop_breaker_threshold must be greater than 0".to_string(),
            ));
        }
        if self.guardrails.noop_threshold < 2 {
            return Err(CoreError::Config(
                "[guardrails].noop_threshold must be at least 2".to_string(),
            ));
        }
        if self.guardrails.max_consecutive_preset_denies == 0 {
            return Err(CoreError::Config(
                "[guardrails].max_consecutive_preset_denies must be greater than 0".to_string(),
            ));
        }
        Ok(())
    }
}

/// Expands a leading `~` or `~/` using `home_dir`.
pub fn expand_tilde(path: &Path, home_dir: Option<&Path>) -> PathBuf {
    let Some(home) = home_dir else {
        return path.to_path_buf();
    };
    let Some(raw) = path.to_str() else {
        return path.to_path_buf();
    };
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.join(rest);
    }
    path.to_path_buf()
}

fn resolve_config_path(env: &EnvOverrides) -> Option<PathBuf> {
    if let Some(explicit) = &env.workbee_config {
        let expanded = expand_tilde(explicit, env.home_dir.as_deref());
        if !expanded.as_os_str().is_empty() {
            return Some(expanded);
        }
    }
    env.home_dir
        .as_deref()
        .map(|home| home.join(".config").join("workbee").join("config.toml"))
}

fn resolve_raw_data_dir(config: &WorkbeeConfig, env: &EnvOverrides) -> Result<PathBuf, CoreError> {
    if let Some(from_env) = &env.workbee_data_dir {
        let expanded = expand_tilde(from_env, env.home_dir.as_deref());
        if !expanded.as_os_str().is_empty() {
            return Ok(expanded);
        }
    }

    if let Some(from_config) = &config.storage.data_dir {
        let expanded = expand_tilde(from_config, env.home_dir.as_deref());
        if !expanded.as_os_str().is_empty() {
            return Ok(expanded);
        }
    }

    let home = env.home_dir.as_deref().ok_or(CoreError::MissingHomeDir)?;
    Ok(home.join(".workbee"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::{Budget, BudgetLimits};
    use tempfile::tempdir;

    #[test]
    fn the_fingerprint_ignores_client_only_acp_settings() {
        let loaded = |config: WorkbeeConfig| LoadedConfig {
            config,
            config_path: None,
            raw_data_dir: PathBuf::from("/data"),
            managed_dir: None,
            mcp_import: ManagedMcpReport::default(),
            env_overrides: Vec::new(),
        };
        let base = loaded(WorkbeeConfig::default()).fingerprint();

        let mut acp_only = WorkbeeConfig::default();
        acp_only.acp.carry_turns = 9;
        acp_only.acp.keep_worktree = true;
        assert_eq!(loaded(acp_only).fingerprint(), base);

        let mut broker_side = WorkbeeConfig::default();
        broker_side.llm.model = "other-model".to_string();
        assert_ne!(loaded(broker_side).fingerprint(), base);
        let mut limits = WorkbeeConfig::default();
        limits.limits.daily_token_budget = Some(1);
        assert_ne!(loaded(limits).fingerprint(), base);
    }

    #[test]
    fn the_managed_skills_directory_is_prepended_only_when_it_exists() {
        let tmp = tempdir().expect("tmp");
        let home = tmp.path();
        let env = EnvOverrides {
            home_dir: Some(home.to_path_buf()),
            ..EnvOverrides::default()
        };

        // Without Magpie nothing changes: the default directories stay exactly as configured.
        let loaded = WorkbeeConfig::load_with_env(&env).expect("load");
        assert_eq!(
            loaded.config.rules.skill_dirs,
            RulesConfig::default().skill_dirs
        );
        assert_eq!(
            loaded.managed_dir,
            Some(home.join(".config/workbee/managed")),
            "the path is reported even when nothing has written it yet"
        );

        let skills = home.join(".config/workbee/managed/skills");
        std::fs::create_dir_all(&skills).expect("mkdir");
        let loaded = WorkbeeConfig::load_with_env(&env).expect("load");
        assert_eq!(loaded.config.rules.skill_dirs[0], skills);
        assert_eq!(
            loaded.config.rules.skill_dirs.len(),
            RulesConfig::default().skill_dirs.len() + 1,
            "the managed directory is added, not substituted"
        );

        // Prepending twice must not duplicate the entry.
        let mut again = loaded.config.rules.clone();
        again.skill_dirs.retain(|dir| dir != &skills);
        assert!(
            again
                .skill_dirs
                .contains(&PathBuf::from("~/.claude/skills"))
        );
    }

    #[test]
    fn the_managed_directory_follows_the_configuration_file() {
        let tmp = tempdir().expect("tmp");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).expect("home");
        let config_path = tmp.path().join("srv/config.toml");
        std::fs::create_dir_all(config_path.parent().expect("parent")).expect("mkdir");
        std::fs::write(
            &config_path,
            "[storage]\ndata_dir = \"/tmp/workbee-data\"\n",
        )
        .expect("write");
        let env = EnvOverrides {
            workbee_config: Some(config_path.clone()),
            home_dir: Some(home),
            ..EnvOverrides::default()
        };
        let loaded = WorkbeeConfig::load_with_env(&env).expect("load");
        assert_eq!(
            loaded.managed_dir,
            Some(tmp.path().join("srv/managed")),
            "an explicit configuration file keeps its managed directory beside it"
        );

        let overridden = EnvOverrides {
            workbee_managed_dir: Some(tmp.path().join("elsewhere")),
            ..env
        };
        let loaded = WorkbeeConfig::load_with_env(&overridden).expect("load");
        assert_eq!(loaded.managed_dir, Some(tmp.path().join("elsewhere")));
    }

    #[test]
    fn a_configuration_with_a_stored_api_key_loads_and_masks_it_in_diagnostics() {
        let tmp = tempdir().expect("tmp");
        let config_path = tmp.path().join("config.toml");
        let key = ["gw", "-test-", "0123456789", "abcdef"].concat();
        std::fs::write(
            &config_path,
            format!(
                "[storage]\ndata_dir = \"/tmp/workbee-data\"\n\
                 [llm]\nbase_url = \"http://127.0.0.1:3425/v1\"\napi_key = \"{key}\"\n"
            ),
        )
        .expect("write");
        let env = EnvOverrides {
            workbee_config: Some(config_path),
            home_dir: Some(tmp.path().to_path_buf()),
            ..EnvOverrides::default()
        };
        let loaded = WorkbeeConfig::load_with_env(&env).expect("load");
        assert!(loaded.config.llm.api_key.is_some());
        // Diagnostics print the loaded configuration, so the key must be masked there too.
        let debugged = format!("{:?}", loaded.config.llm);
        assert!(!debugged.contains(&key), "{debugged}");
        assert!(debugged.contains("<masked, "), "{debugged}");
    }

    #[test]
    fn parser_messages_keep_field_names_but_mask_quoted_values() {
        assert_eq!(
            WorkbeeConfig::redact_quoted_values("invalid type: integer `12345`, expected a string"),
            "invalid type: integer `<redacted>`, expected a string"
        );
        assert_eq!(
            WorkbeeConfig::redact_quoted_values("invalid value: string \"sk-abc\""),
            "invalid value: string \"<redacted>\""
        );
        assert_eq!(
            WorkbeeConfig::redact_quoted_values("unknown field `apikey`, expected `api_key`"),
            "unknown field `apikey`, expected `api_key`"
        );
        assert_eq!(
            WorkbeeConfig::redact_quoted_values("unterminated `quote"),
            "unterminated `quote"
        );
    }

    #[test]
    fn malformed_api_key_lines_never_reprint_the_key_in_load_errors() {
        let key = ["gw", "-secret-", "0123456789", "abcdef"].concat();
        let broken = [
            format!("api_key = [\"{key}\"]"),
            format!("api_key = \"{key}"),
            format!("api_key = {key}"),
            // An all-digit key left unquoted parses as an integer, and the type error quotes it.
            "api_key = 98765432109876".to_string(),
            "api_key = 98765.4321".to_string(),
        ];
        let tmp = tempdir().expect("tmp");
        let config_path = tmp.path().join("config.toml");
        for line in broken {
            for section in ["[llm]", "[llm.profiles.editor]"] {
                let raw = if section == "[llm]" {
                    format!("[llm]\nbase_url = \"http://127.0.0.1:3425/v1\"\n{line}\n")
                } else {
                    format!("[llm]\nbase_url = \"http://127.0.0.1:3425/v1\"\n{section}\n{line}\n")
                };
                std::fs::write(&config_path, raw).expect("write");
                let env = EnvOverrides {
                    workbee_config: Some(config_path.clone()),
                    home_dir: Some(tmp.path().to_path_buf()),
                    ..EnvOverrides::default()
                };
                let err = WorkbeeConfig::load_with_env(&env).expect_err("malformed TOML fails");
                let message = err.to_string();
                assert!(!message.contains(&key), "{section}: {message}");
                assert!(!message.contains("98765"), "{section}: {message}");
                assert!(message.contains("line"), "location is kept: {message}");
            }
        }
    }

    #[test]
    fn acp_section_defaults_to_read_only_and_parses_overrides() {
        assert_eq!(WorkbeeConfig::default().acp, AcpConfig::default());
        // Fail-closed: an ACP session starts read-only unless the operator opts out.
        assert!(AcpConfig::default().default_read_only);
        assert!(!AcpConfig::default().require_read_only);
        assert!(AcpConfig::default().effective_default_read_only());
        assert!(!AcpConfig::default().effective_require_read_only());
        assert_eq!(AcpConfig::default().default_profile, None);
        assert_eq!(AcpConfig::default().max_profile, None);
        assert!(AcpConfig::default().scope_to_cwd);
        assert!(AcpConfig::default().keep_worktree);
        assert!(AcpConfig::default().reuse_linked_worktree);
        assert!(AcpConfig::default().images_enabled);
        assert_eq!(AcpConfig::default().max_images_per_turn, 4);
        assert_eq!(AcpConfig::default().max_image_bytes, 5_242_880);
        // A steer must not truncate the long task it interrupted down to carry_prompt_chars.
        assert_eq!(AcpConfig::default().carry_prompt_chars, 2_000);
        assert_eq!(AcpConfig::default().carry_last_prompt_chars, 16_000);

        let parsed: WorkbeeConfig = toml::from_str(
            "[acp]\nrequire_read_only = true\nscope_to_cwd = false\nkeep_worktree = false\n\
             reuse_linked_worktree = false\nimages_enabled = false\n\
             max_images_per_turn = 1\nmax_image_bytes = 1024\n",
        )
        .expect("parse");
        assert_eq!(
            parsed.acp,
            AcpConfig {
                require_read_only: true,
                scope_to_cwd: false,
                keep_worktree: false,
                reuse_linked_worktree: false,
                images_enabled: false,
                max_images_per_turn: 1,
                max_image_bytes: 1024,
                ..Default::default()
            }
        );
        assert!(toml::from_str::<WorkbeeConfig>("[acp]\nmax_profile = \"admin\"\n").is_err());
        assert!(toml::from_str::<WorkbeeConfig>("[acp]\ndefault_read_only = \"yes\"\n").is_err());
    }

    #[test]
    fn a_configuration_without_carry_last_prompt_chars_still_keeps_long_prompts() {
        // A config.toml written before the key existed keeps parsing and resolves to the
        // generous newest-prompt budget, so an interrupted task stays readable in the next turn.
        let legacy: WorkbeeConfig =
            toml::from_str("[acp]\ncarry_turns = 2\ncarry_prompt_chars = 1500\n").expect("parse");
        assert_eq!(legacy.acp.carry_turns, 2);
        assert_eq!(legacy.acp.carry_prompt_chars, 1_500);
        assert_eq!(
            legacy.acp.carry_last_prompt_chars,
            AcpConfig::default().carry_last_prompt_chars
        );
        assert!(legacy.acp.carry_last_prompt_chars >= 16_000);

        let explicit: WorkbeeConfig =
            toml::from_str("[acp]\ncarry_last_prompt_chars = 24000\n").expect("parse");
        assert_eq!(explicit.acp.carry_last_prompt_chars, 24_000);
        assert_eq!(explicit.acp.carry_prompt_chars, 2_000);
    }

    #[test]
    fn acp_legacy_profile_keys_still_map_onto_the_read_only_switch() {
        // An old config keeps working: the legacy profile keys fold into the unified switch and
        // the operator gets a deprecation warning.
        let legacy: WorkbeeConfig =
            toml::from_str("[acp]\ndefault_profile = \"editor\"\nmax_profile = \"editor\"\n")
                .expect("parse legacy acp keys");
        assert!(!legacy.acp.effective_default_read_only());
        assert!(!legacy.acp.effective_require_read_only());
        assert_eq!(
            legacy.acp.deprecated_keys(),
            vec!["[acp].default_profile", "[acp].max_profile"]
        );
        let warnings = legacy.deprecation_warnings();
        assert!(
            warnings.iter().any(|w| w.contains("[acp].default_profile")),
            "{warnings:?}"
        );

        let legacy_scout: WorkbeeConfig =
            toml::from_str("[acp]\ndefault_profile = \"scout\"\nmax_profile = \"verifier\"\n")
                .expect("parse legacy read-only acp keys");
        assert!(legacy_scout.acp.effective_default_read_only());
        assert!(legacy_scout.acp.effective_require_read_only());

        // A read-only requirement with a read-write default cannot start.
        let contradictory: WorkbeeConfig =
            toml::from_str("[acp]\ndefault_read_only = false\nrequire_read_only = true\n")
                .expect("parse");
        let err = contradictory
            .validate()
            .expect_err("read-write default under require_read_only must fail");
        let message = err.to_string();
        assert!(message.contains("require_read_only"), "{message}");
        assert!(message.contains("default_read_only"), "{message}");

        // The legacy read-only ceiling enforces the same rule.
        let legacy_contradiction: WorkbeeConfig =
            toml::from_str("[acp]\ndefault_read_only = false\nmax_profile = \"scout\"\n")
                .expect("parse");
        assert!(
            legacy_contradiction.validate().is_err(),
            "a read-only ceiling must refuse a read-write default"
        );
        let compatible: WorkbeeConfig =
            toml::from_str("[acp]\ndefault_read_only = true\nrequire_read_only = true\n")
                .expect("parse");
        assert!(compatible.validate().is_ok());
    }

    #[test]
    fn acp_image_limits_accept_zero_as_a_hard_off_switch() {
        let parsed: WorkbeeConfig =
            toml::from_str("[acp]\nmax_images_per_turn = 0\nmax_image_bytes = 0\n")
                .expect("zero limits parse");
        assert_eq!(parsed.acp.max_images_per_turn, 0);
        assert_eq!(parsed.acp.max_image_bytes, 0);
        assert!(parsed.acp.images_enabled);

        assert!(is_allowed_image_mime("image/png"));
        assert!(is_allowed_image_mime("IMAGE/JPEG"));
        assert!(is_allowed_image_mime("image/webp"));
        assert!(is_allowed_image_mime("image/gif"));
        assert!(!is_allowed_image_mime("image/svg+xml"));
        assert_eq!(
            image_summary("image/png", 1_234, &"a".repeat(64)),
            "[image: image/png, 1234 bytes, sha256:aaaaaaaaaaaa]"
        );
        assert_eq!(
            image_placeholder("MIME type not allowed: image/svg+xml"),
            "[image omitted: MIME type not allowed: image/svg+xml]"
        );
    }

    #[test]
    fn allow_loopback_defaults_false_parses_and_derives_network_access() {
        use crate::policy::NetworkAccess;

        let default = PermissionsConfig::default();
        assert!(!default.allow_loopback);
        assert_eq!(default.network_access(), NetworkAccess::Deny);

        let loopback = toml::from_str::<WorkbeeConfig>("[permissions]\nallow_loopback = true\n")
            .expect("parse loopback")
            .permissions;
        assert!(loopback.allow_loopback);
        assert!(!loopback.allow_network);
        assert_eq!(loopback.network_access(), NetworkAccess::Loopback);

        let full = toml::from_str::<WorkbeeConfig>(
            "[permissions]\nallow_network = true\nallow_loopback = true\n",
        )
        .expect("parse full wins over loopback")
        .permissions;
        assert_eq!(full.network_access(), NetworkAccess::Full);

        let full_only = toml::from_str::<WorkbeeConfig>("[permissions]\nallow_network = true\n")
            .expect("parse full only")
            .permissions;
        assert_eq!(full_only.network_access(), NetworkAccess::Full);
    }

    #[test]
    fn defaults_are_practical_and_configurable() {
        let cfg = WorkbeeConfig::default();
        assert_eq!(cfg.limits.max_io_concurrency, 32);
        assert_eq!(cfg.limits.max_exec_concurrency, 8);
        assert!((cfg.limits.min_free_ram_ratio - 0.20).abs() < f64::EPSILON);
        assert_eq!(cfg.limits.default_max_steps, 128);
        assert_eq!(cfg.limits.scout_max_steps, None);
        assert_eq!(cfg.limits.default_timeout_secs, 600);
        assert_eq!(cfg.limits.preset_timeout_secs, 300);
        assert_eq!(cfg.limits.stall_timeout_secs, 1_800);
        assert_eq!(cfg.limits.timeout_wrapup_reserve_secs, 30);
        assert_eq!(cfg.limits.max_context_tokens, 128_000);

        assert_eq!(cfg.rules.rules_file, PathBuf::from(".workbee/RULES.md"));
        assert_eq!(cfg.rules.rules_max_tokens, 1_500);
        assert!(!cfg.rules.fallback_agents_md);
        assert_eq!(cfg.rules.max_explicit_skills, 8);

        assert!(cfg.permissions.allow_non_git_editor);
        assert!(cfg.permissions.allow_in_place_editor);
        assert!(!cfg.permissions.allow_protected_branch_in_place);
        assert!(cfg.permissions.reuse_linked_worktree);
        assert!(cfg.permissions.default_editor_scope_to_cwd);
        assert!(!cfg.permissions.allow_network);
        assert!(!cfg.permissions.allow_loopback);
        assert!(!cfg.permissions.search_tools_consumes_step);
        assert_eq!(cfg.permissions.max_consecutive_policy_denies, 5);
        assert!(cfg.permissions.allow_publish_pr);
        assert!(!cfg.permissions.mcp_allow_publish_pr_default);
        assert!(cfg.permissions.acp_allow_publish_pr_default);

        assert_eq!(cfg.code_mode.memory_limit_mb, 64);
        assert_eq!(cfg.code_mode.max_script_bytes, 65_536);
        assert_eq!(cfg.code_mode.max_host_calls, 64);
        assert_eq!(cfg.code_mode.timeout_secs, 60);
        assert_eq!(cfg.code_mode.max_search_results, 16);
        assert_eq!(
            cfg.code_mode.spill_threshold_bytes,
            crate::spill::DEFAULT_SPILL_THRESHOLD_BYTES
        );
        assert_eq!(
            cfg.code_mode.spill_preview_lines,
            crate::spill::DEFAULT_PREVIEW_LINES
        );
        assert_eq!(cfg.code_mode.spill_read_max_lines, 400);

        assert_eq!(cfg.guardrails.loop_breaker_threshold, 4);
        assert_eq!(cfg.guardrails.noop_threshold, 3);
        assert_eq!(cfg.guardrails.max_compactions, 0);
        assert_eq!(cfg.guardrails.max_consecutive_preset_denies, 5);
        assert_eq!(cfg.compaction, CompactionConfig::default());
        assert_eq!(cfg.compaction.mode, CompactionMode::Hybrid);
        assert_eq!(
            cfg.max_compactions(),
            0,
            "compaction is unlimited by default"
        );

        assert_eq!(cfg.storage.on_missing_data_dir, MissingDataDirPolicy::Fail);
        assert!(cfg.storage.share_build_caches);
        assert_eq!(
            cfg.storage.retention.transcripts_mode,
            TranscriptsMode::FailuresOnly
        );
        assert_eq!(cfg.storage.retention.transcripts_max_mb, 50);
        assert_eq!(cfg.storage.retention.transcripts_max_days, 7);
        assert_eq!(cfg.storage.retention.telemetry_max_mb, 10);
        assert_eq!(cfg.storage.retention.telemetry_max_backups, 1);
        assert_eq!(cfg.storage.retention.stale_worktree_ttl_mins, 60);

        assert_eq!(cfg.budgets, BudgetsConfig::default());
        assert_eq!(cfg.budgets.quick.max_steps, None);
        assert_eq!(cfg.budgets.standard.timeout_secs, None);
        assert_eq!(cfg.budgets.deep.max_context_tokens, None);
    }

    #[test]
    fn allow_publish_pr_defaults_differ_per_transport_and_the_ceiling_only_narrows() {
        let permissions = PermissionsConfig::default();
        // MCP defaults off, ACP defaults on; an explicit request is honoured under the ceiling.
        assert!(!permissions.mcp_allow_publish_pr(None));
        assert!(permissions.mcp_allow_publish_pr(Some(true)));
        assert!(!permissions.mcp_allow_publish_pr(Some(false)));
        assert!(permissions.acp_allow_publish_pr(None));
        assert!(!permissions.acp_allow_publish_pr(Some(false)));

        // The ceiling wins over every request and every transport default.
        let capped = PermissionsConfig {
            allow_publish_pr: false,
            ..Default::default()
        };
        assert!(!capped.mcp_allow_publish_pr(Some(true)));
        assert!(!capped.acp_allow_publish_pr(Some(true)));
        assert!(!capped.acp_allow_publish_pr(None));

        let parsed: WorkbeeConfig = toml::from_str(
            "[permissions]\nallow_publish_pr = false\nmcp_allow_publish_pr_default = true\n\
             acp_allow_publish_pr_default = false\n",
        )
        .expect("parse");
        assert!(!parsed.permissions.allow_publish_pr);
        assert!(parsed.permissions.mcp_allow_publish_pr_default);
        assert!(!parsed.permissions.acp_allow_publish_pr_default);
    }

    #[test]
    fn data_dir_precedence_env_over_config_over_default() {
        let tmp = tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let config_dir = home.join(".config/workbee");
        std::fs::create_dir_all(&config_dir).expect("mkdir config");

        let default_cfg = config_dir.join("config.toml");
        std::fs::write(
            &default_cfg,
            r#"
[storage]
data_dir = "/custom/from-default-config"
"#,
        )
        .expect("write default config");

        let custom_cfg = tmp.path().join("custom.toml");
        std::fs::write(
            &custom_cfg,
            r#"
[storage]
data_dir = "/custom/from-workbee-config"
on_missing_data_dir = "fallback_tmp"
"#,
        )
        .expect("write custom config");

        // 1. WORKBEE_DATA_DIR wins over everything.
        let env1 = EnvOverrides {
            workbee_data_dir: Some(PathBuf::from("/custom/from-env")),
            workbee_config: Some(custom_cfg.clone()),
            home_dir: Some(home.clone()),
            ..EnvOverrides::default()
        };
        let loaded1 = WorkbeeConfig::load_with_env(&env1).expect("load1");
        assert_eq!(loaded1.raw_data_dir, PathBuf::from("/custom/from-env"));
        assert_eq!(
            loaded1.config.storage.on_missing_data_dir,
            MissingDataDirPolicy::FallbackTmp
        );

        // 2. WORKBEE_CONFIG wins over ~/.config/workbee/config.toml.
        let env2 = EnvOverrides {
            workbee_data_dir: None,
            workbee_config: Some(custom_cfg),
            home_dir: Some(home.clone()),
            ..EnvOverrides::default()
        };
        let loaded2 = WorkbeeConfig::load_with_env(&env2).expect("load2");
        assert_eq!(
            loaded2.raw_data_dir,
            PathBuf::from("/custom/from-workbee-config")
        );

        // 3. ~/.config/workbee/config.toml wins over ~/.workbee.
        let env3 = EnvOverrides {
            workbee_data_dir: None,
            workbee_config: None,
            home_dir: Some(home.clone()),
            ..EnvOverrides::default()
        };
        let loaded3 = WorkbeeConfig::load_with_env(&env3).expect("load3");
        assert_eq!(
            loaded3.raw_data_dir,
            PathBuf::from("/custom/from-default-config")
        );

        // 4. Missing config file falls back to ~/.workbee with all defaults.
        let empty_home = tmp.path().join("empty_home");
        let env4 = EnvOverrides {
            workbee_data_dir: None,
            workbee_config: None,
            home_dir: Some(empty_home.clone()),
            ..EnvOverrides::default()
        };
        let loaded4 = WorkbeeConfig::load_with_env(&env4).expect("load4");
        assert_eq!(loaded4.raw_data_dir, empty_home.join(".workbee"));
        assert_eq!(loaded4.config, WorkbeeConfig::default());
    }

    #[test]
    fn limits_clamp_respects_profile_ceiling() {
        let limits = LimitsConfig::default();
        // One ceiling serves every worker; a client may narrow it but never widen it.
        assert_eq!(limits.clamp_max_steps(PolicyProfile::Scout, Some(500)), 128);
        assert_eq!(limits.clamp_max_steps(PolicyProfile::Scout, Some(96)), 96);
        assert_eq!(limits.clamp_max_steps(PolicyProfile::Scout, Some(4)), 4);
        assert_eq!(
            limits.clamp_max_steps(PolicyProfile::Editor, Some(100)),
            100
        );
        assert_eq!(
            limits.clamp_max_steps(PolicyProfile::Editor, Some(1_000)),
            128
        );
        assert_eq!(limits.clamp_max_steps(PolicyProfile::Editor, None), 128);
        assert_eq!(
            limits.clamp_max_steps(PolicyProfile::Editor, Some(0)),
            128,
            "a client asking for unlimited never widens a finite ceiling"
        );
        assert_eq!(limits.clamp_timeout_secs(Some(999)), 600);
        assert_eq!(limits.clamp_context_tokens(Some(256_000)), 128_000);

        let unlimited = LimitsConfig {
            default_max_steps: 0,
            scout_max_steps: Some(0),
            ..LimitsConfig::default()
        };
        assert_eq!(unlimited.max_steps_for(PolicyProfile::Editor), 0);
        assert_eq!(
            unlimited.step_limit_for(PolicyProfile::Scout),
            StepLimit::Unlimited
        );
        assert_eq!(unlimited.clamp_max_steps(PolicyProfile::Editor, None), 0);
        assert_eq!(
            unlimited.clamp_max_steps(PolicyProfile::Editor, Some(40)),
            40
        );
    }

    #[test]
    fn step_ceilings_accept_zero_and_unlimited_text() {
        let cfg: WorkbeeConfig =
            toml::from_str("[limits]\ndefault_max_steps = \"unlimited\"\nscout_max_steps = 0\n")
                .expect("parse unlimited step ceilings");
        assert_eq!(cfg.limits.default_max_steps, 0);
        assert_eq!(cfg.limits.scout_max_steps, Some(0));
        assert!(!StepLimit::from_raw(cfg.limits.default_max_steps).reached(10_000));

        let bounded: WorkbeeConfig = toml::from_str("[limits]\ndefault_max_steps = 96\n")
            .expect("parse bounded step ceiling");
        assert_eq!(bounded.limits.default_max_steps, 96);

        // Budget overrides accept the same spellings.
        let budgets: WorkbeeConfig = toml::from_str(
            "[limits]\ndefault_max_steps = 12\n[budgets.deep]\nmax_steps = \"unlimited\"\n",
        )
        .expect("parse unlimited budget steps");
        assert_eq!(budgets.budgets.deep.max_steps, Some(0));
        budgets
            .validate()
            .expect("unlimited budget steps are valid");

        assert!(
            toml::from_str::<WorkbeeConfig>("[limits]\ndefault_max_steps = -1\n").is_err(),
            "negative ceilings are rejected"
        );
        assert!(
            toml::from_str::<WorkbeeConfig>("[limits]\ndefault_max_steps = \"many\"\n").is_err(),
            "unknown words are rejected"
        );
    }

    #[test]
    fn compaction_defaults_are_a_hybrid_three_layer_flow_with_an_unlimited_ceiling() {
        let compaction = CompactionConfig::default();
        assert_eq!(compaction.mode, CompactionMode::Hybrid);
        assert!((compaction.prune_trigger_ratio - 0.65).abs() < f64::EPSILON);
        assert!((compaction.compact_trigger_ratio - 0.78).abs() < f64::EPSILON);
        assert_eq!(
            compaction.keep_recent_turns, 2,
            "two verbatim turns are working memory; the rest is cold write traffic"
        );
        assert!((compaction.tail_budget_ratio - 0.12).abs() < f64::EPSILON);
        assert_eq!(
            compaction.max_tail_tokens, DEFAULT_MAX_TAIL_TOKENS,
            "an absolute cap keeps the tail from growing with the window"
        );
        assert_eq!(compaction.max_compactions, 0, "0 compactions is unlimited");
        assert!((compaction.min_reclaim_ratio - 0.15).abs() < f64::EPSILON);
        assert_eq!(
            compaction.min_prune_reclaim_tokens, 4_096,
            "a prune that frees less than this is deferred instead of invalidating the cache"
        );
        assert_eq!(WorkbeeConfig::default().max_compactions(), 0);
    }

    #[test]
    fn a_compaction_block_written_before_the_prune_threshold_still_resolves() {
        let legacy: WorkbeeConfig = toml::from_str("[compaction]\nprune_trigger_ratio = 0.6\n")
            .expect("parse a block written before min_prune_reclaim_tokens existed");
        assert_eq!(
            legacy.compaction.min_prune_reclaim_tokens,
            DEFAULT_MIN_PRUNE_RECLAIM_TOKENS
        );
        legacy.validate().expect("the legacy block stays valid");

        let opted_out: WorkbeeConfig =
            toml::from_str("[compaction]\nmin_prune_reclaim_tokens = 0\n")
                .expect("parse the per-turn opt-out");
        assert_eq!(opted_out.compaction.min_prune_reclaim_tokens, 0);
        opted_out
            .validate()
            .expect("0 prunes whatever is reclaimable on every turn");
    }

    #[test]
    fn a_compaction_block_written_before_the_tail_cap_still_resolves() {
        let legacy: WorkbeeConfig =
            toml::from_str("[compaction]\nkeep_recent_turns = 6\ntail_budget_ratio = 0.30\n")
                .expect("parse a block written before max_tail_tokens existed");
        assert_eq!(
            legacy.compaction.max_tail_tokens, DEFAULT_MAX_TAIL_TOKENS,
            "a block without the key resolves to the default cap"
        );
        legacy.validate().expect("the legacy block stays valid");
        assert_eq!(
            legacy.compaction.tail_budget_tokens(128_000),
            u64::from(DEFAULT_MAX_TAIL_TOKENS),
            "the 30% tail of a 128K window is capped instead of kept"
        );

        let uncapped: WorkbeeConfig = toml::from_str("[compaction]\nmax_tail_tokens = 0\n")
            .expect("parse the opt-out of the absolute cap");
        assert_eq!(uncapped.compaction.max_tail_tokens, 0);
        uncapped
            .validate()
            .expect("0 leaves the ratio as the only bound of the tail");
        assert_eq!(
            uncapped.compaction.tail_budget_tokens(128_000),
            15_360,
            "without the cap the ratio share is the whole budget"
        );
    }

    #[test]
    fn the_tail_budget_is_the_tighter_of_the_ratio_share_and_the_absolute_cap() {
        let compaction = CompactionConfig::default();
        assert_eq!(
            compaction.tail_budget_tokens(130_000),
            15_600,
            "on a 130K window the 12% share is the binding bound"
        );
        assert_eq!(
            compaction.tail_budget_tokens(300_000),
            u64::from(DEFAULT_MAX_TAIL_TOKENS),
            "a wider window must not carry a wider verbatim tail"
        );
        assert_eq!(
            compaction.tail_budget_tokens(1_000_000),
            u64::from(DEFAULT_MAX_TAIL_TOKENS)
        );
        assert_eq!(
            compaction.tail_budget_tokens(32_000),
            3_840,
            "a narrow window stays bound by the ratio share"
        );
    }

    #[test]
    fn compaction_thresholds_scale_with_128k_300k_and_1m_context_windows() {
        let compaction = CompactionConfig::default();
        let cases = [
            (128_000, 83_200, 99_840),
            (300_000, 195_000, 234_000),
            (1_000_000, 650_000, 780_000),
        ];
        for (ceiling, prune, compact) in cases {
            assert_eq!(
                compaction.tokens_at(ceiling, compaction.prune_trigger_ratio),
                prune
            );
            assert_eq!(
                compaction.tokens_at(ceiling, compaction.compact_trigger_ratio),
                compact
            );
            assert!(prune < compact && compact < ceiling as u64, "{ceiling}");
        }
    }

    #[test]
    fn compaction_modes_parse_and_invalid_ratios_fail_closed() {
        for (text, mode) in [
            ("hybrid", CompactionMode::Hybrid),
            ("llm_summary", CompactionMode::LlmSummary),
            ("heuristic", CompactionMode::Heuristic),
        ] {
            let cfg: WorkbeeConfig =
                toml::from_str(&format!("[compaction]\nmode = \"{text}\"\n")).expect("parse mode");
            assert_eq!(cfg.compaction.mode, mode);
            cfg.validate().expect("mode is valid");
        }

        for bad in [
            "[compaction]\nprune_trigger_ratio = 1.0\n",
            "[compaction]\ncompact_trigger_ratio = 0.0\n",
            "[compaction]\nmin_reclaim_ratio = 1.5\n",
            "[compaction]\nprune_trigger_ratio = 0.80\n",
            "[compaction]\nkeep_recent_turns = 0\n",
        ] {
            let cfg: WorkbeeConfig = toml::from_str(bad).expect("parses as a number");
            assert!(cfg.validate().is_err(), "{bad}");
        }
    }

    #[test]
    fn compaction_ceiling_is_the_tighter_of_the_canonical_and_legacy_keys() {
        let both = |compaction: u32, legacy: u32| {
            let mut cfg = WorkbeeConfig::default();
            cfg.compaction.max_compactions = compaction;
            cfg.guardrails.max_compactions = legacy;
            cfg.max_compactions()
        };
        assert_eq!(both(0, 0), 0, "unlimited only when neither bounds it");
        assert_eq!(both(4, 0), 4);
        assert_eq!(both(0, 16), 16, "a legacy bound keeps working");
        assert_eq!(both(4, 16), 4, "the tighter bound wins");
    }

    #[test]
    fn the_stall_watchdog_defaults_to_thirty_minutes_and_can_be_disabled() {
        assert_eq!(WorkbeeConfig::default().limits.stall_timeout_secs, 1_800);
        let cfg: WorkbeeConfig =
            toml::from_str("[limits]\nstall_timeout_secs = 0\n").expect("parse disabled watchdog");
        assert_eq!(cfg.limits.stall_timeout_secs, 0);
        cfg.validate().expect("0 disables the watchdog");
    }

    #[test]
    fn the_env_override_raises_the_context_ceiling_and_rejects_zero() {
        let tmp = tempdir().expect("tempdir");
        let env = EnvOverrides {
            home_dir: Some(tmp.path().join("home")),
            max_context_tokens: Some(300_000),
            ..EnvOverrides::default()
        };
        let loaded = WorkbeeConfig::load_with_env(&env).expect("load");
        assert_eq!(loaded.config.limits.max_context_tokens, 300_000);
        assert_eq!(loaded.env_overrides, [ENV_WORKBEE_MAX_CONTEXT_TOKENS]);
        assert_eq!(
            loaded
                .config
                .budget_limits(PolicyProfile::Editor, Budget::Quick)
                .max_context_tokens,
            300_000,
            "a quick budget must not shrink an explicit 300K window"
        );

        let zero = EnvOverrides {
            home_dir: Some(tmp.path().join("home")),
            max_context_tokens: Some(0),
            ..EnvOverrides::default()
        };
        let err = WorkbeeConfig::load_with_env(&zero).expect_err("zero must fail");
        assert!(
            err.to_string().contains(ENV_WORKBEE_MAX_CONTEXT_TOKENS),
            "{err}"
        );
    }

    #[test]
    fn a_profile_context_window_overrides_the_global_limit() {
        let zero: WorkbeeConfig = toml::from_str("[llm.profiles.scout]\nmax_context_tokens = 0\n")
            .expect("parse zero per-profile window");
        let err = zero
            .validate()
            .expect_err("zero per-profile window must fail");
        assert!(
            err.to_string()
                .contains("[llm.profiles.scout].max_context_tokens"),
            "{err}"
        );

        let cfg: WorkbeeConfig =
            toml::from_str("[llm.profiles.editor]\nmax_context_tokens = 300_000\n")
                .expect("parse per-profile window");
        cfg.validate().expect("valid");
        assert_eq!(cfg.context_token_ceiling(PolicyProfile::Editor), 300_000);
        assert_eq!(
            cfg.context_token_ceiling(PolicyProfile::Scout),
            128_000,
            "profiles without an override keep the global ceiling"
        );
        assert_eq!(
            cfg.budget_limits(PolicyProfile::Editor, Budget::Standard)
                .max_context_tokens,
            300_000
        );
    }

    #[test]
    fn presets_allow_is_unified_and_legacy_keys_merge_with_a_warning() {
        // 1. The new key on its own is used as written and warns about nothing.
        let unified: WorkbeeConfig =
            toml::from_str("[presets]\nallow = [\"rg\", \"cargo test\"]\n").expect("parse allow");
        assert_eq!(unified.presets.effective_allow(), vec!["rg", "cargo test"]);
        assert!(unified.presets.deprecated_keys().is_empty());
        assert!(unified.deprecation_warnings().is_empty());

        // 4. Neither key falls back to the built-in unified default.
        let defaults = WorkbeeConfig::default();
        let allow = defaults.presets.effective_allow();
        assert_eq!(allow.len(), DEFAULT_PRESET_ALLOW.len());
        for expected in [
            "rg",
            "git diff",
            "git commit",
            "fd",
            "cargo test",
            "cargo fmt",
            "make",
        ] {
            assert!(allow.iter().any(|entry| entry == expected), "{expected}");
        }
        assert!(allow.iter().all(|entry| !entry.trim().is_empty()));
        assert!(defaults.presets.deprecated_keys().is_empty());

        // 2. Legacy keys only: every provided list merges and deduplicates.
        let legacy: WorkbeeConfig = toml::from_str(
            "[presets]\nscout = [\"rg\"]\neditor = [\"cargo test\", \"rg\"]\n\
             verifier = [\"bun test\"]\n",
        )
        .expect("parse legacy presets");
        assert_eq!(
            legacy.presets.effective_allow(),
            vec!["rg", "bun test", "cargo test"]
        );
        assert_eq!(
            legacy.presets.deprecated_keys(),
            vec!["[presets].scout", "[presets].verifier", "[presets].editor"]
        );
        let warnings = legacy.deprecation_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("[presets].scout"), "{warnings:?}");
        assert!(warnings[0].contains("[presets].allow"), "{warnings:?}");

        // 3. Mixing the new key with a legacy one keeps the union.
        let mixed: WorkbeeConfig =
            toml::from_str("[presets]\nallow = [\"make\"]\nscout = [\"rg\"]\n")
                .expect("parse mixed presets");
        assert_eq!(mixed.presets.effective_allow(), vec!["make", "rg"]);
        assert_eq!(mixed.presets.deprecated_keys(), vec!["[presets].scout"]);
        assert_eq!(mixed.deprecation_warnings().len(), 1);

        // The table stays closed: unknown keys are still a parse error.
        assert!(toml::from_str::<WorkbeeConfig>("[presets]\nadmin = [\"rm\"]\n").is_err());
        assert!(toml::from_str::<WorkbeeConfig>("[presets]\nallow_shell = \"yes\"\n").is_err());
    }

    #[test]
    fn scout_max_steps_is_a_deprecated_override_for_read_only_workers() {
        let defaults = LimitsConfig::default();
        assert_eq!(defaults.max_steps_for(PolicyProfile::Scout), 128);
        assert_eq!(defaults.max_steps_for(PolicyProfile::Editor), 128);
        assert_eq!(defaults.max_steps_for(PolicyProfile::Verifier), 128);

        let legacy: WorkbeeConfig =
            toml::from_str("[limits]\nscout_max_steps = 96\n").expect("parse");
        assert_eq!(legacy.limits.scout_max_steps, Some(96));
        assert_eq!(legacy.limits.max_steps_for(PolicyProfile::Scout), 96);
        assert_eq!(legacy.limits.max_steps_for(PolicyProfile::Verifier), 96);
        assert_eq!(legacy.limits.max_steps_for(PolicyProfile::Editor), 128);
        assert!(
            legacy
                .deprecation_warnings()
                .iter()
                .any(|warning| warning.contains("[limits].scout_max_steps"))
        );
    }

    #[test]
    fn readonly_presets_match_inspection_commands_by_name() {
        for preset in [
            "rg",
            "git status",
            "git diff",
            "git log",
            "git rev-parse",
            "git log --oneline",
            "ls",
            "cat",
            "fd",
        ] {
            assert!(
                PresetsConfig::is_readonly_preset(preset),
                "{preset} must be classified read-only"
            );
        }
        for preset in [
            "cargo test",
            "cargo fmt",
            "git add",
            "git commit",
            "make",
            "npm run",
            "rgx",
            "catapult",
            "",
            "   ",
        ] {
            assert!(
                !PresetsConfig::is_readonly_preset(preset),
                "{preset} must stay on the invalidating path"
            );
        }
        assert!(
            PresetsConfig::is_readonly_preset("  git status  "),
            "surrounding whitespace must not change the classification"
        );
    }

    #[test]
    fn config_without_budgets_section_keeps_builtin_budgets() {
        let raw = r#"
[limits]
default_max_steps = 9
[presets]
editor = ["cargo fmt"]
"#;
        let cfg: WorkbeeConfig = toml::from_str(raw).expect("parse legacy config");

        assert_eq!(cfg.limits.default_max_steps, 9);
        assert_eq!(
            cfg.limits.preset_timeout_secs, 300,
            "configs written before preset_timeout_secs existed keep loading"
        );
        assert_eq!(cfg.budgets, BudgetsConfig::default());
        assert_eq!(
            cfg.budget_limits(PolicyProfile::Editor, Budget::Standard),
            BudgetLimits {
                max_steps: 6,
                timeout_secs: 400,
                max_context_tokens: 128_000,
            },
            "context tokens are not scaled by the budget unless asked"
        );
    }

    #[test]
    fn config_budgets_overrides_apply_and_clamp_to_limits() {
        let raw = r#"
[limits]
default_max_steps = 8
scout_max_steps = 4
[budgets.quick]
max_steps = 2
timeout_secs = 20
[budgets.deep]
max_steps = 64
timeout_secs = 9_000
max_context_tokens = 256_000
"#;
        let cfg: WorkbeeConfig = toml::from_str(raw).expect("parse budgets config");

        assert_eq!(cfg.budgets.quick.max_steps, Some(2));
        assert_eq!(cfg.budgets.quick.timeout_secs, Some(20));
        assert_eq!(cfg.budgets.quick.max_context_tokens, None);
        assert_eq!(cfg.budgets.deep.max_steps, Some(64));

        assert_eq!(
            cfg.budget_limits(PolicyProfile::Editor, Budget::Quick),
            BudgetLimits {
                max_steps: 2,
                timeout_secs: 20,
                max_context_tokens: 128_000,
            }
        );
        // Overrides never exceed the profile ceiling.
        assert_eq!(
            cfg.budget_limits(PolicyProfile::Scout, Budget::Deep),
            BudgetLimits {
                max_steps: 4,
                timeout_secs: 600,
                max_context_tokens: 128_000,
            }
        );
        assert_eq!(
            cfg.budget_limits(PolicyProfile::Editor, Budget::Deep),
            BudgetLimits {
                max_steps: 8,
                timeout_secs: 600,
                max_context_tokens: 128_000,
            }
        );
    }

    #[test]
    fn preset_timeout_secs_parses_and_rejects_zero() {
        let cfg: WorkbeeConfig =
            toml::from_str("[limits]\npreset_timeout_secs = 900\n").expect("parse");
        assert_eq!(cfg.limits.preset_timeout_secs, 900);
        cfg.validate().expect("a positive preset timeout is valid");

        let zero: WorkbeeConfig =
            toml::from_str("[limits]\npreset_timeout_secs = 0\n").expect("parse");
        assert!(
            matches!(zero.validate(), Err(CoreError::Config(msg)) if msg.contains("preset_timeout_secs"))
        );
    }

    #[test]
    fn zero_budget_timeout_or_context_override_fails_to_load() {
        let tmp = tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        for (field, expected) in [
            ("timeout_secs", "[budgets.standard].timeout_secs"),
            (
                "max_context_tokens",
                "[budgets.standard].max_context_tokens",
            ),
        ] {
            let config_path = tmp.path().join(format!("config-{field}.toml"));
            std::fs::write(&config_path, format!("[budgets.standard]\n{field} = 0\n"))
                .expect("write config");

            let env = EnvOverrides {
                workbee_data_dir: None,
                workbee_config: Some(config_path),
                home_dir: Some(home.clone()),
                ..EnvOverrides::default()
            };
            let err = WorkbeeConfig::load_with_env(&env).expect_err("zero override must fail");
            assert!(
                matches!(err, CoreError::Config(_)),
                "expected CoreError::Config, got {err:?}"
            );
            assert!(
                err.to_string().contains(expected),
                "unexpected message: {err}"
            );
        }
    }

    #[test]
    fn a_zero_budget_step_override_means_unlimited_and_loads() {
        let tmp = tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[budgets.standard]\nmax_steps = 0\n").expect("write config");

        let env = EnvOverrides {
            workbee_data_dir: None,
            workbee_config: Some(config_path),
            home_dir: Some(home),
            ..EnvOverrides::default()
        };
        let loaded = WorkbeeConfig::load_with_env(&env).expect("unlimited steps load");
        assert_eq!(loaded.config.budgets.standard.max_steps, Some(0));
        assert_eq!(
            loaded
                .config
                .budget_limits(PolicyProfile::Editor, Budget::Standard)
                .max_steps,
            0,
            "the standard budget now runs without a step ceiling"
        );
    }

    #[test]
    fn worktree_dep_prewarm_defaults_on_with_skip_fallback() {
        let cfg = WorkbeeConfig::default();
        assert!(cfg.worktree.prewarm_deps);
        assert_eq!(cfg.worktree.dep_prewarm_fallback, DepPrewarmFallback::Skip);

        let legacy: WorkbeeConfig = toml::from_str("[limits]\npreset_timeout_secs = 300\n")
            .expect("config without [worktree] parses");
        assert!(legacy.worktree.prewarm_deps);
        assert_eq!(
            legacy.worktree.dep_prewarm_fallback,
            DepPrewarmFallback::Skip
        );
    }

    #[test]
    fn confirm_publish_pr_parses_default_false_and_toml_true() {
        let defaulted: WorkbeeConfig = toml::from_str("").expect("empty config parses");
        assert!(!defaulted.acp.confirm_publish_pr);
        let enabled: WorkbeeConfig =
            toml::from_str("[acp]\nconfirm_publish_pr = true\n").expect("[acp] parses");
        assert!(enabled.acp.confirm_publish_pr);
    }

    #[test]
    fn confirm_publish_pr_env_override_folds_over_toml() {
        assert_eq!(parse_env_bool("1"), Some(true));
        assert_eq!(parse_env_bool("true"), Some(true));
        assert_eq!(parse_env_bool("0"), Some(false));
        assert_eq!(parse_env_bool("maybe"), None);
        // The fold itself lives in `load_with_env`; exercise it without touching the real
        // filesystem by pointing at a config that does not exist (defaults) plus the env.
        let env = EnvOverrides {
            workbee_data_dir: None,
            workbee_config: Some(std::path::PathBuf::from("/nonexistent/workbee.toml")),
            workbee_managed_dir: None,
            home_dir: Some(std::path::PathBuf::from("/fake/home")),
            llm_base_url: None,
            llm_model: None,
            max_context_tokens: None,
            confirm_publish_pr: Some(true),
        };
        let loaded = WorkbeeConfig::load_with_env(&env).expect("defaults plus env loads");
        assert!(loaded.config.acp.confirm_publish_pr);
        assert!(
            loaded
                .env_overrides
                .contains(&ENV_WORKBEE_CONFIRM_PUBLISH_PR)
        );
    }

    #[test]
    fn worktree_dep_prewarm_keys_parse_and_validate() {
        let cfg: WorkbeeConfig =
            toml::from_str("[worktree]\nprewarm_deps = false\ndep_prewarm_fallback = \"copy\"\n")
                .expect("new [worktree] keys parse");
        assert!(!cfg.worktree.prewarm_deps);
        assert_eq!(cfg.worktree.dep_prewarm_fallback, DepPrewarmFallback::Copy);
        cfg.validate().expect("new keys validate");

        let partial: WorkbeeConfig = toml::from_str("[worktree]\nprewarm_deps = false\n")
            .expect("partial [worktree] parses");
        assert!(!partial.worktree.prewarm_deps);
        assert_eq!(
            partial.worktree.dep_prewarm_fallback,
            DepPrewarmFallback::Skip
        );
    }
}
