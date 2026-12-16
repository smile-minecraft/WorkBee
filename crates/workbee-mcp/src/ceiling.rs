//! MCP-boundary safety ceiling enforcement and downward clamping.
//!
//! This module forms the first defense layer before requests reach the broker's own
//! admission checks. Callers may only narrow parameters within `config.toml` ceilings;
//! attempts to widen permissions or bypass worktree isolation are rejected fail-closed.

use std::path::{Component, Path, PathBuf};

use workbee_broker::protocol::{CancelSessionParams, GetStatusParams, SpawnTask};
use workbee_broker::{GitCheckoutState, inspect_git_checkout};
use workbee_core::{
    PolicyProfile, WorkbeeConfig, is_protected_branch, promote_tracking_ids, validate_branch_name,
    validate_tags,
};

use crate::error::McpServerError;
use crate::schema::{BeeCancelInput, BeeSpawnTaskInput, BeeStatusInput};

/// A validated and ceiling-clamped spawn task ready for the broker IPC layer.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidatedSpawnTask {
    /// Broker IPC payload with clamped ceilings and canonicalized `cwd`.
    pub spawn_task: SpawnTask,
    /// Names of fields that were clamped downward to `config.toml` ceilings.
    pub clamped: Vec<String>,
}

/// Validates and clamps a single `bee_spawn` task against `config.toml` ceilings.
pub fn validate_and_clamp_spawn_task(
    input: BeeSpawnTaskInput,
    config: &WorkbeeConfig,
) -> Result<ValidatedSpawnTask, McpServerError> {
    if input.prompt.trim().is_empty() {
        return Err(McpServerError::InvalidInput(
            "task prompt must not be empty".to_string(),
        ));
    }

    let cwd = validate_cwd(&input.cwd)?;
    let read_only = input
        .resolved_read_only()
        .map_err(McpServerError::InvalidInput)?;
    let profile = PolicyProfile::from_read_only(read_only);

    validate_skills(&input.skills, config.rules.max_explicit_skills)?;
    validate_scope_paths(&input.scope_paths)?;
    if let Some(branch) = &input.branch_name {
        validate_branch_name(branch).map_err(|err| {
            McpServerError::InvalidInput(format!("invalid git branchName '{branch}': {err}"))
        })?;
    }
    validate_tags(&input.tags).map_err(|err| McpServerError::InvalidInput(err.to_string()))?;

    let mut project_id = normalize_optional_string(input.project_id);
    let mut work_id = normalize_optional_string(input.work_id);
    for warning in promote_tracking_ids(&mut work_id, &mut project_id, &input.tags) {
        tracing::warn!(target: "workbee::mcp", "{warning}");
    }

    let mut clamped = Vec::new();

    let max_steps_ceiling = config.limits.max_steps_for(profile);
    let max_steps = match input.max_steps {
        Some(0) => {
            return Err(McpServerError::InvalidInput(
                "maxSteps must be at least 1".to_string(),
            ));
        }
        Some(requested) if requested > max_steps_ceiling => {
            clamped.push("maxSteps".to_string());
            max_steps_ceiling
        }
        Some(requested) => requested,
        None => max_steps_ceiling,
    };

    let timeout_ceiling = config.limits.default_timeout_secs;
    let timeout_secs = match input.timeout_secs {
        Some(0) => {
            return Err(McpServerError::InvalidInput(
                "timeoutSecs must be at least 1".to_string(),
            ));
        }
        Some(requested) if requested > timeout_ceiling => {
            clamped.push("timeoutSecs".to_string());
            timeout_ceiling
        }
        Some(requested) => requested,
        None => timeout_ceiling,
    };

    let context_ceiling = config.limits.max_context_tokens;
    let max_context_tokens = match input.max_context_tokens {
        Some(0) => {
            return Err(McpServerError::InvalidInput(
                "maxContextTokens must be at least 1".to_string(),
            ));
        }
        Some(requested) if requested > context_ceiling => {
            clamped.push("maxContextTokens".to_string());
            context_ceiling
        }
        Some(requested) => requested,
        None => context_ceiling,
    };

    let mut branch_name = normalize_optional_string(input.branch_name);
    let (use_worktree, keep_worktree) = if read_only {
        if input.use_worktree == Some(true) {
            clamped.push("useWorktree".to_string());
        }
        if input.keep_worktree == Some(true) {
            clamped.push("keepWorktree".to_string());
        }
        (false, false)
    } else {
        // Read-write: decide the isolation strategy from the checkout state.
        {
            let checkout = inspect_git_checkout(&cwd).map_err(|err| {
                McpServerError::InvalidInput(format!(
                    "failed to inspect git status for '{}': {err}",
                    cwd.display()
                ))
            })?;
            match checkout {
                GitCheckoutState::NotAGitRepo => {
                    if !config.permissions.allow_non_git_editor {
                        return Err(McpServerError::CeilingViolation(
                            "editor profile outside a git repository is disabled by \
                             [permissions].allow_non_git_editor = false"
                                .to_string(),
                        ));
                    }
                    if input.use_worktree == Some(true) {
                        clamped.push("useWorktree".to_string());
                    }
                    if input.keep_worktree == Some(true) {
                        clamped.push("keepWorktree".to_string());
                    }
                    (false, false)
                }
                GitCheckoutState::GitRepo {
                    is_linked_worktree,
                    branch,
                    ..
                } => {
                    let on_feature_branch =
                        branch.as_deref().is_some_and(|b| !is_protected_branch(b));
                    if is_linked_worktree
                        && on_feature_branch
                        && config.permissions.reuse_linked_worktree
                        && input.use_worktree != Some(true)
                    {
                        if branch_name.is_none() {
                            branch_name = branch;
                        }
                        (false, false)
                    } else if input.use_worktree == Some(false) {
                        if config.permissions.allow_in_place_editor
                            && (on_feature_branch
                                || config.permissions.allow_protected_branch_in_place)
                        {
                            if branch_name.is_none() {
                                branch_name = branch;
                            }
                            (false, false)
                        } else {
                            return Err(McpServerError::CeilingViolation(
                                "editor profile requires an isolated git worktree on protected \
                                 branches unless [permissions].allow_protected_branch_in_place = true"
                                    .to_string(),
                            ));
                        }
                    } else {
                        (true, input.keep_worktree.unwrap_or(true))
                    }
                }
            }
        }
    };

    // `allowPublishPr` may only narrow: resolve against the MCP transport default and the
    // `[permissions] allow_publish_pr` ceiling, and report a request the ceiling cut down.
    let allow_publish_pr = config
        .permissions
        .mcp_allow_publish_pr(input.allow_publish_pr);
    if input.allow_publish_pr == Some(true) && !allow_publish_pr {
        clamped.push("allowPublishPr".to_string());
    }

    // The schema is checked here so an oversized or malformed one is rejected before any
    // session exists; the broker re-checks because a raw IPC client bypasses this layer.
    if let Some(schema) = &input.output_schema {
        workbee_core::validate_output_schema(schema)
            .map_err(|err| McpServerError::InvalidInput(err.to_string()))?;
    }

    let spawn_task = SpawnTask {
        project_id,
        work_id,
        cwd,
        read_only: Some(read_only),
        profile: Some(profile),
        scope_paths: input.scope_paths,
        prompt: input.prompt,
        images: Vec::new(),
        model: normalize_optional_string(input.model),
        skills: input.skills,
        acceptance: input.acceptance,
        use_worktree: Some(use_worktree),
        keep_worktree: Some(keep_worktree),
        max_steps: Some(max_steps),
        timeout_secs: Some(timeout_secs),
        max_context_tokens: Some(max_context_tokens),
        branch_name,
        tags: input.tags,
        batch_id: input.batch_id,
        caller: None,
        system_prompt_append: None,
        additional_directories: Vec::new(),
        allow_publish_pr: Some(allow_publish_pr),
        output_schema: input.output_schema,
    };

    Ok(ValidatedSpawnTask {
        spawn_task,
        clamped,
    })
}

