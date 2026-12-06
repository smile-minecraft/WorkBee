//! Configuration loading and `data_dir` precedence resolution.
//!
//! All fields have deterministic defaults aligned with `.project-doc/workbee-v1-spec.md` §8.1.
//! Missing config files fall back cleanly to defaults.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::PolicyProfile;
use crate::budget::BudgetsConfig;
use crate::error::CoreError;
use crate::llm_config::{
    BrokerSettings, ENV_WORKBEE_LLM_BASE_URL, ENV_WORKBEE_LLM_MODEL, LlmConfig,
};
use crate::mcp_config::McpConfig;

/// Environment variable overriding `storage.data_dir`.
pub const ENV_WORKBEE_DATA_DIR: &str = "WORKBEE_DATA_DIR";

/// Environment variable overriding the default config file path (`~/.config/workbee/config.toml`).
pub const ENV_WORKBEE_CONFIG: &str = "WORKBEE_CONFIG";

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
    pub acp: AcpConfig,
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
    pub default_max_steps: u32,
    pub scout_max_steps: u32,
    pub default_timeout_secs: u64,
    /// Wall-clock ceiling for one `tools.runPreset` command. A run is also cut off by the
    /// session's remaining time, whichever comes first.
    pub preset_timeout_secs: u64,
    pub max_context_tokens: usize,
    /// Tokens (input + output) per UTC day above which new sessions are refused; `None` is
    /// unlimited. Checked at admission, charging each running session (and the new one) today's
    /// average per finished session; running sessions are never stopped, so the first wave of a day
    /// can overshoot by what it spends.
    pub daily_token_budget: Option<u64>,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            max_io_concurrency: 32,
            max_exec_concurrency: 8,
            min_free_ram_ratio: 0.20,
            default_max_steps: 48,
            scout_max_steps: 24,
            default_timeout_secs: 600,
            preset_timeout_secs: 300,
            max_context_tokens: 128_000,
            daily_token_budget: None,
        }
    }
}

impl LimitsConfig {
    /// Returns the configured maximum step ceiling for the given [`PolicyProfile`].
    pub fn max_steps_for(&self, profile: PolicyProfile) -> u32 {
        match profile {
            PolicyProfile::Scout => self.scout_max_steps,
            PolicyProfile::Editor | PolicyProfile::Verifier => self.default_max_steps,
        }
    }

