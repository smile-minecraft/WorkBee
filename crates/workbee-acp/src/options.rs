//! `_meta.workbee` parsing, validation, and `config.toml` ceiling clamping.
//!
//! This is the ACP-side safety boundary. A client may only narrow parameters inside the local
//! ceilings; every field that had to be narrowed is reported back in the completion telemetry so
//! the caller can see what the agent actually granted.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use agent_client_protocol::v1::schema::Meta;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use workbee_broker::protocol::SpawnTask;
use workbee_broker::worktree::{GitCheckoutState, git_toplevel, inspect_git_checkout};
use workbee_core::{
    AcpConfig, Budget, PolicyProfile, Tags, WorkbeeConfig, escape_glob_literal,
    is_protected_branch, promote_tracking_ids, validate_branch_name, validate_tags,
};

use crate::error::AcpError;

/// Key inside the ACP `_meta` extension object that carries WorkBee options.
pub const META_KEY: &str = "workbee";

/// Every `_meta.workbee` field this agent understands.
const KNOWN_FIELDS: [&str; 15] = [
    "readOnly",
    "profile",
    "scopePaths",
    "model",
    "projectId",
    "workId",
    "tags",
    "skills",
    "useWorktree",
    "keepWorktree",
    "branchName",
    "maxSteps",
    "maxContextTokens",
    "timeoutSecs",
    "allowPublishPr",
];

/// Process-wide launch defaults for ACP sessions.
///
/// Generic ACP orchestrators cannot send `_meta.workbee`, so these settings decide where a
/// session starts. They come from the `[acp]` section of `config.toml`, and launch flags
/// (`--default-profile`, `--max-profile`, `--scope-to-cwd`, `--keep-worktree`) override them so
/// one binary can be registered several times (for example a read-only `workbee-review` and a
/// read-write `workbee-edit`). They only ever *bound* what a session may do: a read-only
/// requirement cannot be paired with a read-write default, and nothing a client sends can exceed
/// the ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcpDefaults {
    launch: AcpConfig,
    /// `--max-context-tokens` / `WORKBEE_MAX_CONTEXT_TOKENS`: this launch's context ceiling,
    /// overriding `[llm.profiles.<profile>].max_context_tokens` and `[limits].max_context_tokens`.
    max_context_tokens: Option<usize>,
}

impl Default for AcpDefaults {
    /// Fail-closed `scout` start with room to switch up to `editor` via `session/set_config_option`.
    fn default() -> Self {
        Self {
            launch: AcpConfig::default(),
            max_context_tokens: None,
        }
    }
}

/// Per-registration launch flags that override the `[acp]` section of `config.toml`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AcpOverrides {
    /// `--default-read-only`: whether a session starts read-only.
    pub default_read_only: Option<bool>,
    /// `--require-read-only`: refuse read-write sessions entirely.
    pub require_read_only: Option<bool>,
    /// Deprecated `--default-profile`; folds into `default_read_only`.
    pub default_profile: Option<PolicyProfile>,
    /// Deprecated `--max-profile`; folds into `require_read_only`.
    pub max_profile: Option<PolicyProfile>,
    pub scope_to_cwd: Option<bool>,
    pub keep_worktree: Option<bool>,
    pub reuse_linked_worktree: Option<bool>,
    /// Whether to ask before `tools.publishPr` pushes (`--confirm-publish-pr`).
    pub confirm_publish_pr: Option<bool>,
    /// Context token ceiling for this launch (`--max-context-tokens`, `0` is invalid).
    pub max_context_tokens: Option<usize>,
}

impl AcpDefaults {
    /// Validates the launch defaults; a read-write default under a read-only requirement is a
    /// startup error, so a misconfigured registration fails before the first session.
    pub fn new(launch: AcpConfig) -> Result<Self, AcpError> {
        if launch.effective_require_read_only() && !launch.effective_default_read_only() {
            return Err(AcpError::LaunchFlags(
                "read-write sessions are refused but the default session is read-write (check \
                 --require-read-only, --default-read-only, --max-profile, --default-profile, and \
                 the [acp] section of config.toml)"
                    .to_string(),
            ));
        }
        Ok(Self {
            launch,
            max_context_tokens: None,
        })
    }

    /// Deprecation warnings for the launch flags and config keys this launch still uses.
    pub fn deprecation_warnings(&self) -> Vec<String> {
        let mut warnings = self.launch.deprecated_keys();
        warnings.sort_unstable();
        warnings
            .into_iter()
            .map(|key| format!("{key} is deprecated; use the read-only switch instead"))
            .collect()
    }

    /// Applies `overrides` on top of `config` and validates the result.
    pub fn resolve(config: &AcpConfig, overrides: AcpOverrides) -> Result<Self, AcpError> {
        // An explicit read-only flag supersedes the deprecated per-profile key it replaces, so a
        // registration can always be corrected from the command line.
        let default_profile = if overrides.default_read_only.is_some() {
            None
        } else {
            overrides.default_profile.or(config.default_profile)
        };
        let max_profile = if overrides.require_read_only.is_some() {
            None
        } else {
            overrides.max_profile.or(config.max_profile)
        };
        let mut defaults = Self::new(AcpConfig {
            default_read_only: overrides
                .default_read_only
                .unwrap_or(config.default_read_only),
            require_read_only: overrides
                .require_read_only
                .unwrap_or(config.require_read_only),
            default_profile,
            max_profile,
            scope_to_cwd: overrides.scope_to_cwd.unwrap_or(config.scope_to_cwd),
            keep_worktree: overrides.keep_worktree.unwrap_or(config.keep_worktree),
            reuse_linked_worktree: overrides
                .reuse_linked_worktree
                .unwrap_or(config.reuse_linked_worktree),
            carry_turns: config.carry_turns,
            carry_prompt_chars: config.carry_prompt_chars,
            carry_last_prompt_chars: config.carry_last_prompt_chars,
            carry_result_chars: config.carry_result_chars,
            graceful_max_steps_as_end_turn: config.graceful_max_steps_as_end_turn,
            confirm_publish_pr: overrides
                .confirm_publish_pr
                .unwrap_or(config.confirm_publish_pr),
            images_enabled: config.images_enabled,
            max_images_per_turn: config.max_images_per_turn,
            max_image_bytes: config.max_image_bytes,
        })?;
        if let Some(tokens) = overrides.max_context_tokens {
            if tokens == 0 {
                return Err(AcpError::LaunchFlags(
                    "--max-context-tokens must be greater than 0".to_string(),
                ));
            }
            defaults.max_context_tokens = Some(tokens);
        }
        Ok(defaults)
    }

    /// Context ceiling for this launch, when `--max-context-tokens` overrode the configuration.
    pub fn max_context_tokens(&self) -> Option<usize> {
        self.max_context_tokens
    }

    /// Whether a session starts read-only when the client names neither `readOnly` nor the
    /// deprecated `profile`.
    pub fn default_read_only(&self) -> bool {
        self.launch.effective_default_read_only()
    }

    /// Whether this agent refuses read-write sessions entirely.
    pub fn require_read_only(&self) -> bool {
        self.launch.effective_require_read_only()
    }

    /// Compatibility profile a session starts with.
    pub fn default_profile(&self) -> PolicyProfile {
        PolicyProfile::from_read_only(self.default_read_only())
    }

    /// Compatibility highest profile any session may reach.
    pub fn max_profile(&self) -> PolicyProfile {
        PolicyProfile::from_read_only(self.require_read_only())
    }