/// Checks batch-level bounds (`non-empty`, `<= limits.max_io_concurrency`).
pub fn validate_batch_bounds(len: usize, config: &WorkbeeConfig) -> Result<(), McpServerError> {
    if len == 0 {
        return Err(McpServerError::InvalidInput(
            "tasks must contain at least one task".to_string(),
        ));
    }
    let max_batch = config.limits.max_io_concurrency.max(1);
    if len > max_batch {
        return Err(McpServerError::CeilingViolation(format!(
            "requested {len} tasks in one batch, exceeding config ceiling of {max_batch} \
             (limits.max_io_concurrency)"
        )));
    }
    Ok(())
}

/// Validates and clamps a whole `bee_spawn` batch before any session is created (atomic mode).
///
/// One invalid entry rejects every entry, so the broker never sees a partial batch. The batch
/// size is capped at `limits.max_io_concurrency`, the number of sessions the host can run at once.
pub fn validate_spawn_batch(
    tasks: Vec<BeeSpawnTaskInput>,
    config: &WorkbeeConfig,
) -> Result<Vec<ValidatedSpawnTask>, McpServerError> {
    validate_batch_bounds(tasks.len(), config)?;

    tasks
        .into_iter()
        .enumerate()
        .map(|(index, task)| {
            validate_and_clamp_spawn_task(task, config).map_err(|err| match err {
                McpServerError::CeilingViolation(msg) => {
                    McpServerError::CeilingViolation(format!("tasks[{index}]: {msg}"))
                }
                McpServerError::InvalidInput(msg) => {
                    McpServerError::InvalidInput(format!("tasks[{index}]: {msg}"))
                }
                other => other,
            })
        })
        .collect()
}

