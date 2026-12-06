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
            max_io_concurrency: 20,
            max_exec_concurrency: 3,
            min_free_ram_ratio: 0.20,
            default_max_steps: 16,
            scout_max_steps: 10,
            default_timeout_secs: 180,
            preset_timeout_secs: 300,
            max_context_tokens: 32_000,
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
            max_explicit_skills: 2,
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
        }
    }
}

/// Optional command preset allowlists for `editor` and `verifier` profiles (`[presets]`).
///
/// Note: `scout` presets are hardcoded and cannot be expanded via configuration.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PresetsConfig {
    pub editor: Vec<String>,
    pub verifier: Vec<String>,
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
    ///
    /// Only applies to `editor` sessions whose `cwd` is a linked worktree (`.git` is a file) on an
    /// attached, non-protected branch. Off by default: the session then always gets its own
    /// worktree under `<data_dir>/worktrees/`.
    pub reuse_linked_worktree: bool,
    /// Earlier turns of the same ACP session replayed (prompt + result) into a new turn, so a
    /// follow-up question has context. `0` makes every turn independent.
    pub carry_turns: usize,
}

impl Default for AcpConfig {
    fn default() -> Self {
        Self {
            default_profile: PolicyProfile::Scout,
            max_profile: PolicyProfile::Editor,
            scope_to_cwd: false,
            keep_worktree: false,
            reuse_linked_worktree: false,
            carry_turns: 3,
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
    fn acp_section_defaults_to_fail_closed_scout_and_parses_overrides() {
        assert_eq!(WorkbeeConfig::default().acp, AcpConfig::default());
        assert_eq!(AcpConfig::default().default_profile, PolicyProfile::Scout);
        assert_eq!(AcpConfig::default().max_profile, PolicyProfile::Editor);

        let parsed: WorkbeeConfig = toml::from_str(
            "[acp]\ndefault_profile = \"editor\"\nscope_to_cwd = true\nkeep_worktree = true\n\
             reuse_linked_worktree = true\n",
        )
        .expect("parse");
        assert_eq!(
            parsed.acp,
            AcpConfig {
                default_profile: PolicyProfile::Editor,
                max_profile: PolicyProfile::Editor,
                scope_to_cwd: true,
                keep_worktree: true,
                reuse_linked_worktree: true,
                ..Default::default()
            }
        );
        assert!(!AcpConfig::default().reuse_linked_worktree);
        assert!(toml::from_str::<WorkbeeConfig>("[acp]\nmax_profile = \"admin\"\n").is_err());
    }

    #[test]
    fn defaults_match_spec_section_8_1() {
        let cfg = WorkbeeConfig::default();
        assert_eq!(cfg.limits.max_io_concurrency, 20);
        assert_eq!(cfg.limits.max_exec_concurrency, 3);
        assert!((cfg.limits.min_free_ram_ratio - 0.20).abs() < f64::EPSILON);
        assert_eq!(cfg.limits.default_max_steps, 16);
        assert_eq!(cfg.limits.scout_max_steps, 10);
        assert_eq!(cfg.limits.default_timeout_secs, 180);
        assert_eq!(cfg.limits.preset_timeout_secs, 300);
        assert_eq!(cfg.limits.max_context_tokens, 32_000);

        assert_eq!(cfg.rules.rules_file, PathBuf::from(".workbee/RULES.md"));
        assert_eq!(cfg.rules.rules_max_tokens, 1_500);
        assert!(!cfg.rules.fallback_agents_md);
        assert_eq!(cfg.rules.max_explicit_skills, 2);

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
        assert_eq!(limits.clamp_max_steps(PolicyProfile::Scout, Some(50)), 10);
        assert_eq!(limits.clamp_max_steps(PolicyProfile::Scout, Some(4)), 4);
        assert_eq!(limits.clamp_max_steps(PolicyProfile::Editor, Some(50)), 16);
        assert_eq!(limits.clamp_timeout_secs(Some(999)), 180);
        assert_eq!(limits.clamp_context_tokens(Some(64_000)), 32_000);
    }

    #[test]
    fn config_without_budgets_section_keeps_builtin_budgets() {
        let raw = r#"
[limits]
default_max_steps = 8
[presets]
editor = ["cargo fmt"]
"#;
        let cfg: WorkbeeConfig = toml::from_str(raw).expect("parse legacy config");

        assert_eq!(cfg.limits.default_max_steps, 8);
        assert_eq!(
            cfg.limits.preset_timeout_secs, 300,
            "configs written before preset_timeout_secs existed keep loading"
        );
        assert_eq!(cfg.budgets, BudgetsConfig::default());
        assert_eq!(
            cfg.budget_limits(PolicyProfile::Editor, Budget::Standard),
            BudgetLimits {
                max_steps: 4,
                timeout_secs: 90,
                max_context_tokens: 16_000,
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
max_context_tokens = 128_000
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
                max_context_tokens: 8_000,
            }
        );
        // Overrides never exceed the profile ceiling.
        assert_eq!(
            cfg.budget_limits(PolicyProfile::Scout, Budget::Deep),
            BudgetLimits {
                max_steps: 4,
                timeout_secs: 180,
                max_context_tokens: 32_000,
            }
        );
        assert_eq!(
            cfg.budget_limits(PolicyProfile::Editor, Budget::Deep),
            BudgetLimits {
                max_steps: 8,
                timeout_secs: 180,
                max_context_tokens: 32_000,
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