    /// Whether a `max_steps` turn that produced a summary is reported as `end_turn`.
    pub fn graceful_max_steps_as_end_turn(&self) -> bool {
        self.launch.graceful_max_steps_as_end_turn
    }

    /// Whether `editor` writes are locked to the session `cwd` when no scope is given.
    pub fn scope_to_cwd(&self) -> bool {
        self.launch.scope_to_cwd
    }

    /// Whether an `editor` worktree survives the turn when the client does not say otherwise.
    pub fn keep_worktree(&self) -> bool {
        self.launch.keep_worktree
    }

    /// Whether an already linked git worktree is reused instead of nesting another one.
    pub fn reuse_linked_worktree(&self) -> bool {
        self.launch.reuse_linked_worktree
    }

    /// Whether `editor` bees ask the user before `tools.publishPr` pushes.
    pub fn confirm_publish_pr(&self) -> bool {
        self.launch.confirm_publish_pr
    }

    /// Profiles a client may select, in increasing privilege order.
    ///
    /// Kept for the compatibility `profile` config option. A read-only launch offers only the
    /// read-only names; a read-write launch offers every name.
    pub fn allowed_profiles(&self) -> Vec<PolicyProfile> {
        let ceiling = self.max_profile();
        PolicyProfile::ALL
            .into_iter()
            .filter(|profile| profile.is_within(ceiling))
            .collect()
    }

    /// Whether a client may select `readOnly` through `session/set_config_option`.
    pub fn read_only_option_exposed(&self) -> bool {
        !self.require_read_only()
    }
}

/// Values a client changed through `session/set_config_option`.
///
/// They win over `_meta.workbee` and the launch defaults, and are re-validated against the same
/// ceilings on every change. The derived serde shape is the one persisted for `session/load`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionSettings {
    /// Read-only switch selected with the `readOnly` config option (`profile` is accepted as a
    /// deprecated alias and folds into this field).
    pub read_only: Option<bool>,
    /// Deprecated `profile` config option as the client sent it.
    pub profile: Option<PolicyProfile>,
    /// Publishing rights selected with the `allowPublishPr` config option.
    pub allow_publish_pr: Option<bool>,
    /// Execution budget selected with the `budget` config option (`deep` = full ceilings).
    pub budget: Budget,
}

/// Outcome of validating and clamping a `session/new` request.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedSession {
    /// Working directory handed to the broker (canonicalized).
    pub cwd: PathBuf,
    /// Effective read-only switch: `true` when the session may not write the workspace.
    pub read_only: bool,
    /// Compatibility profile of `read_only`; read-only unless the client asked for more.
    pub profile: PolicyProfile,
    /// Effective execution budget preset.
    pub budget: Budget,
    /// Glob allowlist for editor writes.
    pub scope_paths: Vec<String>,
    /// Optional model override.
    pub model: Option<String>,
    /// Optional external project id forwarded to telemetry.
    pub project_id: Option<String>,
    /// Optional external work id forwarded to telemetry.
    pub work_id: Option<String>,
    /// Opaque tracking tags forwarded verbatim to telemetry.
    pub tags: Tags,
    /// Explicit skills injected into the dynamic tail.
    pub skills: Vec<String>,
    /// Whether the run happens inside an isolated git worktree.
    pub use_worktree: bool,
    /// Whether the worktree survives the run.
    pub keep_worktree: bool,
    /// Whether the run may call `tools.publishPr` after ceiling clamping.
    pub allow_publish_pr: bool,
    /// Branch the session is bound to: an explicit request, the reused linked worktree's branch,
    /// or nothing (the broker derives `workbee/<sessionId>`).
    pub branch_name: Option<String>,
    /// Effective step ceiling.
    pub max_steps: u32,
    /// Effective wall-clock timeout ceiling.
    pub timeout_secs: u64,
    /// Effective context token ceiling.
    pub max_context_tokens: usize,
    /// Names of the request fields that were clamped down to a local ceiling.
    pub clamped: Vec<String>,
    /// Prompt-directive fields this turn did not apply, each as `field: reason`.
    pub ignored_directives: Vec<String>,
    /// Number of `mcpServers` entries the client offered for this session.
    ///
    /// Accepted and reported for observability only: the v1 agent's tool surface is the broker's
    /// preset allowlist, so client-supplied MCP servers are not proxied into the run.
    pub mcp_servers: usize,
    /// Optional per-session system instructions supplied by the client (`systemPrompt`).
    pub system_prompt_append: Option<String>,
    /// Additional read-only workspace roots supplied by the client (`additionalDirectories`).
    pub additional_directories: Vec<PathBuf>,
}

impl ResolvedSession {
    /// Builds the broker IPC task for one prompt turn.
    pub fn spawn_task(&self, prompt: String) -> SpawnTask {
        SpawnTask {
            project_id: self.project_id.clone(),
            work_id: self.work_id.clone(),
            tags: self.tags.clone(),
            cwd: self.cwd.clone(),
            read_only: Some(self.read_only),
            profile: Some(self.profile),
            scope_paths: self.scope_paths.clone(),
            prompt,
            images: Vec::new(),
            model: self.model.clone(),
            skills: self.skills.clone(),
            acceptance: Vec::new(),
            use_worktree: Some(self.use_worktree),
            keep_worktree: Some(self.keep_worktree),
            max_steps: Some(self.max_steps),
            timeout_secs: Some(self.timeout_secs),
            max_context_tokens: Some(self.max_context_tokens),
            branch_name: self.branch_name.clone(),
            batch_id: None,
            caller: None,
            system_prompt_append: self.system_prompt_append.clone(),
            additional_directories: self.additional_directories.clone(),
            allow_publish_pr: Some(self.allow_publish_pr),
            output_schema: None,
        }
    }
}

/// Raw `_meta.workbee` options exactly as the client sent them.
///
/// The derived serde shape is the one persisted for `session/load`, so a restored session is
/// re-validated through the same ceilings as the `session/new` that created it.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionOptions {
    /// Requested read-only switch; absent means the launch default (fail-closed read-only).
    pub read_only: Option<bool>,
    /// Deprecated `profile` alias exactly as the client sent it.
    pub profile: Option<PolicyProfile>,
    /// Requested editor write scope (relative globs).
    pub scope_paths: Vec<String>,
    /// Requested model override.
    pub model: Option<String>,
    /// External project id.
    pub project_id: Option<String>,
    /// External work id.
    pub work_id: Option<String>,
    /// Opaque tracking tags.
    pub tags: Tags,
    /// Requested explicit skills.
    pub skills: Vec<String>,
    /// Requested worktree isolation.
    pub use_worktree: Option<bool>,
    /// Requested worktree retention.
    pub keep_worktree: Option<bool>,
    /// Requested branch for the worktree (or the `tools.publishPr` push target).
    pub branch_name: Option<String>,
    /// Requested step ceiling.
    pub max_steps: Option<u32>,
    /// Requested context token ceiling.
    pub max_context_tokens: Option<usize>,
    /// Requested wall-clock timeout ceiling.
    pub timeout_secs: Option<u64>,
    /// Requested publishing rights (`tools.publishPr`); absent means the ACP default.
    pub allow_publish_pr: Option<bool>,
}

