//! MCP-boundary safety ceiling enforcement and downward clamping.
//!
//! This module forms the first defense layer before requests reach the broker's own
//! admission checks. Callers may only narrow parameters within `config.toml` ceilings;
//! attempts to widen permissions or bypass worktree isolation are rejected fail-closed.

use std::path::{Component, Path, PathBuf};

use workbee_broker::protocol::{CancelSessionParams, GetStatusParams, SpawnTask};
use workbee_core::{PolicyProfile, WorkbeeConfig};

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
    let profile: PolicyProfile = input.profile.map(Into::into).unwrap_or_default();

    validate_skills(&input.skills, config.rules.max_explicit_skills)?;
    validate_scope_paths(&input.scope_paths)?;
    if let Some(branch) = &input.branch_name {
        validate_branch_name(branch)?;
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

    let (use_worktree, keep_worktree) = match profile {
        PolicyProfile::Editor => {
            if input.use_worktree == Some(false) {
                return Err(McpServerError::CeilingViolation(
                    "editor profile requires an isolated git worktree; in-place execution is forbidden over MCP"
                        .to_string(),
                ));
            }
            (true, input.keep_worktree.unwrap_or(false))
        }
        PolicyProfile::Scout | PolicyProfile::Verifier => {
            if input.use_worktree == Some(true) {
                clamped.push("useWorktree".to_string());
            }
            if input.keep_worktree == Some(true) {
                clamped.push("keepWorktree".to_string());
            }
            (false, false)
        }
    };

    let spawn_task = SpawnTask {
        project_id: normalize_optional_string(input.project_id),
        work_id: normalize_optional_string(input.work_id),
        cwd,
        profile: Some(profile),
        scope_paths: input.scope_paths,
        prompt: input.prompt,
        model: normalize_optional_string(input.model),
        skills: input.skills,
        acceptance: input.acceptance,
        use_worktree: Some(use_worktree),
        keep_worktree: Some(keep_worktree),
        max_steps: Some(max_steps),
        timeout_secs: Some(timeout_secs),
        max_context_tokens: Some(max_context_tokens),
        branch_name: normalize_optional_string(input.branch_name),
    };

    Ok(ValidatedSpawnTask {
        spawn_task,
        clamped,
    })
}

/// Validates and clamps `bee_status` parameters against `config.toml` ceilings.
pub fn validate_and_clamp_status(
    input: BeeStatusInput,
    config: &WorkbeeConfig,
) -> Result<GetStatusParams, McpServerError> {
    validate_session_ids(&input.session_ids)?;

    let wait_timeout_secs = match input.wait_timeout_secs {
        Some(0) => {
            return Err(McpServerError::InvalidInput(
                "waitTimeoutSecs must be at least 1".to_string(),
            ));
        }
        Some(requested) => Some(requested.min(config.limits.default_timeout_secs)),
        None => None,
    };

    Ok(GetStatusParams {
        session_ids: input.session_ids,
        wait: input.wait,
        wait_mode: input.wait_mode.into(),
        wait_timeout_secs,
    })
}

/// Validates `bee_cancel` parameters.
pub fn validate_cancel(input: BeeCancelInput) -> Result<CancelSessionParams, McpServerError> {
    validate_session_ids(&input.session_ids)?;
    Ok(CancelSessionParams {
        session_ids: input.session_ids,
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

fn validate_branch_name(branch: &str) -> Result<(), McpServerError> {
    let trimmed = branch.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.contains("..")
        || trimmed.contains('~')
        || trimmed.contains('^')
        || trimmed.contains(':')
        || trimmed.contains('\0')
        || trimmed.chars().any(char::is_whitespace)
    {
        return Err(McpServerError::InvalidInput(format!(
            "invalid git branchName '{branch}'"
        )));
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