/// Validates and clamps `bee_status` parameters against `config.toml` ceilings.
pub fn validate_and_clamp_status(
    input: BeeStatusInput,
    config: &WorkbeeConfig,
) -> Result<GetStatusParams, McpServerError> {
    let batch_id = input
        .batch_id
        .map(|batch| batch.trim().to_string())
        .filter(|batch| !batch.is_empty());
    match (input.session_ids.is_empty(), batch_id.is_some()) {
        (false, true) => {
            return Err(McpServerError::InvalidInput(
                "pass either sessionIds or batchId, not both".to_string(),
            ));
        }
        (true, false) => {
            return Err(McpServerError::InvalidInput(
                "bee_status needs at least one sessionId or a batchId".to_string(),
            ));
        }
        _ => {}
    }
    if !input.session_ids.is_empty() {
        validate_session_ids(&input.session_ids)?;
    }
    if let Some(batch) = &batch_id {
        workbee_core::validate_batch_id(batch)
            .map_err(|err| McpServerError::InvalidInput(err.to_string()))?;
    }

    // A blocking wait is always bounded: without an explicit timeout the broker would wait
    // forever on a session whose runner never settles, pinning the MCP request.
    let ceiling = config.limits.default_timeout_secs;
    let wait_timeout_secs = match input.wait_timeout_secs {
        Some(0) => {
            return Err(McpServerError::InvalidInput(
                "waitTimeoutSecs must be at least 1".to_string(),
            ));
        }
        Some(requested) => Some(requested.min(ceiling)),
        None if input.wait => Some(ceiling),
        None => None,
    };

    Ok(GetStatusParams {
        session_ids: input.session_ids,
        batch_id,
        detail: input.detail.map(Into::into),
        wait: input.wait,
        wait_mode: input.wait_mode.into(),
        wait_timeout_secs,
    })
}