impl SessionOptions {
    /// Parses the `_meta.workbee` object out of an ACP `_meta` map.
    ///
    /// Unknown keys are rejected: `_meta.workbee` is this agent's own extension namespace, and a
    /// misspelled ceiling (for example `maxStep`) would otherwise be silently ignored while the
    /// client believes it applied.
    pub fn from_meta(meta: Option<&Meta>) -> Result<Self, AcpError> {
        let Some(meta) = meta else {
            return Ok(Self::default());
        };
        let Some(raw) = meta.get(META_KEY) else {
            return Ok(Self::default());
        };
        let Some(object) = raw.as_object() else {
            return Err(AcpError::Options(format!(
                "`_meta.{META_KEY}` must be a JSON object"
            )));
        };

        let unknown: Vec<&str> = object
            .keys()
            .map(String::as_str)
            .filter(|key| !KNOWN_FIELDS.contains(key))
            .collect();
        if !unknown.is_empty() {
            return Err(AcpError::Options(format!(
                "unknown `_meta.{META_KEY}` fields: {}",
                unknown.join(", ")
            )));
        }

        let profile = parse_profile(object)?;
        let read_only = optional_bool(object, "readOnly")?;
        if let (Some(read_only), Some(profile)) = (read_only, profile)
            && read_only != profile.is_read_only()
        {
            return Err(AcpError::Options(format!(
                "`readOnly` = {read_only} contradicts `profile` = \"{}\"",
                profile.as_str()
            )));
        }

        Ok(Self {
            read_only: read_only.or_else(|| profile.map(PolicyProfile::is_read_only)),
            profile,
            scope_paths: string_array(object, "scopePaths")?,
            model: optional_string(object, "model")?,
            project_id: optional_string(object, "projectId")?,
            work_id: optional_string(object, "workId")?,
            tags: string_map(object, "tags")?,
            skills: string_array(object, "skills")?,
            use_worktree: optional_bool(object, "useWorktree")?,
            keep_worktree: optional_bool(object, "keepWorktree")?,
            branch_name: optional_string(object, "branchName")?,
            max_steps: optional_positive_u64(object, "maxSteps")?
                .map(u32::try_from)
                .transpose()
                .map_err(|_| AcpError::Options("`maxSteps` is out of range".to_string()))?,
            max_context_tokens: optional_positive_u64(object, "maxContextTokens")?
                .map(usize::try_from)
                .transpose()
                .map_err(|_| AcpError::Options("`maxContextTokens` is out of range".to_string()))?,
            timeout_secs: optional_positive_u64(object, "timeoutSecs")?,
            allow_publish_pr: optional_bool(object, "allowPublishPr")?,
        })
    }
}

/// Validates a session's options and clamps every ceiling to `config`.
///
/// Read-only precedence is `session/set_config_option` > `_meta.workbee.readOnly` >
/// `--default-read-only` > read-only, and a read-write session is refused when
/// `--require-read-only` is set. Explicit `_meta.workbee` limits win over the selected budget;
/// both are clamped to `config.toml`.
pub fn resolve_session(
    cwd: &Path,
    options: &SessionOptions,
    settings: SessionSettings,
    mcp_servers: usize,
    config: &WorkbeeConfig,
    defaults: &AcpDefaults,
) -> Result<ResolvedSession, AcpError> {
    let cwd = validate_cwd(cwd)?;
    let read_only = settings
        .read_only
        .or(settings.profile.map(PolicyProfile::is_read_only))
        .or(options.read_only)
        .unwrap_or_else(|| defaults.default_read_only());
    if defaults.require_read_only() && !read_only {
        return Err(AcpError::Options(
            "read-write sessions are refused by this agent (--require-read-only / \
             [acp].require_read_only); send `readOnly: true` or switch the `readOnly` config \
             option back on"
                .to_string(),
        ));
    }
    let profile = PolicyProfile::from_read_only(read_only);
    validate_scope_paths(&options.scope_paths)?;
    validate_skills(&options.skills, config.rules.max_explicit_skills)?;
    validate_tags(&options.tags).map_err(|err| AcpError::Options(err.to_string()))?;

    let mut work_id = options.work_id.clone();
    let mut project_id = options.project_id.clone();
    for warning in promote_tracking_ids(&mut work_id, &mut project_id, &options.tags) {
        tracing::warn!(%warning, "conflicting tracking ids");
    }

    // `--max-context-tokens` wins over the profile's model window, which wins over `[limits]`.
    let context_ceiling = defaults
        .max_context_tokens()
        .unwrap_or_else(|| config.context_token_ceiling(profile));
    let budget =
        config.budget_limits_with_context_ceiling(profile, settings.budget, context_ceiling);
    let mut clamped = Vec::new();
    let max_steps = clamp_u64(
        "maxSteps",
        options.max_steps.map(u64::from),
        u64::from(config.limits.max_steps_for(profile)),
        u64::from(budget.max_steps),
        &mut clamped,
    )?;
    let timeout_secs = clamp_u64(
        "timeoutSecs",
        options.timeout_secs,
        config.limits.default_timeout_secs,
        budget.timeout_secs,
        &mut clamped,
    )?
    .max(1);
    let max_context_tokens = clamp_u64(
        "maxContextTokens",
        options.max_context_tokens.map(|value| value as u64),
        context_ceiling as u64,
        budget.max_context_tokens as u64,
        &mut clamped,
    )?
    .max(1);

    // Publishing rights may only narrow: the config option wins over `_meta.workbee`, both
    // fall back to the ACP default, and the `[permissions] allow_publish_pr` ceiling wins
    // over every request (reported as clamped when it cuts a `true` request down).
    let requested_allow_publish_pr = settings.allow_publish_pr.or(options.allow_publish_pr);
    let allow_publish_pr = config
        .permissions
        .acp_allow_publish_pr(requested_allow_publish_pr);
    if requested_allow_publish_pr == Some(true) && !allow_publish_pr {
        clamped.push("allowPublishPr".to_string());
    }

    let mut branch_name = options.branch_name.clone();
    if let Some(branch) = branch_name.as_deref() {
        validate_branch_name(branch).map_err(|err| {
            AcpError::Options(format!("`branchName` '{branch}' is invalid: {err}"))
        })?;
    }

    let (use_worktree, keep_worktree) = if read_only {
        if options.use_worktree == Some(true) {
            clamped.push("useWorktree".to_string());
        }
        if options.keep_worktree == Some(true) {
            clamped.push("keepWorktree".to_string());
        }
        (false, false)
    } else {
        match inspect_git_checkout(&cwd)? {
            GitCheckoutState::NotAGitRepo => {
                // Non-git directories edit in place when allowed; when `allow_non_git_editor` is
                // false we still allow `session/new` so the client can switch profiles via
                // `session/set_config_option` and enforce the check when an editor prompt runs.
                (false, false)
            }
            GitCheckoutState::GitRepo {
                is_linked_worktree,
                branch,
                ..
            } => {
                let on_feature_branch = branch.as_deref().is_some_and(|b| !is_protected_branch(b));
                let reuse_linked =
                    defaults.reuse_linked_worktree() && config.permissions.reuse_linked_worktree;
                if is_linked_worktree
                    && on_feature_branch
                    && reuse_linked
                    && options.use_worktree != Some(true)
                {
                    if branch_name.is_none() {
                        branch_name = branch;
                    }
                    (false, false)
                } else if options.use_worktree == Some(false) {
                    if config.permissions.allow_in_place_editor
                        && (on_feature_branch || config.permissions.allow_protected_branch_in_place)
                    {
                        if branch_name.is_none() {
                            branch_name = branch;
                        }
                        (false, false)
                    } else {
                        return Err(AcpError::Options(
                            "a read-write session requires an isolated git worktree on protected \
                             branches unless [permissions].allow_protected_branch_in_place = true"
                                .to_string(),
                        ));
                    }
                } else {
                    (
                        true,
                        options.keep_worktree.unwrap_or(defaults.keep_worktree()),
                    )
                }
            }
        }
    };

    let scope_paths = if !read_only
        && defaults.scope_to_cwd()
        && config.permissions.default_editor_scope_to_cwd
        && options.scope_paths.is_empty()
    {
        cwd_scope(&cwd)?
    } else {
        options.scope_paths.clone()
    };

    Ok(ResolvedSession {
        cwd,
        read_only,
        profile,
        budget: settings.budget,
        scope_paths,
        model: options.model.clone(),
        project_id,
        work_id,
        tags: options.tags.clone(),
        skills: options.skills.clone(),
        use_worktree,
        keep_worktree,
        allow_publish_pr,
        branch_name,
        max_steps: u32::try_from(max_steps)
            .map_err(|_| AcpError::Options("`maxSteps` is out of range".to_string()))?,
        timeout_secs,
        max_context_tokens: usize::try_from(max_context_tokens)
            .map_err(|_| AcpError::Options("`maxContextTokens` is out of range".to_string()))?,
        clamped,
        ignored_directives: Vec::new(),
        mcp_servers,
        system_prompt_append: None,
        additional_directories: Vec::new(),
    })
}

