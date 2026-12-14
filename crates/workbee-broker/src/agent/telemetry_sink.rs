//! Telemetry and transcript sinks: the v1 run record written at every terminal
//! state, including runs that fail before the loop starts.

use std::sync::atomic::Ordering;

use chrono::{DateTime, Utc};
use workbee_core::{
    CacheMetrics, CodeModeMetrics, FrozenPrefix, GuardrailMetrics, LoadedRules, PrefixHashGuard,
    RulesSource, RunTelemetry, StopReason, TelemetryWriter, TokenMetrics, TranscriptRole,
    TranscriptWriter, format_blake3_hash, generate_run_id,
};

use crate::worktree::completed_commit;

use super::{AgentError, AgentLoopRunner, AgentSession, SessionTask, transcript_entry};

fn session_completed_commit(task: &SessionTask) -> Option<String> {
    let git_dir = task.worktree_path.as_deref().or_else(|| {
        task.base_commit
            .as_deref()
            .map(|_| task.working_dir.as_path())
    })?;
    completed_commit(git_dir, task.base_commit.as_deref())
}

impl AgentLoopRunner {
    /// Writes a minimal, valid v1 record when a run fails before the loop can start.
    ///
    /// The frozen prefix was never assembled, so the record carries the deterministic default
    /// prefix hash and zeroed counters rather than fabricating observed values.
    pub(super) fn write_failure_telemetry(
        &self,
        task: &SessionTask,
        started_at: &DateTime<Utc>,
        stop_reason: StopReason,
        summary: &str,
    ) -> Result<(), AgentError> {
        let ended_at = Utc::now();
        let empty_rules = LoadedRules {
            source: RulesSource::None,
            path: None,
            content: String::new(),
            content_hash: format_blake3_hash(b""),
            estimated_tokens: 0,
            truncated: false,
            warnings: Vec::new(),
        };
        let default_prefix = FrozenPrefix::assemble_default(&empty_rules, "");
        let prefix_hash = PrefixHashGuard::new(&default_prefix)
            .expected_hash()
            .to_string();
        let telemetry = RunTelemetry {
            schema_version: workbee_core::SCHEMA_VERSION,
            run_id: generate_run_id(),
            session_id: task.session_id.clone(),
            project_id: task.project_id.clone(),
            work_id: task.work_id.clone(),
            project_root: task.repo_root.to_string_lossy().into_owned(),
            worktree_path: task
                .worktree_path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            branch_name: task.branch_name.clone(),
            base_commit: task.base_commit.clone(),
            completed_commit: session_completed_commit(task),
            tags: task.tags.clone(),
            harness: "workbee".to_string(),
            harness_version: env!("CARGO_PKG_VERSION").to_string(),
            model: self
                .config
                .endpoint_for(task.limits.profile, task.model.as_deref())
                .map(|endpoint| endpoint.model)
                .unwrap_or_else(|| task.model.clone().unwrap_or_default()),
            profile: task.limits.profile,
            prompt_prefix_hash: prefix_hash,
            started_at: *started_at,
            ended_at,
            duration_ms: (ended_at - *started_at).num_milliseconds().max(0) as u64,
            stop_reason,
            steps: 0,
            max_steps: task.limits.max_steps,
            tokens: TokenMetrics::default(),
            cache: CacheMetrics::default(),
            code_mode: CodeModeMetrics::default(),
            guardrails: GuardrailMetrics {
                policy_denies: u32::from(stop_reason == StopReason::PolicyDenied),
                ..GuardrailMetrics::default()
            },
        };
        telemetry.validate()?;
        let retention = self.config.storage.retention();
        TelemetryWriter::new(
            self.config.storage.data_dir().join("telemetry.jsonl"),
            retention,
        )
        .append(&telemetry)?;
        let transcript = vec![transcript_entry(
            &task.session_id,
            &telemetry.run_id,
            task.work_id.as_deref(),
            0,
            TranscriptRole::System,
            None,
            format!("session failed before the agent loop started: {summary}"),
        )];
        TranscriptWriter::new(
            self.config.storage.transcripts_dir(),
            retention.transcripts_mode,
        )
        .write_session(&task.session_id, stop_reason, &transcript)?;
        Ok(())
    }
}

/// Counters the session outcome needs after the run record was written.
pub(super) struct RunRecord {
    pub hits: u64,
    pub misses: u64,
    pub duration_ms: u64,
}