/// Validates `bee_cancel` parameters.
pub fn validate_cancel(input: BeeCancelInput) -> Result<CancelSessionParams, McpServerError> {
    if input.session_ids.is_empty() && input.batch_ids.is_empty() {
        return Err(McpServerError::InvalidInput(
            "bee_cancel needs at least one sessionId or batchId".to_string(),
        ));
    }
    validate_session_ids(&input.session_ids)?;
    for batch_id in &input.batch_ids {
        workbee_core::validate_batch_id(batch_id)
            .map_err(|err| McpServerError::InvalidInput(err.to_string()))?;
    }
    Ok(CancelSessionParams {
        session_ids: input.session_ids,
        batch_ids: input.batch_ids,
        cleanup_worktrees: input.cleanup_worktrees,
    })
}

fn validate_cwd(raw: &str) -> Result<PathBuf, McpServerError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(McpServerError::InvalidInput(
            "cwd must not be empty".to_string(),
        ));
    }
    if trimmed.contains('\0') {
        return Err(McpServerError::InvalidInput(
            "cwd contains invalid NUL byte".to_string(),
        ));
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return Err(McpServerError::InvalidInput(format!(
            "cwd '{}' must be an absolute path",
            path.display()
        )));
    }
    let metadata = std::fs::metadata(path).map_err(|err| {
        McpServerError::InvalidInput(format!("cwd '{}' is not accessible: {err}", path.display()))
    })?;
    if !metadata.is_dir() {
        return Err(McpServerError::InvalidInput(format!(
            "cwd '{}' is not a directory",
            path.display()
        )));
    }
    std::fs::canonicalize(path).map_err(|err| {
        McpServerError::InvalidInput(format!(
            "failed to canonicalize cwd '{}': {err}",
            path.display()
        ))
    })
}

fn validate_skills(skills: &[String], max_explicit_skills: usize) -> Result<(), McpServerError> {
    if skills.len() > max_explicit_skills {
        return Err(McpServerError::CeilingViolation(format!(
            "requested {} explicit skills, exceeding config ceiling of {}",
            skills.len(),
            max_explicit_skills
        )));
    }
    for skill in skills {
        let trimmed = skill.trim();
        if trimmed.is_empty()
            || trimmed.contains('/')
            || trimmed.contains('\\')
            || trimmed.contains("..")
            || trimmed.contains('\0')
        {
            return Err(McpServerError::InvalidInput(format!(
                "invalid explicit skill name '{skill}'"
            )));
        }
    }
    Ok(())
}

fn validate_scope_paths(scope_paths: &[String]) -> Result<(), McpServerError> {
    for pattern in scope_paths {
        let trimmed = pattern.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Err(McpServerError::InvalidInput(
                "scopePaths entries must be non-empty relative globs".to_string(),
            ));
        }
        let path = Path::new(trimmed);
        if path.is_absolute() {
            return Err(McpServerError::CeilingViolation(format!(
                "scopePaths entry '{pattern}' must be relative to the workspace root"
            )));
        }
        if path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(McpServerError::CeilingViolation(format!(
                "scopePaths entry '{pattern}' must not contain parent-directory traversal ('..')"
            )));
        }
    }
    Ok(())
}

fn validate_session_ids(session_ids: &[String]) -> Result<(), McpServerError> {
    if session_ids.is_empty() {
        return Err(McpServerError::InvalidInput(
            "sessionIds must contain at least one session id".to_string(),
        ));
    }
    for id in session_ids {
        if id.trim().is_empty() {
            return Err(McpServerError::InvalidInput(
                "sessionIds entries must not be empty".to_string(),
            ));
        }
    }
    Ok(())
}

fn normalize_optional_string(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Longest accepted `bee_spawn.caller` label.
pub const MAX_CALLER_LABEL_CHARS: usize = 64;

/// Validates the optional `bee_spawn.caller` label: trimmed, printable, at most 64 characters.
pub fn validate_caller_label(label: Option<String>) -> Result<Option<String>, McpServerError> {
    let Some(label) = normalize_optional_string(label) else {
        return Ok(None);
    };
    if label.chars().count() > MAX_CALLER_LABEL_CHARS || label.chars().any(char::is_control) {
        return Err(McpServerError::InvalidInput(format!(
            "caller must be at most {MAX_CALLER_LABEL_CHARS} printable characters"
        )));
    }
    Ok(Some(label))
}