    /// Clamps a requested `max_steps` against the ceiling for `profile`.
    pub fn clamp_max_steps(&self, profile: PolicyProfile, requested: Option<u32>) -> u32 {
        let ceiling = self.max_steps_for(profile);
        match requested {
            Some(val) if val > 0 => val.min(ceiling),
            _ => ceiling,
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

/// Command preset allowlists and sandbox execution options (`[presets]`).
///
/// Every profile's allowlist is configurable in `config.toml`; defaults provide practical
/// read-only and development verification commands out of the box.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PresetsConfig {
    pub scout: Vec<String>,
    pub editor: Vec<String>,
    pub verifier: Vec<String>,
    /// Allow shell entrypoints (`sh`, `bash`, `zsh`, etc.) when explicitly listed in a preset.
    pub allow_shell: bool,
    /// Additional host environment variable names forwarded to sandboxed preset commands.
    pub env_passthrough: Vec<String>,
}

impl Default for PresetsConfig {
    fn default() -> Self {
        Self {
            scout: vec![
                "rg".to_string(),
                "git status".to_string(),
                "git diff".to_string(),
                "git log".to_string(),
                "ls".to_string(),
                "cat".to_string(),
                "head".to_string(),
                "tail".to_string(),
                "wc".to_string(),
            ],
            editor: vec![
                "rg".to_string(),
                "git status".to_string(),
                "git diff".to_string(),
                "git log".to_string(),
                "git add".to_string(),
                "git commit".to_string(),
                "cargo check".to_string(),
                "cargo test".to_string(),
                "cargo clippy".to_string(),
                "cargo fmt".to_string(),
                "bun test".to_string(),
                "bun run".to_string(),
                "npm test".to_string(),
                "npm run".to_string(),
                "pnpm test".to_string(),
                "pnpm run".to_string(),
                "pytest".to_string(),
                "go test".to_string(),
                "make".to_string(),
            ],
            verifier: vec![
                "rg".to_string(),
                "git status".to_string(),
                "git diff".to_string(),
                "git log".to_string(),
                "cargo check".to_string(),
                "cargo test".to_string(),
                "cargo clippy".to_string(),
                "bun test".to_string(),
                "npm test".to_string(),
                "pnpm test".to_string(),
                "pytest".to_string(),
                "go test".to_string(),
            ],
            allow_shell: false,
            env_passthrough: Vec::new(),
        }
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
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            max_consecutive_policy_denies: 5,
            search_tools_consumes_step: false,
            free_search_tools_calls: 8,
        }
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
    /// Byte threshold above which `execute_code` output spills to disk.
    pub spill_threshold_bytes: usize,
    /// Number of head/tail preview lines returned inline when an output spills.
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
            spill_threshold_bytes: 24_576,
            spill_preview_lines: 60,
            spill_read_max_lines: 400,
        }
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
    /// Maximum context compactions allowed per session.
    pub max_compactions: u32,
    /// Consecutive unknown/disallowed preset calls before stopping with `policy_denied`.
    pub max_consecutive_preset_denies: u32,
}

impl Default for GuardrailsConfig {
    fn default() -> Self {
        Self {
            loop_breaker_threshold: 4,
            noop_threshold: 3,
            max_compactions: 16,
            max_consecutive_preset_denies: 5,
        }
    }
}

/// Launch defaults for ACP mode (`[acp]`).
///
/// Generic ACP clients cannot send `_meta.workbee`, so these settings decide what a session
/// starts with. `--default-profile`, `--max-profile`, `--scope-to-cwd`, `--keep-worktree`, and
/// `--reuse-linked-worktree` (and their `WORKBEE_*` environment variables) override the matching
/// key for one registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AcpConfig {
    /// Profile a session starts with when the client names none.
    pub default_profile: PolicyProfile,
    /// Highest profile any session may reach, including through `session/set_config_option`.
    pub max_profile: PolicyProfile,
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
    /// Maximum characters replayed per carried turn result.
    pub carry_result_chars: usize,
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            default_profile: PolicyProfile::Editor,
            max_profile: PolicyProfile::Editor,
            scope_to_cwd: true,
            keep_worktree: true,
            reuse_linked_worktree: true,
            carry_turns: 3,
            carry_prompt_chars: 2_000,
            carry_result_chars: 4_000,
        }
    }
}

/// Injectable environment inputs used for deterministic configuration resolution in tests.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EnvOverrides {
    pub workbee_data_dir: Option<PathBuf>,
    pub workbee_config: Option<PathBuf>,
    pub home_dir: Option<PathBuf>,
    /// `WORKBEE_LLM_BASE_URL`, folded over `[llm] base_url`.
    pub llm_base_url: Option<String>,
    /// `WORKBEE_LLM_MODEL`, folded over `[llm] model`.
    pub llm_model: Option<String>,
}

impl EnvOverrides {
    /// Captures `WORKBEE_DATA_DIR`, `WORKBEE_CONFIG`, and the user's home directory from the process.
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
            home_dir: dirs::home_dir(),
            llm_base_url: non_empty(ENV_WORKBEE_LLM_BASE_URL),
            llm_model: non_empty(ENV_WORKBEE_LLM_MODEL),
        }
    }
}