/// Writes the v1 telemetry record and transcript of a finished session.
pub(super) fn record_run(
    session: &AgentSession,
    started_at: DateTime<Utc>,
    stop_reason: StopReason,
) -> Result<RunRecord, AgentError> {
    let ended_at = Utc::now();
    let duration_ms = (ended_at - started_at).num_milliseconds().max(0) as u64;
    let (hits, misses) = session.meter.cache_counts();
    let cache_rejections = session.cache_rejections.load(Ordering::Relaxed);
    let code_mode = session.engine.metrics();
    let retention = session.storage.retention().clone();
    let telemetry = RunTelemetry {
        schema_version: workbee_core::SCHEMA_VERSION,
        run_id: session.run_id.clone(),
        session_id: session.task.session_id.clone(),
        project_id: session.task.project_id.clone(),
        work_id: session.task.work_id.clone(),
        project_root: session.repo_root.to_string_lossy().into_owned(),
        worktree_path: session
            .task
            .worktree_path
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        branch_name: session.task.branch_name.clone(),
        base_commit: session.task.base_commit.clone(),
        completed_commit: session_completed_commit(&session.task),
        tags: session.task.tags.clone(),
        harness: "workbee".to_string(),
        harness_version: env!("CARGO_PKG_VERSION").to_string(),
        model: session.llm.config().model.clone(),
        profile: session.task.limits.profile,
        prompt_prefix_hash: session.prefix_guard.expected_hash().to_string(),
        started_at,
        ended_at,
        duration_ms,
        stop_reason,
        steps: session.meter.steps(),
        max_steps: session.task.limits.max_steps,
        tokens: TokenMetrics {
            input: session.tokens.input,
            cache_read: session.tokens.cache_read,
            cache_write: session.tokens.cache_write,
            output: session.tokens.output,
        },
        cache: CacheMetrics::new(
            session.tokens.input,
            session.tokens.cache_read,
            session.prefix_guard.drift_count(),
            hits,
            misses,
            cache_rejections,
        ),
        code_mode: CodeModeMetrics {
            output_spill_count: session
                .spill_guard
                .spill_count()
                .max(code_mode.output_spill_count),
            ..code_mode
        },
        guardrails: GuardrailMetrics {
            policy_denies: session.policy_denies,
            loop_breaker_trips: session.breaker.trips(),
            compaction_count: session.compaction_count,
            exec_queue_wait_ms: session.meter.exec_queue_wait_ms(),
            ram_throttle_ms: session.meter.ram_throttle_ms(),
        },
    };
    telemetry.validate()?;

    let telemetry_path = session.storage.data_dir().join("telemetry.jsonl");
    TelemetryWriter::new(telemetry_path, &retention).append(&telemetry)?;
    TranscriptWriter::new(
        session.storage.transcripts_dir(),
        retention.transcripts_mode,
    )
    .write_session(&session.task.session_id, stop_reason, &session.transcript)?;
    Ok(RunRecord {
        hits,
        misses,
        duration_ms,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::Arc;

    use tokio_util::sync::CancellationToken;
    use workbee_core::PolicyProfile;

    use super::*;
    use crate::cost::{CostCaps, CostLedger};
    use crate::protocol::EffectiveLimits;

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn make_task(
        working_dir: PathBuf,
        worktree_path: Option<PathBuf>,
        base_commit: Option<String>,
    ) -> SessionTask {
        SessionTask {
            session_id: "sess_test".to_string(),
            working_dir: working_dir.clone(),
            repo_root: working_dir,
            prompt: "test".to_string(),
            images: Vec::new(),
            model: None,
            project_id: None,
            work_id: None,
            tags: BTreeMap::new(),
            scope_paths: vec!["**".to_string()],
            limits: EffectiveLimits {
                profile: PolicyProfile::Editor,
                max_steps: 4,
                timeout_secs: 60,
                max_context_tokens: 1024,
                use_worktree: false,
                keep_worktree: false,
                allow_publish_pr: false,
                skills: Vec::new(),
            },
            acceptance: Vec::new(),
            env: BTreeMap::new(),
            worktree_path,
            branch_name: Some("feat/test".to_string()),
            base_commit,
            system_prompt_append: None,
            additional_directories: Vec::new(),
            batch_id: None,
            output_schema: None,
            cost: Arc::new(CostLedger::new(CostCaps::default(), None)),
            cancel: CancellationToken::new(),
        }
    }

    #[test]
    fn session_completed_commit_tracks_reused_external_worktree_commits() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        git(&repo, &["init", "-b", "main"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        git(&repo, &["config", "user.name", "Test"]);
        std::fs::write(repo.join("a.txt"), "one\n").expect("write");
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "initial"]);
        let base = git(&repo, &["rev-parse", "HEAD"]);

        let linked = tmp.path().join("linked");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "feat/reused",
                linked.to_str().expect("utf8"),
                "HEAD",
            ],
        );

        // Read-only session (no worktree_path, no base_commit) stays None.
        let readonly_task = make_task(linked.clone(), None, None);
        assert_eq!(session_completed_commit(&readonly_task), None);

        // Reused external worktree with unchanged HEAD stays None.
        let reused_task = make_task(linked.clone(), None, Some(base.clone()));
        assert_eq!(session_completed_commit(&reused_task), None);

        // After committing inside the reused external worktree, completed_commit reports new HEAD.
        std::fs::write(linked.join("a.txt"), "two\n").expect("write");
        git(&linked, &["add", "."]);
        git(&linked, &["commit", "-m", "second"]);
        let new_head = git(&linked, &["rev-parse", "HEAD"]);
        assert_ne!(new_head, base);
        assert_eq!(
            session_completed_commit(&reused_task).as_deref(),
            Some(new_head.as_str())
        );
    }
}
