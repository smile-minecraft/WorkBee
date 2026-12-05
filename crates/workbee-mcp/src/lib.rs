//! Thin Orchestrator MCP server exposing only the 4 fixed swarm orchestration tools.
//!
//! This crate connects orchestrators (Claude Code, OpenCode, Codex, Pi) to the shared local
//! `workbee-broker` daemon over stdio while strictly enforcing `config.toml` safety ceilings
//! at the MCP boundary.

pub mod ceiling;
pub mod error;
pub mod schema;
pub mod server;

pub use ceiling::{
    ValidatedSpawnTask, validate_and_clamp_spawn_task, validate_and_clamp_status, validate_cancel,
};
pub use error::McpServerError;
pub use schema::{
    BeeBrokerInfoInput, BeeCancelInput, BeeSpawnInput, BeeSpawnItem, BeeSpawnTaskInput,
    BeeStatusInput, ProfileArg, WaitModeArg, orchestrator_tools,
};
pub use server::OrchestratorMcpServer;

/// Fixed set of MCP tools exposed by `workbee mcp`.
/// Configuration mutation tools are intentionally forbidden.
pub const ORCHESTRATOR_TOOLS: [&str; 4] =
    ["bee_spawn", "bee_status", "bee_cancel", "bee_broker_info"];

/// Runs the Orchestrator MCP server over standard input/output using process environment config.
pub async fn serve_stdio() -> Result<(), McpServerError> {
    let server = OrchestratorMcpServer::from_env()?;
    server.serve_stdio().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;
    use workbee_core::{PolicyProfile, WorkbeeConfig};

    fn base_task(cwd: &std::path::Path) -> BeeSpawnTaskInput {
        BeeSpawnTaskInput {
            project_id: None,
            work_id: None,
            cwd: cwd.to_string_lossy().to_string(),
            profile: None,
            scope_paths: Vec::new(),
            prompt: "inspect the repository".to_string(),
            model: None,
            skills: Vec::new(),
            acceptance: Vec::new(),
            use_worktree: None,
            keep_worktree: None,
            max_steps: None,
            timeout_secs: None,
            max_context_tokens: None,
            branch_name: None,
        }
    }

    #[test]
    fn tool_list_matches_fixed_four_constants() {
        let tools = orchestrator_tools();
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
        assert_eq!(names, ORCHESTRATOR_TOOLS);

        let broker_info = tools
            .iter()
            .find(|t| t.name == "bee_broker_info")
            .expect("bee_broker_info");
        let annotations = broker_info
            .annotations
            .as_ref()
            .expect("bee_broker_info annotations");
        assert_eq!(annotations.read_only_hint, Some(true));
        assert_eq!(annotations.destructive_hint, Some(false));
    }

    #[test]
    fn spawn_defaults_to_scout_and_clamps_over_ceiling_values() {
        let dir = tempdir().expect("tempdir");
        let config = WorkbeeConfig::default();

        let mut task = base_task(dir.path());
        task.max_steps = Some(999);
        task.timeout_secs = Some(9_999);
        task.max_context_tokens = Some(1_000_000);
        task.use_worktree = Some(true);
        task.keep_worktree = Some(true);

        let validated = validate_and_clamp_spawn_task(task, &config).expect("validated");
        assert_eq!(validated.spawn_task.profile, Some(PolicyProfile::Scout));
        assert_eq!(
            validated.spawn_task.max_steps,
            Some(config.limits.scout_max_steps)
        );
        assert_eq!(
            validated.spawn_task.timeout_secs,
            Some(config.limits.default_timeout_secs)
        );
        assert_eq!(
            validated.spawn_task.max_context_tokens,
            Some(config.limits.max_context_tokens)
        );
        assert_eq!(validated.spawn_task.use_worktree, Some(false));
        assert_eq!(validated.spawn_task.keep_worktree, Some(false));
        assert_eq!(
            validated.clamped,
            vec![
                "maxSteps",
                "timeoutSecs",
                "maxContextTokens",
                "useWorktree",
                "keepWorktree"
            ]
        );
    }

    #[test]
    fn spawn_rejects_excess_skills_in_place_editor_and_missing_cwd() {
        let dir = tempdir().expect("tempdir");
        let config = WorkbeeConfig::default();

        let mut too_many_skills = base_task(dir.path());
        too_many_skills.skills = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let err = validate_and_clamp_spawn_task(too_many_skills, &config).expect_err("skills cap");
        assert!(matches!(err, McpServerError::CeilingViolation(_)));

        let mut in_place_editor = base_task(dir.path());
        in_place_editor.profile = Some(ProfileArg::Editor);
        in_place_editor.use_worktree = Some(false);
        let err =
            validate_and_clamp_spawn_task(in_place_editor, &config).expect_err("in-place editor");
        assert!(matches!(err, McpServerError::CeilingViolation(_)));

        let mut missing_cwd = base_task(dir.path());
        missing_cwd.cwd = dir.path().join("does-not-exist").display().to_string();
        let err = validate_and_clamp_spawn_task(missing_cwd, &config).expect_err("missing cwd");
        assert!(matches!(err, McpServerError::InvalidInput(_)));

        let mut relative_cwd = base_task(dir.path());
        relative_cwd.cwd = "relative/path".to_string();
        let err = validate_and_clamp_spawn_task(relative_cwd, &config).expect_err("relative cwd");
        assert!(matches!(err, McpServerError::InvalidInput(_)));
    }

    #[test]
    fn deny_unknown_fields_blocks_privilege_escalation_keys() {
        let dir = tempdir().expect("tempdir");
        let payload = json!({
            "tasks": [{
                "cwd": dir.path().display().to_string(),
                "prompt": "try to escape",
                "profile": "editor",
                "allowInPlace": true
            }]
        });
        let err = serde_json::from_value::<BeeSpawnInput>(payload)
            .expect_err("allowInPlace must be rejected");
        assert!(err.to_string().contains("unknown field"));

        let net_payload = json!({
            "tasks": [{
                "cwd": dir.path().display().to_string(),
                "prompt": "try network",
                "allowNetwork": true
            }]
        });
        let err = serde_json::from_value::<BeeSpawnInput>(net_payload)
            .expect_err("allowNetwork must be rejected");
        assert!(err.to_string().contains("unknown field"));

        let info_payload = json!({ "maxIoConcurrency": 999 });
        let err = serde_json::from_value::<BeeBrokerInfoInput>(info_payload)
            .expect_err("bee_broker_info must reject parameters");
        assert!(err.to_string().contains("unknown field"));
    }

    #[test]
    fn scope_paths_and_branch_name_block_traversal_and_flag_injection() {
        let dir = tempdir().expect("tempdir");
        let config = WorkbeeConfig::default();

        let mut traversal = base_task(dir.path());
        traversal.profile = Some(ProfileArg::Editor);
        traversal.scope_paths = vec!["../outside/**".to_string()];
        let err = validate_and_clamp_spawn_task(traversal, &config).expect_err("scope traversal");
        assert!(matches!(err, McpServerError::CeilingViolation(_)));

        let mut bad_branch = base_task(dir.path());
        bad_branch.profile = Some(ProfileArg::Editor);
        bad_branch.branch_name = Some("--upload-pack=evil".to_string());
        let err = validate_and_clamp_spawn_task(bad_branch, &config).expect_err("bad branch");
        assert!(matches!(err, McpServerError::InvalidInput(_)));
    }
}
