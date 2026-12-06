//! Translation between WorkBee's broker vocabulary and ACP v1 wire types.

use agent_client_protocol::v1::schema::{IdleStopReason, Meta, StopReason as AcpStopReason};
use serde_json::{Map, Value, json};
use workbee_broker::protocol::SessionStatus as BrokerStatus;
use workbee_core::StopReason as BrokerStopReason;

use crate::options::ResolvedSession;

/// Maps a canonical broker stop reason onto the ACP v1 turn outcome.
///
/// ACP has no timeout, loop-breaker or policy-denial outcome, so every non-successful reason that
/// is not a step ceiling or a cancellation reports `refusal`: the turn produced no applicable
/// result and the client should not treat it as a successful end of turn. The exact broker reason
/// stays available in `_meta.telemetry.stopReason`.
pub fn acp_stop_reason(reason: BrokerStopReason) -> AcpStopReason {
    match reason {
        BrokerStopReason::Completed => AcpStopReason::EndTurn,
        BrokerStopReason::MaxSteps => AcpStopReason::MaxTurnRequests,
        BrokerStopReason::Cancelled => AcpStopReason::Cancelled,
        BrokerStopReason::Timeout
        | BrokerStopReason::LoopBreaker
        | BrokerStopReason::PolicyDenied
        | BrokerStopReason::Failed => AcpStopReason::Refusal,
    }
}

/// Maps a v1 turn outcome onto the subagent idle-state stop reason.
///
/// `subagent_update` reports child activity with its own stop-reason enum, which mirrors the v1
/// turn outcomes.
pub fn idle_stop_reason(reason: AcpStopReason) -> IdleStopReason {
    match reason {
        AcpStopReason::EndTurn => IdleStopReason::EndTurn,
        AcpStopReason::MaxTokens => IdleStopReason::MaxTokens,
        AcpStopReason::MaxTurnRequests => IdleStopReason::MaxTurnRequests,
        AcpStopReason::Refusal => IdleStopReason::Refusal,
        AcpStopReason::Cancelled => IdleStopReason::Cancelled,
        _ => IdleStopReason::Refusal,
    }
}