/// Loaded configuration paired with the resolved (unvalidated) `data_dir` path and source config path.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedConfig {
    pub config: WorkbeeConfig,
    pub config_path: Option<PathBuf>,
    pub raw_data_dir: PathBuf,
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
                    CoreError::Config(format!("failed to parse {}: {err}", path.display()))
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
        config.validate()?;

        let raw_data_dir = resolve_raw_data_dir(&config, env)?;
        if env.workbee_data_dir.is_some() {
            env_overrides.push(ENV_WORKBEE_DATA_DIR);
        }
        Ok(LoadedConfig {
            config,
            config_path,
            raw_data_dir,
            env_overrides,
        })
    }

    /// Checks cross-field rules that the TOML schema cannot express.
    pub fn validate(&self) -> Result<(), CoreError> {
        self.budgets.validate()?;
        self.mcp.validate()?;
        self.llm.validate()?;
        if self.broker.log_level.trim().is_empty() {
            return Err(CoreError::Config(
                "[broker].log_level must not be empty".to_string(),
            ));
        }
        if self.limits.preset_timeout_secs == 0 {
            return Err(CoreError::Config(
                "[limits].preset_timeout_secs must be greater than 0".to_string(),
            ));
        }
        if self.limits.daily_token_budget == Some(0) {
            return Err(CoreError::Config(
                "[limits].daily_token_budget must be greater than 0 (omit it for no limit)"
                    .to_string(),
            ));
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
    fn acp_section_defaults_to_editor_and_parses_overrides() {
        assert_eq!(WorkbeeConfig::default().acp, AcpConfig::default());
        assert_eq!(AcpConfig::default().default_profile, PolicyProfile::Editor);
        assert_eq!(AcpConfig::default().max_profile, PolicyProfile::Editor);
        assert!(AcpConfig::default().scope_to_cwd);
        assert!(AcpConfig::default().keep_worktree);
        assert!(AcpConfig::default().reuse_linked_worktree);

        let parsed: WorkbeeConfig = toml::from_str(
            "[acp]\ndefault_profile = \"scout\"\nscope_to_cwd = false\nkeep_worktree = false\n\
             reuse_linked_worktree = false\n",
        )
        .expect("parse");
        assert_eq!(
            parsed.acp,
            AcpConfig {
                default_profile: PolicyProfile::Scout,
                max_profile: PolicyProfile::Editor,
                scope_to_cwd: false,
                keep_worktree: false,
                reuse_linked_worktree: false,
                ..Default::default()
            }
        );
        assert!(toml::from_str::<WorkbeeConfig>("[acp]\nmax_profile = \"admin\"\n").is_err());
    }

    #[test]
    fn defaults_are_practical_and_configurable() {
        let cfg = WorkbeeConfig::default();
        assert_eq!(cfg.limits.max_io_concurrency, 32);
        assert_eq!(cfg.limits.max_exec_concurrency, 8);
        assert!((cfg.limits.min_free_ram_ratio - 0.20).abs() < f64::EPSILON);
        assert_eq!(cfg.limits.default_max_steps, 48);
        assert_eq!(cfg.limits.scout_max_steps, 24);
        assert_eq!(cfg.limits.default_timeout_secs, 600);
        assert_eq!(cfg.limits.preset_timeout_secs, 300);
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
        assert!(!cfg.permissions.search_tools_consumes_step);
        assert_eq!(cfg.permissions.max_consecutive_policy_denies, 5);

        assert_eq!(cfg.code_mode.memory_limit_mb, 64);
        assert_eq!(cfg.code_mode.max_script_bytes, 65_536);
        assert_eq!(cfg.code_mode.max_host_calls, 64);
        assert_eq!(cfg.code_mode.timeout_secs, 60);
        assert_eq!(cfg.code_mode.max_search_results, 16);
        assert_eq!(cfg.code_mode.spill_threshold_bytes, 24_576);
        assert_eq!(cfg.code_mode.spill_preview_lines, 60);
        assert_eq!(cfg.code_mode.spill_read_max_lines, 400);

        assert_eq!(cfg.guardrails.loop_breaker_threshold, 4);
        assert_eq!(cfg.guardrails.noop_threshold, 3);
        assert_eq!(cfg.guardrails.max_compactions, 16);
        assert_eq!(cfg.guardrails.max_consecutive_preset_denies, 5);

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
        assert_eq!(limits.clamp_max_steps(PolicyProfile::Scout, Some(50)), 24);
        assert_eq!(limits.clamp_max_steps(PolicyProfile::Scout, Some(4)), 4);
        assert_eq!(limits.clamp_max_steps(PolicyProfile::Editor, Some(100)), 48);
        assert_eq!(limits.clamp_timeout_secs(Some(999)), 600);
        assert_eq!(limits.clamp_context_tokens(Some(256_000)), 128_000);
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
                max_context_tokens: 85_334,
            }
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
                max_context_tokens: 42_667,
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
    fn zero_budget_override_fails_to_load() {
        let tmp = tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
[budgets.standard]
max_steps = 0
"#,
        )
        .expect("write config");

        let env = EnvOverrides {
            workbee_data_dir: None,
            workbee_config: Some(config_path),
            home_dir: Some(home),
            ..EnvOverrides::default()
        };
        let err = WorkbeeConfig::load_with_env(&env).expect_err("zero override must fail");
        assert!(
            matches!(err, CoreError::Config(_)),
            "expected CoreError::Config, got {err:?}"
        );
        assert!(
            err.to_string().contains("[budgets.standard].max_steps"),
            "unexpected message: {err}"
        );
    }
}