/// Write scope that locks `editor` to the canonical `cwd` (inside its git repository, or `**` for
/// a non-git directory).
///
/// Glob metacharacters in relative directory names (such as Next.js `app/[id]`) are escaped into
/// literal glob segments so valid directories are never rejected.
pub fn cwd_scope(cwd: &Path) -> Result<Vec<String>, AcpError> {
    let Some(root) = git_toplevel(cwd).ok().flatten() else {
        return Ok(vec!["**".to_string()]);
    };
    let relative = cwd.strip_prefix(&root).map_err(|_| {
        AcpError::Options(format!(
            "cwd '{}' resolves outside its repository root '{}'",
            cwd.display(),
            root.display()
        ))
    })?;
    if relative.as_os_str().is_empty() {
        return Ok(vec!["**".to_string()]);
    }
    if relative
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(AcpError::Options(format!(
            "cwd '{}' cannot be expressed as a scope inside '{}'",
            cwd.display(),
            root.display()
        )));
    }
    let Some(relative) = relative.to_str() else {
        return Err(AcpError::Options(format!(
            "cwd '{}' is not valid UTF-8 and cannot be used as a write scope",
            cwd.display()
        )));
    };
    Ok(vec![format!("{}/**", escape_glob_literal(relative))])
}

/// Clamps an explicit request to `ceiling`; without one the budget value applies (itself never
/// above the ceiling).
///
/// A `0` ceiling means "no ceiling" ([`workbee_core::LimitsConfig::max_steps_for`] uses it for
/// unlimited steps), so an explicit request is honoured as-is and the budget value is used
/// unchanged.
fn clamp_u64(
    field: &'static str,
    requested: Option<u64>,
    ceiling: u64,
    budget: u64,
    clamped: &mut Vec<String>,
) -> Result<u64, AcpError> {
    match requested {
        Some(0) => Err(AcpError::Options(format!("`{field}` must be at least 1"))),
        Some(value) if ceiling != 0 && value > ceiling => {
            clamped.push(field.to_string());
            Ok(ceiling)
        }
        Some(value) => Ok(value),
        None if ceiling == 0 => Ok(budget),
        None => Ok(budget.min(ceiling)),
    }
}

fn parse_profile(object: &Map<String, Value>) -> Result<Option<PolicyProfile>, AcpError> {
    match object.get("profile") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value::<PolicyProfile>(value.clone())
            .map(Some)
            .map_err(|_| {
                AcpError::Options(
                    "`profile` must be one of \"scout\", \"editor\" or \"verifier\"".to_string(),
                )
            }),
    }
}

fn optional_string(object: &Map<String, Value>, field: &str) -> Result<Option<String>, AcpError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Err(AcpError::Options(format!("`{field}` must not be empty")));
            }
            Ok(Some(trimmed.to_string()))
        }
        Some(_) => Err(AcpError::Options(format!("`{field}` must be a string"))),
    }
}

fn string_map(object: &Map<String, Value>, field: &str) -> Result<Tags, AcpError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(Tags::new()),
        Some(Value::Object(entries)) => entries
            .iter()
            .map(|(key, value)| match value {
                Value::String(text) => Ok((key.clone(), text.clone())),
                _ => Err(AcpError::Options(format!(
                    "`{field}.{key}` must be a string"
                ))),
            })
            .collect(),
        Some(_) => Err(AcpError::Options(format!(
            "`{field}` must be an object of string values"
        ))),
    }
}

fn optional_bool(object: &Map<String, Value>, field: &str) -> Result<Option<bool>, AcpError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(AcpError::Options(format!("`{field}` must be a boolean"))),
    }
}

fn optional_positive_u64(
    object: &Map<String, Value>,
    field: &str,
) -> Result<Option<u64>, AcpError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => match number.as_u64() {
            Some(0) => Err(AcpError::Options(format!("`{field}` must be at least 1"))),
            Some(value) => Ok(Some(value)),
            None => Err(AcpError::Options(format!(
                "`{field}` must be a positive integer"
            ))),
        },
        Some(_) => Err(AcpError::Options(format!(
            "`{field}` must be a positive integer"
        ))),
    }
}

fn string_array(object: &Map<String, Value>, field: &str) -> Result<Vec<String>, AcpError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut values = Vec::with_capacity(items.len());
            let mut seen = BTreeSet::new();
            for item in items {
                let Some(value) = item.as_str() else {
                    return Err(AcpError::Options(format!(
                        "`{field}` entries must be strings"
                    )));
                };
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    return Err(AcpError::Options(format!(
                        "`{field}` entries must not be empty"
                    )));
                }
                if !seen.insert(trimmed.to_string()) {
                    return Err(AcpError::Options(format!(
                        "`{field}` contains the duplicate entry '{trimmed}'"
                    )));
                }
                values.push(trimmed.to_string());
            }
            Ok(values)
        }
        Some(_) => Err(AcpError::Options(format!("`{field}` must be an array"))),
    }
}

fn validate_cwd(raw: &Path) -> Result<PathBuf, AcpError> {
    if raw.as_os_str().is_empty() {
        return Err(AcpError::Options("cwd must not be empty".to_string()));
    }
    if !raw.is_absolute() {
        return Err(AcpError::Options(format!(
            "cwd '{}' must be an absolute path",
            raw.display()
        )));
    }
    let metadata = std::fs::metadata(raw).map_err(|err| {
        AcpError::Options(format!("cwd '{}' is not accessible: {err}", raw.display()))
    })?;
    if !metadata.is_dir() {
        return Err(AcpError::Options(format!(
            "cwd '{}' is not a directory",
            raw.display()
        )));
    }
    std::fs::canonicalize(raw).map_err(|err| {
        AcpError::Options(format!(
            "failed to canonicalize cwd '{}': {err}",
            raw.display()
        ))
    })
}