/// Builds the `_meta` payload returned with a completed `session/prompt` response.
///
/// The summary is condensed on purpose: callers receive counters plus the worktree the broker
/// used, never raw logs.
pub fn telemetry_meta(
    status: &BrokerStatus,
    resolved: &ResolvedSession,
    broker_session: &str,
) -> Meta {
    let summary = status.telemetry_summary.clone().unwrap_or_default();
    // A finished snapshot always carries a stop reason; the fallback keeps the summary total if a
    // future broker build reports a settled session without one.
    let stop_reason = status.stop_reason.unwrap_or(BrokerStopReason::Failed);

    let mut telemetry = Map::new();
    telemetry.insert("sessionId".to_string(), json!(broker_session));
    telemetry.insert("profile".to_string(), json!(status.profile));
    telemetry.insert("stopReason".to_string(), json!(stop_reason));
    telemetry.insert(
        "acpStopReason".to_string(),
        json!(acp_stop_reason(stop_reason)),
    );
    telemetry.insert("steps".to_string(), json!(summary.steps));
    telemetry.insert("maxSteps".to_string(), json!(summary.max_steps));
    telemetry.insert("timeoutSecs".to_string(), json!(resolved.timeout_secs));
    telemetry.insert(
        "maxContextTokens".to_string(),
        json!(resolved.max_context_tokens),
    );
    telemetry.insert("durationMs".to_string(), json!(summary.duration_ms));
    telemetry.insert(
        "execQueueWaitMs".to_string(),
        json!(summary.exec_queue_wait_ms),
    );
    telemetry.insert("ramThrottleMs".to_string(), json!(summary.ram_throttle_ms));
    telemetry.insert(
        "cacheHits".to_string(),
        json!(summary.broker_read_cache_hits),
    );
    telemetry.insert(
        "cacheMisses".to_string(),
        json!(summary.broker_read_cache_misses),
    );
    telemetry.insert("tokens".to_string(), json!(summary.tokens));
    telemetry.insert("budget".to_string(), json!(resolved.budget));
    telemetry.insert("clampedFields".to_string(), json!(resolved.clamped));
    telemetry.insert(
        "ignoredDirectives".to_string(),
        json!(resolved.ignored_directives),
    );
    telemetry.insert("mcpServers".to_string(), json!(resolved.mcp_servers));
    // Tracking data is echoed verbatim and only when present, so a caller without an external
    // work tracker sees no placeholder fields.
    if let Some(work_id) = resolved.work_id.as_ref() {
        telemetry.insert("workId".to_string(), json!(work_id));
    }
    if let Some(project_id) = resolved.project_id.as_ref() {
        telemetry.insert("projectId".to_string(), json!(project_id));
    }
    if !resolved.tags.is_empty() {
        telemetry.insert("tags".to_string(), json!(resolved.tags));
    }
    if let Some(commit) = status.base_commit.as_ref() {
        telemetry.insert("baseCommit".to_string(), json!(commit));
    }
    if let Some(commit) = status.completed_commit.as_ref() {
        telemetry.insert("completedCommit".to_string(), json!(commit));
    }
    if let Some(path) = status.worktree_path.as_ref() {
        telemetry.insert(
            "worktreePath".to_string(),
            Value::from(path.to_string_lossy().into_owned()),
        );
    }
    if let Some(branch) = status.branch_name.as_ref() {
        telemetry.insert("branchName".to_string(), Value::from(branch.clone()));
    }
    if let Some(pr_url) = status.pr_url.as_ref() {
        telemetry.insert("prUrl".to_string(), Value::from(pr_url.clone()));
    }

    let mut meta = Map::new();
    meta.insert("telemetry".to_string(), Value::Object(telemetry));
    meta
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use chrono::Utc;
    use serde_json::json;
    use workbee_broker::protocol::{SessionState, SessionTelemetrySummary};
    use workbee_core::PolicyProfile;

    use super::*;

    fn status() -> BrokerStatus {
        BrokerStatus {
            session_id: "sess_test".to_string(),
            state: SessionState::Finished,
            stop_reason: Some(BrokerStopReason::MaxSteps),
            profile: PolicyProfile::Editor,
            steps: 6,
            max_steps: 6,
            created_at: Utc::now(),
            started_at: Some(Utc::now()),
            ended_at: Some(Utc::now()),
            elapsed_ms: 42,
            queue_wait_ms: 1,
            work_id: None,
            project_id: None,
            worktree_path: Some(PathBuf::from("/tmp/worktree")),
            branch_name: Some("workbee/sess_test".to_string()),
            base_commit: Some("a".repeat(40)),
            completed_commit: Some("b".repeat(40)),
            pr_url: None,
            tags: workbee_core::Tags::new(),
            summary: Some("stopped at the step ceiling".to_string()),
            caller: None,
            repo_root: None,
            prompt_preview: None,
            model: None,
            telemetry_summary: Some(SessionTelemetrySummary {
                steps: 6,
                max_steps: 6,
                duration_ms: 42,
                exec_queue_wait_ms: 3,
                ram_throttle_ms: 0,
                broker_read_cache_hits: 2,
                broker_read_cache_misses: 1,
                tokens: workbee_core::TokenMetrics {
                    input: 100,
                    cache_read: 40,
                    cache_write: 10,
                    output: 7,
                },
            }),
            cancel_requested: false,
        }
    }

    fn resolved() -> ResolvedSession {
        ResolvedSession {
            cwd: PathBuf::from("/tmp"),
            profile: PolicyProfile::Editor,
            budget: workbee_core::Budget::Deep,
            scope_paths: vec!["src/**".to_string()],
            model: None,
            project_id: Some("P-1".to_string()),
            work_id: Some("W-1".to_string()),
            tags: workbee_core::Tags::from([("team".to_string(), "core".to_string())]),
            skills: Vec::new(),
            use_worktree: true,
            keep_worktree: false,
            branch_name: None,
            max_steps: 6,
            timeout_secs: 30,
            max_context_tokens: 2_000,
            clamped: vec!["maxSteps".to_string()],
            ignored_directives: vec!["profile: not settable from a prompt directive".to_string()],
            mcp_servers: 1,
            system_prompt_append: None,
            additional_directories: Vec::new(),
        }
    }

    #[test]
    fn every_broker_stop_reason_maps_onto_a_v1_outcome() {
        assert_eq!(
            acp_stop_reason(BrokerStopReason::Completed),
            AcpStopReason::EndTurn
        );
        assert_eq!(
            acp_stop_reason(BrokerStopReason::MaxSteps),
            AcpStopReason::MaxTurnRequests
        );
        assert_eq!(
            acp_stop_reason(BrokerStopReason::Cancelled),
            AcpStopReason::Cancelled
        );
        for reason in [
            BrokerStopReason::Timeout,
            BrokerStopReason::LoopBreaker,
            BrokerStopReason::PolicyDenied,
            BrokerStopReason::Failed,
        ] {
            assert_eq!(acp_stop_reason(reason), AcpStopReason::Refusal);
        }
    }

    #[test]
    fn idle_stop_reasons_mirror_the_turn_outcome() {
        assert_eq!(
            idle_stop_reason(AcpStopReason::EndTurn),
            IdleStopReason::EndTurn
        );
        assert_eq!(
            idle_stop_reason(AcpStopReason::MaxTurnRequests),
            IdleStopReason::MaxTurnRequests
        );
        assert_eq!(
            idle_stop_reason(AcpStopReason::Cancelled),
            IdleStopReason::Cancelled
        );
        assert_eq!(
            idle_stop_reason(AcpStopReason::Refusal),
            IdleStopReason::Refusal
        );
    }

    #[test]
    fn telemetry_meta_carries_counters_tracking_and_worktree() {
        let meta = telemetry_meta(&status(), &resolved(), "sess_test");
        assert_eq!(
            serde_json::Value::Object(meta),
            json!({
                "telemetry": {
                    "sessionId": "sess_test",
                    "profile": "editor",
                    "stopReason": "max_steps",
                    "acpStopReason": "max_turn_requests",
                    "steps": 6,
                    "maxSteps": 6,
                    "timeoutSecs": 30,
                    "maxContextTokens": 2000,
                    "durationMs": 42,
                    "execQueueWaitMs": 3,
                    "ramThrottleMs": 0,
                    "cacheHits": 2,
                    "cacheMisses": 1,
                    "tokens": { "input": 100, "cacheRead": 40, "cacheWrite": 10, "output": 7 },
                    "budget": "deep",
                    "clampedFields": ["maxSteps"],
                    "ignoredDirectives": ["profile: not settable from a prompt directive"],
                    "mcpServers": 1,
                    "workId": "W-1",
                    "projectId": "P-1",
                    "tags": { "team": "core" },
                    "baseCommit": "a".repeat(40),
                    "completedCommit": "b".repeat(40),
                    "worktreePath": "/tmp/worktree",
                    "branchName": "workbee/sess_test"
                }
            })
        );
    }
}
