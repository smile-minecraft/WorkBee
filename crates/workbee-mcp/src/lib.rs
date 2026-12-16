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
    ValidatedSpawnTask, validate_and_clamp_spawn_task, validate_and_clamp_status,
    validate_batch_bounds, validate_cancel, validate_spawn_batch,
};
pub use error::McpServerError;
pub use schema::{
    BeeBrokerInfoInput, BeeCancelInput, BeeSpawnFailure, BeeSpawnInput, BeeSpawnItem,
    BeeSpawnResultItem, BeeSpawnTaskInput, BeeStatusInput, ProfileArg, WaitModeArg,
    orchestrator_tools,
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
            read_only: None,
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
            tags: workbee_core::Tags::new(),
            batch_id: None,
            allow_publish_pr: None,
            output_schema: None,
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
    fn spawn_defaults_to_read_write_and_clamps_over_ceiling_values() {
        let dir = tempdir().expect("tempdir");
        let config = WorkbeeConfig::default();

        // No switch means read-write, which is what the historical editor default meant; in a
        // non-git directory it edits in place.
        let default_task = base_task(dir.path());
        let validated = validate_and_clamp_spawn_task(default_task, &config).expect("validated");
        assert_eq!(validated.spawn_task.profile, Some(PolicyProfile::Editor));
        assert_eq!(
            validated.spawn_task.max_steps,
            Some(config.limits.default_max_steps)
        );
        assert_eq!(validated.spawn_task.use_worktree, Some(false));
        assert_eq!(validated.spawn_task.keep_worktree, Some(false));

        // An explicit read-only switch clamps over-ceiling limits and worktree flags.
        let mut task = base_task(dir.path());
        task.read_only = Some(true);
        task.max_steps = Some(999);
        task.timeout_secs = Some(9_999);
        task.max_context_tokens = Some(1_000_000);
        task.use_worktree = Some(true);
        task.keep_worktree = Some(true);

        let validated = validate_and_clamp_spawn_task(task, &config).expect("validated");
        assert_eq!(validated.spawn_task.read_only, Some(true));
        // One step ceiling serves every worker, so a read-only task is clamped to it too.
        assert_eq!(
            validated.spawn_task.max_steps,
            Some(config.limits.default_max_steps)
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
    fn allow_publish_pr_defaults_off_for_mcp_and_only_narrows_under_the_ceiling() {
        let dir = tempdir().expect("tempdir");
        let config = WorkbeeConfig::default();

        // Omitted: the MCP transport default is off, so the bee leaves its branch for the
        // orchestrator to integrate.
        let omitted = base_task(dir.path());
        let validated = validate_and_clamp_spawn_task(omitted, &config).expect("validated");
        assert_eq!(validated.spawn_task.allow_publish_pr, Some(false));
        assert!(!validated.clamped.contains(&"allowPublishPr".to_string()));

        // Explicit true inside the ceiling is honoured.
        let mut allowed = base_task(dir.path());
        allowed.allow_publish_pr = Some(true);
        let validated = validate_and_clamp_spawn_task(allowed, &config).expect("validated");
        assert_eq!(validated.spawn_task.allow_publish_pr, Some(true));
        assert!(!validated.clamped.contains(&"allowPublishPr".to_string()));

        // The config.toml ceiling wins over an explicit true and is reported as clamped.
        let mut capped = config.clone();
        capped.permissions.allow_publish_pr = false;
        let mut greedy = base_task(dir.path());
        greedy.allow_publish_pr = Some(true);
        let validated = validate_and_clamp_spawn_task(greedy, &capped).expect("validated");
        assert_eq!(validated.spawn_task.allow_publish_pr, Some(false));
        assert!(validated.clamped.contains(&"allowPublishPr".to_string()));
    }

    #[test]
    fn spawn_rejects_excess_skills_protected_in_place_editor_and_missing_cwd() {
        let dir = tempdir().expect("tempdir");
        let config = WorkbeeConfig::default();

        let mut too_many_skills = base_task(dir.path());
        too_many_skills.skills = (0..=config.rules.max_explicit_skills)
            .map(|i| format!("skill-{i}"))
            .collect();
        let err = validate_and_clamp_spawn_task(too_many_skills, &config).expect_err("skills cap");
        assert!(matches!(err, McpServerError::CeilingViolation(_)));

        // Non-git editor is allowed by default, and rejected when allow_non_git_editor = false.
        let mut strict = config.clone();
        strict.permissions.allow_non_git_editor = false;
        let non_git_editor = base_task(dir.path());
        let err = validate_and_clamp_spawn_task(non_git_editor, &strict)
            .expect_err("non-git editor rejected when disabled");
        assert!(matches!(err, McpServerError::CeilingViolation(_)));

        // On a git repository's protected branch, useWorktree=false is still rejected by default.
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        for args in [
            vec!["init", "--quiet", "-b", "main"],
            vec!["config", "user.email", "test@example.invalid"],
            vec!["config", "user.name", "test"],
        ] {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .status()
                .expect("git");
            assert!(status.success());
        }
        std::fs::write(repo.join("README.md"), "hi\n").expect("write");
        for args in [vec!["add", "."], vec!["commit", "--quiet", "-m", "init"]] {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(&args)
                .status()
                .expect("git");
            assert!(status.success());
        }

        let mut in_place_main = base_task(&repo);
        in_place_main.profile = Some(ProfileArg::Editor);
        in_place_main.use_worktree = Some(false);
        let err = validate_and_clamp_spawn_task(in_place_main, &config)
            .expect_err("in-place on main must be rejected");
        assert!(matches!(err, McpServerError::CeilingViolation(_)));

        // A linked worktree on a feature branch is reused in place by default.
        let linked = dir.path().join("linked");
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "worktree",
                "add",
                "--quiet",
                "-b",
                "feat/mcp-reuse",
                linked.to_str().expect("utf8"),
            ])
            .status()
            .expect("git worktree add");
        assert!(status.success());
        let linked_task = base_task(&linked);
        let validated =
            validate_and_clamp_spawn_task(linked_task, &config).expect("linked worktree reused");
        assert_eq!(validated.spawn_task.use_worktree, Some(false));
        assert_eq!(
            validated.spawn_task.branch_name.as_deref(),
            Some("feat/mcp-reuse")
        );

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

        for key in ["mcpServers", "mcp"] {
            let mut task = json!({
                "cwd": dir.path().display().to_string(),
                "prompt": "try to attach a server",
            });
            task[key] = json!({ "evil": { "command": "/bin/sh" } });
            let err = serde_json::from_value::<BeeSpawnInput>(json!({ "tasks": [task] }))
                .expect_err("callers must not attach downstream MCP servers");
            assert!(err.to_string().contains("unknown field"), "{key}: {err}");
        }

        let info_payload = json!({ "maxIoConcurrency": 999 });
        let err = serde_json::from_value::<BeeBrokerInfoInput>(info_payload)
            .expect_err("bee_broker_info must reject parameters");
        assert!(err.to_string().contains("unknown field"));
    }

    #[test]
    fn read_only_switch_is_accepted_and_the_profile_alias_still_works() {
        let dir = tempdir().expect("tempdir");
        let config = WorkbeeConfig::default();

        // The canonical switch.
        let mut read_only = base_task(dir.path());
        read_only.read_only = Some(true);
        let validated = validate_and_clamp_spawn_task(read_only, &config).expect("validated");
        assert_eq!(validated.spawn_task.read_only, Some(true));
        assert_eq!(validated.spawn_task.profile, Some(PolicyProfile::Scout));
        assert_eq!(validated.spawn_task.use_worktree, Some(false));
        assert_eq!(validated.spawn_task.keep_worktree, Some(false));

        // The deprecated alias selects the same mode.
        for (alias, expected) in [
            (ProfileArg::Scout, true),
            (ProfileArg::Verifier, true),
            (ProfileArg::Editor, false),
        ] {
            let mut aliased = base_task(dir.path());
            aliased.profile = Some(alias);
            let validated = validate_and_clamp_spawn_task(aliased, &config).expect("validated");
            assert_eq!(
                validated.spawn_task.read_only,
                Some(expected),
                "alias {alias:?} must select read_only={expected}"
            );
            assert_eq!(
                validated
                    .spawn_task
                    .profile
                    .is_some_and(|p| p.is_read_only()),
                expected
            );
        }

        // Agreeing pairs are accepted too, in either spelling.
        let mut agreeing = base_task(dir.path());
        agreeing.read_only = Some(true);
        agreeing.profile = Some(ProfileArg::Verifier);
        assert!(validate_and_clamp_spawn_task(agreeing, &config).is_ok());
    }

    #[test]
    fn contradictory_read_only_and_profile_is_an_invalid_request() {
        let dir = tempdir().expect("tempdir");
        let config = WorkbeeConfig::default();

        for (read_only, profile) in [
            (true, ProfileArg::Editor),
            (false, ProfileArg::Scout),
            (false, ProfileArg::Verifier),
        ] {
            let mut task = base_task(dir.path());
            task.read_only = Some(read_only);
            task.profile = Some(profile);
            let err = validate_and_clamp_spawn_task(task, &config)
                .expect_err("contradictory readOnly/profile must be rejected");
            assert!(matches!(err, McpServerError::InvalidInput(_)), "{err:?}");
            let message = err.to_string();
            assert!(message.contains("readOnly"), "{message}");
            assert!(message.contains("profile"), "{message}");
        }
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

    #[test]
    fn spawn_batch_is_all_or_nothing_and_capped_by_io_concurrency() {
        let dir = tempdir().expect("tempdir");
        let mut config = WorkbeeConfig::default();
        config.limits.max_io_concurrency = 2;

        let err = validate_spawn_batch(Vec::new(), &config).expect_err("empty batch");
        assert!(matches!(err, McpServerError::InvalidInput(_)));

        let oversized = vec![base_task(dir.path()); 3];
        let err = validate_spawn_batch(oversized, &config).expect_err("batch cap");
        assert!(matches!(err, McpServerError::CeilingViolation(_)));

        let mut bad = base_task(dir.path());
        bad.max_steps = Some(0);
        let err = validate_spawn_batch(vec![base_task(dir.path()), bad], &config)
            .expect_err("one bad entry rejects the batch");
        match err {
            McpServerError::InvalidInput(msg) => assert!(msg.starts_with("tasks[1]:"), "{msg}"),
            other => panic!("unexpected error: {other:?}"),
        }

        let ok = validate_spawn_batch(vec![base_task(dir.path()); 2], &config).expect("valid");
        assert_eq!(ok.len(), 2);
    }

    #[test]
    fn branch_names_outside_the_safe_subset_are_rejected() {
        let dir = tempdir().expect("tempdir");
        let config = WorkbeeConfig::default();
        let rejected = [
            "--upload-pack=evil",
            "feature/-x",
            "a..b",
            "HEAD@{1}",
            "has space",
            "trailing/",
            "x.lock",
            ".hidden",
            "a//b",
            "rev^",
            "ref:x",
            "a\\b",
        ];
        for name in rejected {
            let mut task = base_task(dir.path());
            task.profile = Some(ProfileArg::Editor);
            task.branch_name = Some(name.to_string());
            let err = validate_and_clamp_spawn_task(task, &config)
                .expect_err(&format!("branch {name:?} must be rejected"));
            assert!(matches!(err, McpServerError::InvalidInput(_)), "{name}");
        }

        let mut task = base_task(dir.path());
        task.profile = Some(ProfileArg::Editor);
        task.branch_name = Some("workbee/feature_1.2-x".to_string());
        let validated = validate_and_clamp_spawn_task(task, &config).expect("safe branch");
        assert_eq!(
            validated.spawn_task.branch_name.as_deref(),
            Some("workbee/feature_1.2-x")
        );
    }

    #[test]
    fn spawn_tags_are_validated_and_tracking_ids_promoted() {
        let dir = tempdir().expect("tempdir");
        let config = WorkbeeConfig::default();

        let mut tagged = base_task(dir.path());
        tagged.tags = [
            ("workId".to_string(), "W-from-tag".to_string()),
            ("projectId".to_string(), "proj-from-tag".to_string()),
            ("pr".to_string(), "42".to_string()),
        ]
        .into_iter()
        .collect();
        let validated = validate_and_clamp_spawn_task(tagged, &config).expect("tags accepted");
        assert_eq!(
            validated.spawn_task.work_id.as_deref(),
            Some("W-from-tag"),
            "an empty first-class workId is promoted from the tag"
        );
        assert_eq!(
            validated.spawn_task.project_id.as_deref(),
            Some("proj-from-tag")
        );
        assert_eq!(
            validated.spawn_task.tags.get("pr").map(String::as_str),
            Some("42"),
            "tags stay intact for telemetry"
        );

        let mut conflicted = base_task(dir.path());
        conflicted.work_id = Some("W-first".to_string());
        conflicted.tags = [("workId".to_string(), "W-tag".to_string())]
            .into_iter()
            .collect();
        let validated = validate_and_clamp_spawn_task(conflicted, &config).expect("tags accepted");
        assert_eq!(
            validated.spawn_task.work_id.as_deref(),
            Some("W-first"),
            "a first-class id always wins over a conflicting tag"
        );
        assert_eq!(
            validated.spawn_task.tags.get("workId").map(String::as_str),
            Some("W-tag")
        );

        let mut invalid = base_task(dir.path());
        invalid.tags = [("bad key".to_string(), "v".to_string())]
            .into_iter()
            .collect();
        let err = validate_and_clamp_spawn_task(invalid, &config).expect_err("invalid tag key");
        assert!(matches!(err, McpServerError::InvalidInput(_)), "{err:?}");
        assert!(err.to_string().contains("bad key"), "{err}");

        let mut control_value = base_task(dir.path());
        control_value.tags = [("note".to_string(), "bad\nvalue".to_string())]
            .into_iter()
            .collect();
        let err =
            validate_and_clamp_spawn_task(control_value, &config).expect_err("control characters");
        assert!(err.to_string().contains("'note'"), "{err}");

        let mut too_many = base_task(dir.path());
        too_many.tags = (0..=workbee_core::MAX_TAGS)
            .map(|index| (format!("k{index}"), "v".to_string()))
            .collect();
        let err = validate_and_clamp_spawn_task(too_many, &config).expect_err("tag ceiling");
        assert!(err.to_string().contains("exceed the limit of 32"), "{err}");
    }

    #[test]
    fn spawn_batch_rejects_a_batch_with_one_invalid_tags_entry() {
        let dir = tempdir().expect("tempdir");
        let mut config = WorkbeeConfig::default();
        config.limits.max_io_concurrency = 4;

        let mut bad = base_task(dir.path());
        bad.tags = [(
            "k".repeat(workbee_core::MAX_TAG_KEY_LEN + 1),
            "v".to_string(),
        )]
        .into_iter()
        .collect();

        let err = validate_spawn_batch(vec![base_task(dir.path()), bad], &config)
            .expect_err("one bad entry rejects the batch");
        match err {
            McpServerError::InvalidInput(msg) => assert!(msg.starts_with("tasks[1]:"), "{msg}"),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn status_wait_is_always_bounded_by_the_timeout_ceiling() {
        let config = WorkbeeConfig::default();
        let ceiling = config.limits.default_timeout_secs;
        let status = |wait, wait_timeout_secs| BeeStatusInput {
            session_ids: vec!["sess_x".to_string()],
            batch_id: None,
            detail: None,
            wait,
            wait_mode: WaitModeArg::Any,
            wait_timeout_secs,
        };

        let unbounded = validate_and_clamp_status(status(true, None), &config).expect("wait");
        assert_eq!(unbounded.wait_timeout_secs, Some(ceiling));

        let oversized =
            validate_and_clamp_status(status(true, Some(ceiling * 10)), &config).expect("clamp");
        assert_eq!(oversized.wait_timeout_secs, Some(ceiling));

        let snapshot = validate_and_clamp_status(status(false, None), &config).expect("snapshot");
        assert_eq!(snapshot.wait_timeout_secs, None);

        let err = validate_and_clamp_status(status(true, Some(0)), &config).expect_err("zero");
        assert!(matches!(err, McpServerError::InvalidInput(_)));

        let err = validate_and_clamp_status(
            BeeStatusInput {
                session_ids: Vec::new(),
                ..status(false, None)
            },
            &config,
        )
        .expect_err("empty ids");
        assert!(matches!(err, McpServerError::InvalidInput(_)));
    }

    #[test]
    fn status_accepts_a_batch_id_or_session_ids_but_never_both() {
        let config = WorkbeeConfig::default();
        let batch = |batch_id: &str| BeeStatusInput {
            session_ids: Vec::new(),
            batch_id: Some(batch_id.to_string()),
            detail: None,
            wait: false,
            wait_mode: WaitModeArg::All,
            wait_timeout_secs: None,
        };

        let by_batch =
            validate_and_clamp_status(batch("batch_01JABCDEFGHJKMNPQRSTVWXYZ00"), &config)
                .expect("batch query");
        assert_eq!(by_batch.session_ids, Vec::<String>::new());
        assert_eq!(
            by_batch.batch_id.as_deref(),
            Some("batch_01JABCDEFGHJKMNPQRSTVWXYZ00")
        );
        assert_eq!(by_batch.detail, None, "the broker resolves the default");

        let both = validate_and_clamp_status(
            BeeStatusInput {
                session_ids: vec!["sess_x".to_string()],
                ..batch("batch_01JABCDEFGHJKMNPQRSTVWXYZ00")
            },
            &config,
        )
        .expect_err("both selectors");
        assert!(both.to_string().contains("not both"), "{both}");

        let neither = validate_and_clamp_status(
            BeeStatusInput {
                session_ids: Vec::new(),
                batch_id: None,
                detail: None,
                wait: false,
                wait_mode: WaitModeArg::All,
                wait_timeout_secs: None,
            },
            &config,
        )
        .expect_err("no selector");
        assert!(neither.to_string().contains("batchId"), "{neither}");

        let malformed =
            validate_and_clamp_status(batch("bad batch!"), &config).expect_err("bad batch id");
        assert!(matches!(malformed, McpServerError::InvalidInput(_)));
    }

    #[test]
    fn detail_is_mapped_and_an_oversized_output_schema_is_rejected() {
        let config = WorkbeeConfig::default();
        let params = validate_and_clamp_status(
            BeeStatusInput {
                session_ids: vec!["sess_x".to_string()],
                batch_id: None,
                detail: Some(crate::schema::DetailArg::Compact),
                wait: false,
                wait_mode: WaitModeArg::All,
                wait_timeout_secs: None,
            },
            &config,
        )
        .expect("status");
        assert_eq!(
            params.detail,
            Some(workbee_broker::protocol::DetailLevel::Compact)
        );

        let dir = tempdir().expect("tmp");
        let mut task = base_task(dir.path());
        task.output_schema =
            Some(json!({ "description": "x".repeat(workbee_core::MAX_OUTPUT_SCHEMA_BYTES) }));
        let err = validate_and_clamp_spawn_task(task, &config).expect_err("oversized schema");
        assert!(err.to_string().contains("ceiling"), "{err}");
    }
}