pub(crate) fn validate_skills(
    skills: &[String],
    max_explicit_skills: usize,
) -> Result<(), AcpError> {
    if skills.len() > max_explicit_skills {
        return Err(AcpError::Options(format!(
            "requested {} explicit skills, exceeding the config ceiling of {max_explicit_skills}",
            skills.len()
        )));
    }
    for skill in skills {
        if skill.contains('/') || skill.contains('\\') || skill.contains("..") {
            return Err(AcpError::Options(format!(
                "invalid explicit skill name '{skill}'"
            )));
        }
    }
    Ok(())
}

fn validate_scope_paths(scope_paths: &[String]) -> Result<(), AcpError> {
    for pattern in scope_paths {
        let path = Path::new(pattern);
        if path.is_absolute() {
            return Err(AcpError::Options(format!(
                "scopePaths entry '{pattern}' must be relative to the workspace root"
            )));
        }
        if path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(AcpError::Options(format!(
                "scopePaths entry '{pattern}' must not contain parent-directory traversal ('..')"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn meta(value: Value) -> Meta {
        value.as_object().cloned().expect("object meta")
    }

    fn strict_config() -> WorkbeeConfig {
        let mut config = WorkbeeConfig::default();
        config.limits.default_max_steps = 6;
        config.limits.scout_max_steps = Some(4);
        config.limits.default_timeout_secs = 30;
        config.limits.max_context_tokens = 2_000;
        config.rules.max_explicit_skills = 1;
        config
    }

    fn resolve(
        cwd: &Path,
        options: &SessionOptions,
        mcp_servers: usize,
    ) -> Result<ResolvedSession, AcpError> {
        resolve_session(
            cwd,
            options,
            SessionSettings::default(),
            mcp_servers,
            &strict_config(),
            &AcpDefaults::default(),
        )
    }

    fn options(value: Value) -> SessionOptions {
        SessionOptions::from_meta(Some(&meta(json!({ META_KEY: value })))).expect("valid options")
    }

    #[test]
    fn absent_meta_defaults_to_read_only_with_ceiling_values() {
        let cwd = std::env::temp_dir();
        let resolved = resolve(&cwd, &SessionOptions::default(), 0).expect("ok");
        // Fail-closed: a client that names nothing gets a read-only session.
        assert!(resolved.read_only);
        assert_eq!(resolved.profile, PolicyProfile::Scout);
        assert!(
            !resolved.use_worktree,
            "a read-only session never gets a worktree"
        );
        assert!(!resolved.keep_worktree);
        assert!(resolved.scope_paths.is_empty());
        // The deprecated scout_max_steps still overrides the shared ceiling for read-only runs.
        assert_eq!(resolved.max_steps, 4);
        assert_eq!(resolved.timeout_secs, 30);
        assert_eq!(resolved.max_context_tokens, 2_000);
        assert!(resolved.clamped.is_empty());
    }

    #[test]
    fn over_ceiling_values_are_clamped_down_and_reported() {
        let cwd = std::env::temp_dir();
        let options = options(json!({
            "profile": "scout",
            "maxSteps": 999,
            "timeoutSecs": 99_999,
            "maxContextTokens": 9_999_999,
            "useWorktree": true,
            "keepWorktree": true,
        }));
        let resolved = resolve(&cwd, &options, 0).expect("ok");
        assert_eq!(resolved.max_steps, 4);
        assert_eq!(resolved.timeout_secs, 30);
        assert_eq!(resolved.max_context_tokens, 2_000);
        assert_eq!(
            resolved.clamped,
            [
                "maxSteps".to_string(),
                "timeoutSecs".to_string(),
                "maxContextTokens".to_string(),
                "useWorktree".to_string(),
                "keepWorktree".to_string(),
            ]
        );
    }

    #[test]
    fn editor_uses_worktree_in_git_repo_and_in_place_in_non_git_dir() {
        let tmp = tempfile::tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);

        let opts = options(json!({ "profile": "editor", "keepWorktree": true }));
        let resolved = resolve(&repo, &opts, 2).expect("ok");
        assert_eq!(resolved.profile, PolicyProfile::Editor);
        assert!(resolved.use_worktree);
        assert!(resolved.keep_worktree);
        assert_eq!(resolved.max_steps, 6);
        assert_eq!(resolved.mcp_servers, 2);

        let rejected = resolve(&repo, &options_with_use_worktree(false), 0)
            .expect_err("in-place editor on protected branch must be rejected by default");
        assert!(rejected.to_string().contains("isolated git worktree"));

        let plain = tmp.path().join("plain");
        std::fs::create_dir_all(&plain).expect("mkdir plain");
        let resolved = resolve(&plain, &opts, 1).expect("non-git editor runs in place");
        assert_eq!(resolved.profile, PolicyProfile::Editor);
        assert!(!resolved.use_worktree);
        assert!(!resolved.keep_worktree);
        assert_eq!(resolved.scope_paths, ["**".to_string()]);
    }

    fn options_with_use_worktree(use_worktree: bool) -> SessionOptions {
        options(json!({ "profile": "editor", "useWorktree": use_worktree }))
    }

    #[test]
    fn allow_publish_pr_defaults_on_for_acp_and_only_narrows() {
        let cwd = std::env::temp_dir();

        // No `_meta.workbee`: the ACP transport default keeps publishing on.
        let resolved = resolve(&cwd, &SessionOptions::default(), 0).expect("ok");
        assert!(resolved.allow_publish_pr);
        assert_eq!(
            resolved.spawn_task("go".to_string()).allow_publish_pr,
            Some(true)
        );

        // `_meta.workbee.allowPublishPr = false` narrows it off.
        let denied = options(json!({ "allowPublishPr": false }));
        let resolved = resolve(&cwd, &denied, 0).expect("ok");
        assert!(!resolved.allow_publish_pr);
        assert_eq!(
            resolved.spawn_task("go".to_string()).allow_publish_pr,
            Some(false)
        );

        // The session config option wins over `_meta.workbee`, in both directions it may go.
        let meta_on = options(json!({ "allowPublishPr": true }));
        let switched_off = SessionSettings {
            allow_publish_pr: Some(false),
            ..SessionSettings::default()
        };
        let resolved = resolve_session(
            &cwd,
            &meta_on,
            switched_off,
            0,
            &strict_config(),
            &AcpDefaults::default(),
        )
        .expect("ok");
        assert!(!resolved.allow_publish_pr);

        // The config.toml ceiling wins over every request and reports the clamp.
        let mut capped = strict_config();
        capped.permissions.allow_publish_pr = false;
        let resolved = resolve_session(
            &cwd,
            &meta_on,
            SessionSettings::default(),
            0,
            &capped,
            &AcpDefaults::default(),
        )
        .expect("ok");
        assert!(!resolved.allow_publish_pr);
        assert!(resolved.clamped.contains(&"allowPublishPr".to_string()));

        // A non-boolean `_meta.workbee.allowPublishPr` is rejected like every other field.
        let err = SessionOptions::from_meta(Some(&meta(json!({
            META_KEY: { "allowPublishPr": "yes" }
        }))))
        .expect_err("non-boolean allowPublishPr must be rejected");
        assert!(err.to_string().contains("allowPublishPr"));
    }

    #[test]
    fn unknown_fields_and_wrong_types_are_rejected() {
        let err = SessionOptions::from_meta(Some(&meta(json!({
            META_KEY: { "maxStep": 3 }
        }))))
        .expect_err("typo must be rejected");
        assert!(
            err.to_string()
                .contains("unknown `_meta.workbee` fields: maxStep")
        );

        let err = SessionOptions::from_meta(Some(&meta(json!({ META_KEY: "scout" }))))
            .expect_err("non-object must be rejected");
        assert!(err.to_string().contains("must be a JSON object"));

        let err = SessionOptions::from_meta(Some(&meta(json!({
            META_KEY: { "maxSteps": 0 }
        }))))
        .expect_err("zero ceiling must be rejected");
        assert!(err.to_string().contains("at least 1"));

        let err = SessionOptions::from_meta(Some(&meta(json!({
            META_KEY: { "profile": "admin" }
        }))))
        .expect_err("unknown profile must be rejected");
        assert!(err.to_string().contains("scout"));
    }

    #[test]
    fn scope_paths_reject_absolute_and_traversal_entries() {
        let cwd = std::env::temp_dir();
        for scope in [
            vec!["/etc/passwd".to_string()],
            vec!["../secrets/**".to_string()],
        ] {
            let options = SessionOptions {
                scope_paths: scope,
                ..SessionOptions::default()
            };
            let err = resolve(&cwd, &options, 0).expect_err("scope path must be rejected");
            assert!(err.to_string().contains("scopePaths"));
        }
    }

    #[test]
    fn skills_above_the_ceiling_are_rejected() {
        let options = SessionOptions {
            skills: vec!["a".to_string(), "b".to_string()],
            ..SessionOptions::default()
        };
        let err = resolve(&std::env::temp_dir(), &options, 0)
            .expect_err("skill ceiling must be enforced");
        assert!(err.to_string().contains("explicit skills"));
    }

    #[test]
    fn relative_cwd_is_rejected() {
        let err = resolve(Path::new("relative/path"), &SessionOptions::default(), 0)
            .expect_err("relative cwd must be rejected");
        assert!(err.to_string().contains("must be an absolute path"));
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    }

    fn init_repo(dir: &Path) {
        git(dir, &["init", "--quiet"]);
        git(dir, &["config", "user.email", "test@example.invalid"]);
        git(dir, &["config", "user.name", "test"]);
        std::fs::write(dir.join("README.md"), "hi\n").expect("write");
        git(dir, &["add", "."]);
        git(dir, &["commit", "--quiet", "-m", "initial"]);
    }

    fn defaults(
        default_read_only: bool,
        require_read_only: bool,
        scope_to_cwd: bool,
    ) -> AcpDefaults {
        AcpDefaults::new(AcpConfig {
            default_read_only,
            require_read_only,
            scope_to_cwd,
            keep_worktree: false,
            ..Default::default()
        })
        .expect("defaults")
    }

    fn resolve_with(
        cwd: &Path,
        options: &SessionOptions,
        settings: SessionSettings,
        defaults: &AcpDefaults,
    ) -> Result<ResolvedSession, AcpError> {
        resolve_session(cwd, options, settings, 0, &strict_config(), defaults)
    }

    #[test]
    fn no_flags_and_no_meta_default_to_read_only_and_allow_a_read_write_opt_in() {
        let resolved = resolve_with(
            &std::env::temp_dir(),
            &SessionOptions::default(),
            SessionSettings::default(),
            &AcpDefaults::default(),
        )
        .expect("ok");
        // Fail-closed: a client that names nothing gets a read-only session.
        assert!(resolved.read_only);
        assert_eq!(resolved.profile, PolicyProfile::Scout);
        assert!(resolved.scope_paths.is_empty());
        assert!(resolved.tags.is_empty());
        assert!(resolved.work_id.is_none() && resolved.project_id.is_none());

        let editor = defaults(false, false, true);
        let resolved = resolve_with(
            &std::env::temp_dir(),
            &SessionOptions::default(),
            SessionSettings::default(),
            &editor,
        )
        .expect("read-write launch default");
        assert!(!resolved.read_only);
        assert_eq!(resolved.profile, PolicyProfile::Editor);
        assert_eq!(resolved.scope_paths, ["**".to_string()]);
    }

    #[test]
    fn launch_defaults_reject_a_read_write_default_under_require_read_only() {
        let err = AcpDefaults::new(AcpConfig {
            default_read_only: false,
            require_read_only: true,
            ..AcpConfig::default()
        })
        .expect_err("must be rejected");
        assert!(err.to_string().contains("read-only"), "{err}");
        // The deprecated per-profile ceiling enforces the same rule.
        let legacy_err = AcpDefaults::new(AcpConfig {
            default_profile: Some(PolicyProfile::Editor),
            max_profile: Some(PolicyProfile::Scout),
            ..AcpConfig::default()
        })
        .expect_err("legacy keys must be rejected too");
        assert!(legacy_err.to_string().contains("read-only"), "{legacy_err}");

        assert_eq!(
            defaults(false, false, false).allowed_profiles(),
            PolicyProfile::ALL.to_vec()
        );
        assert_eq!(
            defaults(true, true, false).allowed_profiles(),
            [PolicyProfile::Scout]
        );
    }

    #[test]
    fn read_only_precedence_covers_meta_and_config_options() {
        let tmp = tempfile::tempdir().expect("tmp");
        // A read-write launch that a client may switch back to read-only.
        let read_write = defaults(false, false, false);
        let cwd = tmp.path();

        let resolved = resolve_with(
            cwd,
            &SessionOptions::default(),
            SessionSettings::default(),
            &read_write,
        )
        .expect("default applies");
        assert!(!resolved.read_only);

        let meta_read_only = options(json!({ "readOnly": true }));
        let resolved = resolve_with(
            cwd,
            &meta_read_only,
            SessionSettings::default(),
            &read_write,
        )
        .expect("meta wins over the default");
        assert!(resolved.read_only);
        assert_eq!(resolved.profile, PolicyProfile::Scout);

        // The deprecated `profile` alias selects the same switch.
        let meta_alias = options(json!({ "profile": "scout" }));
        let resolved = resolve_with(cwd, &meta_alias, SessionSettings::default(), &read_write)
            .expect("the profile alias still works");
        assert!(resolved.read_only);

        let switched = SessionSettings {
            read_only: Some(false),
            ..SessionSettings::default()
        };
        let resolved = resolve_with(cwd, &meta_read_only, switched, &read_write)
            .expect("config option wins over meta");
        assert!(!resolved.read_only);

        // The legacy `profile` config option folds into the same switch.
        let legacy_switch = SessionSettings {
            profile: Some(PolicyProfile::Editor),
            ..SessionSettings::default()
        };
        let resolved = resolve_with(cwd, &meta_read_only, legacy_switch, &read_write)
            .expect("the legacy profile option wins over meta");
        assert!(!resolved.read_only);

        // Contradictory meta is rejected outright.
        let err = SessionOptions::from_meta(Some(&meta(json!({
            META_KEY: { "readOnly": true, "profile": "editor" }
        }))))
        .expect_err("contradictory meta must be rejected");
        assert!(err.to_string().contains("readOnly"), "{err}");
    }

    #[test]
    fn require_read_only_refuses_a_read_write_request() {
        let tmp = tempfile::tempdir().expect("tmp");
        let locked = defaults(true, true, false);
        let cwd = tmp.path();

        let resolved = resolve_with(
            cwd,
            &SessionOptions::default(),
            SessionSettings::default(),
            &locked,
        )
        .expect("a read-only default always fits");
        assert!(resolved.read_only);

        let meta_editor = options(json!({ "readOnly": false }));
        let err = resolve_with(cwd, &meta_editor, SessionSettings::default(), &locked)
            .expect_err("meta cannot exceed --require-read-only");
        assert!(err.to_string().contains("read-write"), "{err}");

        let legacy_meta = options(json!({ "profile": "editor" }));
        let err = resolve_with(cwd, &legacy_meta, SessionSettings::default(), &locked)
            .expect_err("the profile alias cannot exceed --require-read-only");
        assert!(err.to_string().contains("read-write"), "{err}");

        let escalate = SessionSettings {
            read_only: Some(false),
            ..SessionSettings::default()
        };
        let err = resolve_with(cwd, &SessionOptions::default(), escalate, &locked)
            .expect_err("config option cannot exceed --require-read-only");
        assert!(err.to_string().contains("read-write"), "{err}");
    }

    #[test]
    fn budgets_shrink_limits_but_explicit_meta_values_win_within_ceilings() {
        let cwd = std::env::temp_dir();
        let quick = SessionSettings {
            budget: Budget::Quick,
            ..SessionSettings::default()
        };
        let resolved = resolve_with(
            &cwd,
            &SessionOptions::default(),
            quick,
            &AcpDefaults::default(),
        )
        .expect("ok");
        // strict_config: editor ceiling 6 steps, 30 s, 2 000 tokens; quick is 1/3 rounded up.
        assert_eq!(resolved.budget, Budget::Quick);
        assert_eq!(resolved.max_steps, 2);
        assert_eq!(resolved.timeout_secs, 10);
        assert_eq!(
            resolved.max_context_tokens, 2_000,
            "a budget must not shrink the context window unless [budgets].scale_context_tokens says so"
        );

        let explicit = options(json!({ "maxSteps": 3, "timeoutSecs": 999 }));
        let resolved = resolve_with(&cwd, &explicit, quick, &AcpDefaults::default()).expect("ok");
        assert_eq!(resolved.max_steps, 3);
        assert_eq!(resolved.timeout_secs, 30);
        assert_eq!(resolved.clamped, ["timeoutSecs".to_string()]);
    }

    #[test]
    fn the_launch_flag_raises_the_context_ceiling_and_rejects_zero() {
        let cwd = std::env::temp_dir();
        let overrides = AcpOverrides {
            max_context_tokens: Some(8_000),
            ..AcpOverrides::default()
        };
        let defaults =
            AcpDefaults::resolve(&WorkbeeConfig::default().acp, overrides).expect("launch flags");
        assert_eq!(defaults.max_context_tokens(), Some(8_000));

        let resolved = resolve_session(
            &cwd,
            &SessionOptions::default(),
            SessionSettings::default(),
            0,
            &strict_config(),
            &defaults,
        )
        .expect("ok");
        assert_eq!(
            resolved.max_context_tokens, 8_000,
            "--max-context-tokens wins over [limits].max_context_tokens"
        );

        let zero = AcpOverrides {
            max_context_tokens: Some(0),
            ..AcpOverrides::default()
        };
        let err = AcpDefaults::resolve(&WorkbeeConfig::default().acp, zero)
            .expect_err("a zero ceiling is a launch error");
        assert!(err.to_string().contains("--max-context-tokens"), "{err}");
    }

    #[test]
    fn a_profile_context_window_overrides_the_global_ceiling() {
        let cwd = std::env::temp_dir();
        let mut config = strict_config();
        config
            .llm
            .profiles
            .scout
            .get_or_insert_with(Default::default)
            .max_context_tokens = Some(9_000);

        let resolved = resolve_session(
            &cwd,
            &SessionOptions::default(),
            SessionSettings::default(),
            0,
            &config,
            &AcpDefaults::default(),
        )
        .expect("ok");
        assert_eq!(resolved.max_context_tokens, 9_000);

        let editor = resolve_session(
            &cwd,
            &SessionOptions::default(),
            SessionSettings {
                read_only: Some(false),
                ..SessionSettings::default()
            },
            0,
            &config,
            &AcpDefaults::default(),
        )
        .expect("ok");
        assert_eq!(
            editor.max_context_tokens, 2_000,
            "profiles without a window keep the global ceiling"
        );

        let greedy = options(json!({ "maxContextTokens": 64_000 }));
        let resolved = resolve_session(
            &cwd,
            &greedy,
            SessionSettings::default(),
            0,
            &config,
            &AcpDefaults::default(),
        )
        .expect("ok");
        assert_eq!(
            resolved.max_context_tokens, 9_000,
            "an explicit request is clamped to the profile window"
        );
        assert_eq!(resolved.clamped, ["maxContextTokens".to_string()]);
    }

    #[test]
    fn tags_are_validated_and_promote_missing_tracking_ids() {
        let cwd = std::env::temp_dir();
        let tagged = options(json!({
            "workId": "W-1",
            "tags": { "workId": "W-other", "projectId": "P-9", "team": "core" }
        }));
        let resolved = resolve(&cwd, &tagged, 0).expect("ok");
        assert_eq!(resolved.work_id.as_deref(), Some("W-1"));
        assert_eq!(resolved.project_id.as_deref(), Some("P-9"));
        assert_eq!(resolved.tags.get("team").map(String::as_str), Some("core"));
        assert_eq!(resolved.tags.len(), 3);

        let bad = options(json!({ "tags": { "bad key": "x" } }));
        assert!(resolve(&cwd, &bad, 0).is_err());
        let err = SessionOptions::from_meta(Some(&meta(json!({
            META_KEY: { "tags": { "n": 1 } }
        }))))
        .expect_err("non-string tag values must be rejected");
        assert!(err.to_string().contains("tags.n"));
    }

    #[test]
    fn scope_to_cwd_locks_editor_writes_to_the_cwd_subtree() {
        use std::os::unix::fs::symlink;
        use workbee_core::{CoreError, PolicyConfig, PolicyEngine};

        let tmp = tempfile::tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join("pkg/src")).expect("mkdir");
        init_repo(&repo);
        std::fs::write(repo.join("top.txt"), "top").expect("write");
        symlink(repo.join("top.txt"), repo.join("pkg/escape.txt")).expect("symlink");
        symlink(tmp.path(), repo.join("pkg/outside")).expect("symlink");

        let editor = defaults(false, false, true);
        let resolved = resolve_with(
            &repo.join("pkg"),
            &SessionOptions::default(),
            SessionSettings::default(),
            &editor,
        )
        .expect("ok");
        assert_eq!(resolved.profile, PolicyProfile::Editor);
        assert_eq!(resolved.scope_paths, ["pkg/**".to_string()]);

        let root = resolve_with(
            &repo,
            &SessionOptions::default(),
            SessionSettings::default(),
            &editor,
        )
        .expect("ok");
        assert_eq!(root.scope_paths, ["**".to_string()]);

        // An explicit scope is never replaced by the cwd lock.
        let explicit = options(json!({ "scopePaths": ["pkg/src/**"] }));
        let resolved = resolve_with(
            &repo.join("pkg"),
            &explicit,
            SessionSettings::default(),
            &editor,
        )
        .expect("ok");
        assert_eq!(resolved.scope_paths, ["pkg/src/**".to_string()]);

        let engine = PolicyEngine::new(PolicyConfig {
            profile: PolicyProfile::Editor,
            worktree_root: repo.clone(),
            scope_paths: vec!["pkg/**".to_string()],
            session_temp_dir: None,
            allow_in_place: true,
            network_access: workbee_core::NetworkAccess::Deny,
            presets: workbee_core::PresetsConfig::default(),
            mcp_allowlist: BTreeSet::new(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: true,
        })
        .expect("engine");
        assert!(engine.check_write(Path::new("pkg/src/new.rs")).is_ok());
        assert!(matches!(
            engine.check_write(Path::new("top.txt")),
            Err(CoreError::OutsideScopePaths { .. })
        ));
        assert!(engine.check_write(Path::new("pkg/../top.txt")).is_err());
        assert!(engine.check_write(Path::new("pkg/escape.txt")).is_err());
        assert!(engine.check_write(Path::new("pkg/outside/x.txt")).is_err());
        assert!(engine.check_write(&tmp.path().join("x.txt")).is_err());
    }

    #[test]
    fn branch_name_meta_flows_into_the_spawn_task_and_is_validated() {
        let cwd = std::env::temp_dir();
        let named = options(json!({ "profile": "editor", "branchName": "feat/acp-branch" }));
        let resolved = resolve(&cwd, &named, 0).expect("ok");
        assert_eq!(resolved.branch_name.as_deref(), Some("feat/acp-branch"));
        assert_eq!(
            resolved.spawn_task("go".to_string()).branch_name.as_deref(),
            Some("feat/acp-branch")
        );

        for bad in [
            "main",
            "master",
            "HEAD",
            "head",
            "refs/heads/main",
            "--upload-pack=evil",
            "feat/../main",
            "has space",
        ] {
            let bad_options = options(json!({ "profile": "editor", "branchName": bad }));
            let err = resolve(&cwd, &bad_options, 0).expect_err("branch must be rejected");
            assert!(err.to_string().contains("branchName"), "{bad}: {err}");
        }

        let err = SessionOptions::from_meta(Some(&meta(json!({ META_KEY: { "branchName": 7 } }))))
            .expect_err("non-string branchName must be rejected");
        assert!(err.to_string().contains("branchName"));
        let err = SessionOptions::from_meta(Some(&meta(json!({ META_KEY: { "branchName": "" } }))))
            .expect_err("empty branchName must be rejected");
        assert!(err.to_string().contains("must not be empty"));
    }

    fn reuse_defaults(reuse: bool) -> AcpDefaults {
        AcpDefaults::new(AcpConfig {
            default_read_only: false,
            require_read_only: false,
            reuse_linked_worktree: reuse,
            ..AcpConfig::default()
        })
        .expect("defaults")
    }

    #[test]
    fn reuse_linked_worktree_is_opt_in_and_only_for_a_linked_feature_branch() {
        let tmp = tempfile::tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);
        let editor = options(json!({ "profile": "editor" }));
        let reuse = reuse_defaults(true);

        // The primary checkout has a `.git` directory: always isolated, never in place.
        let resolved =
            resolve_with(&repo, &editor, SessionSettings::default(), &reuse).expect("ok");
        assert!(resolved.use_worktree);
        let explicit_off = SessionOptions {
            use_worktree: Some(false),
            ..editor.clone()
        };
        let err = resolve_with(&repo, &explicit_off, SessionSettings::default(), &reuse)
            .expect_err("in-place writes in the main checkout must stay rejected");
        assert!(err.to_string().contains("isolated git worktree"), "{err}");

        // Free the primary branch so a linked worktree can hold it.
        let primary = git_branch(&repo);
        git(&repo, &["checkout", "--quiet", "--detach"]);
        let on_main = tmp.path().join("on-main");
        git(
            &repo,
            &["worktree", "add", "--quiet", &path_arg(&on_main), &primary],
        );
        let resolved =
            resolve_with(&on_main, &editor, SessionSettings::default(), &reuse).expect("ok");
        assert!(
            resolved.use_worktree,
            "a linked worktree on the primary branch must not be reused"
        );

        // A linked worktree on a feature branch is reused in place, and binds its branch.
        let linked = tmp.path().join("linked");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "feat/external",
                &path_arg(&linked),
            ],
        );
        let resolved =
            resolve_with(&linked, &editor, SessionSettings::default(), &reuse).expect("ok");
        assert!(!resolved.use_worktree);
        assert!(!resolved.keep_worktree);
        assert_eq!(resolved.branch_name.as_deref(), Some("feat/external"));

        // An explicit branchName stays the publish target, and useWorktree=true still nests.
        let explicit = options(json!({ "profile": "editor", "branchName": "feat/publish" }));
        let resolved =
            resolve_with(&linked, &explicit, SessionSettings::default(), &reuse).expect("ok");
        assert!(!resolved.use_worktree);
        assert_eq!(resolved.branch_name.as_deref(), Some("feat/publish"));
        let nested = options(json!({ "profile": "editor", "useWorktree": true }));
        let resolved =
            resolve_with(&linked, &nested, SessionSettings::default(), &reuse).expect("ok");
        assert!(resolved.use_worktree);

        // Without the opt-in the linked worktree still gets its own nested worktree.
        let no_reuse = reuse_defaults(false);
        let resolved =
            resolve_with(&linked, &editor, SessionSettings::default(), &no_reuse).expect("ok");
        assert!(resolved.use_worktree);
    }

    fn path_arg(path: &Path) -> String {
        path.to_str().expect("utf8 path").to_string()
    }

    fn git_branch(dir: &Path) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["symbolic-ref", "--short", "HEAD"])
            .output()
            .expect("run git");
        assert!(output.status.success());
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[test]
    fn scope_to_cwd_outside_git_uses_wildcard_and_escapes_glob_metacharacters() {
        let tmp = tempfile::tempdir().expect("tmp");
        let editor = defaults(false, false, true);
        let resolved = resolve_with(
            tmp.path(),
            &SessionOptions::default(),
            SessionSettings::default(),
            &editor,
        )
        .expect("non-git editor succeeds in place");
        assert_eq!(resolved.profile, PolicyProfile::Editor);
        assert!(!resolved.use_worktree);
        assert_eq!(resolved.scope_paths, ["**".to_string()]);

        // Next.js dynamic route directories like `app/[id]` must be escaped as literal globs.
        let repo = tmp.path().join("next-app");
        let dynamic = repo.join("app").join("[id]");
        std::fs::create_dir_all(&dynamic).expect("mkdir dynamic");
        init_repo(&repo);
        let resolved = resolve_with(
            &dynamic,
            &SessionOptions::default(),
            SessionSettings::default(),
            &editor,
        )
        .expect("glob metacharacter path must succeed");
        assert_eq!(resolved.scope_paths, ["app/\\[id\\]/**".to_string()]);

        let engine = workbee_core::PolicyEngine::new(workbee_core::PolicyConfig {
            profile: PolicyProfile::Editor,
            worktree_root: repo.canonicalize().expect("canon"),
            scope_paths: resolved.scope_paths,
            session_temp_dir: None,
            allow_in_place: true,
            network_access: workbee_core::NetworkAccess::Deny,
            presets: workbee_core::PresetsConfig::default(),
            mcp_allowlist: std::collections::BTreeSet::new(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: true,
        })
        .expect("engine");
        assert!(engine.check_write(Path::new("app/[id]/page.tsx")).is_ok());
        assert!(engine.check_write(Path::new("app/other/page.tsx")).is_err());

        let scout = defaults(true, false, true);
        let resolved = resolve_with(
            tmp.path(),
            &SessionOptions::default(),
            SessionSettings::default(),
            &scout,
        )
        .expect("scout does not need a repository");
        assert_eq!(resolved.profile, PolicyProfile::Scout);
        assert!(resolved.scope_paths.is_empty());
    }
}
