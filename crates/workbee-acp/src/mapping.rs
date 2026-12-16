//! Translation between WorkBee's broker vocabulary and ACP v1 wire types.
//!
//! The broker streams structured lifecycle events; this module decides which ACP `session/update`
//! each one becomes, so a client like T3 Code can render tool cards, a thought log, and a context
//! meter instead of one undifferentiated wall of assistant text.

use agent_client_protocol::v1::schema::{
    Content, ContentBlock, ContentChunk, Diff, IdleStopReason, Meta, SessionUpdate,
    StopReason as AcpStopReason, TextContent, ToolCall as AcpToolCall, ToolCallContent, ToolCallId,
    ToolCallLocation, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind, UsageUpdate,
};
use serde_json::{Map, Value, json};
use workbee_broker::protocol::{
    AgentProgress, AgentThought, BrokerSandboxAction, SandboxActionKind, SandboxActionPhase,
    SessionStatus as BrokerStatus, TokenUsageUpdate, ToolCallFinished, ToolCallOutcome,
    ToolCallStarted,
};
use workbee_core::StopReason as BrokerStopReason;

use crate::options::ResolvedSession;

/// Maps a canonical broker stop reason onto the ACP v1 turn outcome.
///
/// ACP has no timeout, stall, loop-breaker, context-exhaustion or policy-denial outcome, so every
/// non-successful reason that is not a step ceiling or a cancellation reports `refusal`: the turn
/// produced no applicable result and the client should not treat it as a successful end of turn.
/// The exact broker reason stays available in `_meta.telemetry.stopReason`.
pub fn acp_stop_reason(reason: BrokerStopReason) -> AcpStopReason {
    match reason {
        BrokerStopReason::Completed => AcpStopReason::EndTurn,
        BrokerStopReason::MaxSteps => AcpStopReason::MaxTurnRequests,
        BrokerStopReason::Cancelled => AcpStopReason::Cancelled,
        BrokerStopReason::Stalled
        | BrokerStopReason::Timeout
        | BrokerStopReason::LoopBreaker
        | BrokerStopReason::PolicyDenied
        | BrokerStopReason::ContextExhausted
        | BrokerStopReason::Failed => AcpStopReason::Refusal,
    }
}

/// Maps one finished turn onto the ACP outcome, honouring graceful max-step reporting.
///
/// When `[acp].graceful_max_steps_as_end_turn` is on (the default) a `MaxSteps` turn that still
/// produced a non-empty summary is reported as `EndTurn`: the caller received the model's report,
/// so marking the turn `max_turn_requests` (which T3 Code renders as `[failed]`) hides a complete
/// answer. The precise reason stays in `_meta.telemetry.stopReason = "max_steps"`.
pub fn turn_stop_reason(
    reason: BrokerStopReason,
    summary: Option<&str>,
    graceful_max_steps_as_end_turn: bool,
) -> AcpStopReason {
    if reason == BrokerStopReason::MaxSteps
        && graceful_max_steps_as_end_turn
        && summary.is_some_and(|summary| !summary.trim().is_empty())
    {
        return AcpStopReason::EndTurn;
    }
    acp_stop_reason(reason)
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
/// used, never raw logs. `graceful_max_steps_as_end_turn` mirrors `[acp]` so the reported
/// `acpStopReason` matches the one the response carries.
pub fn telemetry_meta(
    status: &BrokerStatus,
    resolved: &ResolvedSession,
    broker_session: &str,
    graceful_max_steps_as_end_turn: bool,
) -> Meta {
    let summary = status.telemetry_summary.clone().unwrap_or_default();
    // A finished snapshot always carries a stop reason; the fallback keeps the summary total if a
    // future broker build reports a settled session without one.
    let stop_reason = status.stop_reason.unwrap_or(BrokerStopReason::Failed);
    let turn_stop = turn_stop_reason(
        stop_reason,
        status.summary.as_deref(),
        graceful_max_steps_as_end_turn,
    );

    let mut telemetry = Map::new();
    telemetry.insert("sessionId".to_string(), json!(broker_session));
    telemetry.insert("profile".to_string(), json!(status.profile));
    telemetry.insert("stopReason".to_string(), json!(stop_reason));
    telemetry.insert("acpStopReason".to_string(), json!(turn_stop));
    if stop_reason == BrokerStopReason::MaxSteps && turn_stop == AcpStopReason::EndTurn {
        // The step ceiling stopped the loop, but the report it produced was delivered as the
        // turn's answer instead of as a failure.
        telemetry.insert("gracefulMaxSteps".to_string(), json!(true));
    }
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

/// Maps one broker step-progress event onto an agent-thought chunk.
///
/// Progress is a log, never the answer: everything the broker reports about a running step lands
/// in `agent_thought_chunk` (with a newline) instead of the assistant message stream.
pub fn progress_update(progress: &AgentProgress) -> Option<SessionUpdate> {
    progress_text(progress).map(|text| thought_update(&text))
}

/// Flattens one broker step-progress event into a single log line.
///
/// Returns `None` for events that carry no information; those must not reach a client.
pub fn progress_text(progress: &AgentProgress) -> Option<String> {
    if is_noise_progress(progress) {
        return None;
    }
    let message = progress.message.trim();
    if message.is_empty() {
        return None;
    }
    Some(if progress.step == 0 {
        format!("[{}] {message}", progress.phase)
    } else {
        format!("[{}] step {}: {message}", progress.phase, progress.step)
    })
}

/// Returns `true` when a progress event carries no information worth showing to a user.
///
/// `llm_response` only ever announced that the stream ended, which says nothing about the work and
/// used to flood the transcript of every client.
pub fn is_noise_progress(progress: &AgentProgress) -> bool {
    matches!(
        (progress.phase.as_str(), progress.message.trim()),
        ("llm_response", "stream completed") | ("llm_response", "stream complete")
    )
}

/// Wraps model reasoning, or a progress line, as an agent-thought chunk.
pub fn thought_update(text: &str) -> SessionUpdate {
    SessionUpdate::AgentThoughtChunk(chunk(text))
}

/// Wraps the final answer as an agent-message chunk.
pub fn message_update(text: &str) -> SessionUpdate {
    SessionUpdate::AgentMessageChunk(chunk(text))
}

/// Maps a broker thought event onto an agent-thought chunk, dropping empty text.
pub fn thought_event_update(thought: &AgentThought) -> Option<SessionUpdate> {
    let text = thought.text.trim();
    (!text.is_empty()).then(|| thought_update(text))
}

/// Maps a broker tool-call start onto an ACP `ToolCall`, opening an in-progress card.
pub fn tool_call_update(started: &ToolCallStarted) -> SessionUpdate {
    let call = AcpToolCall::new(
        ToolCallId::new(started.call_id.clone()),
        tool_title(&started.tool_name),
    )
    .name(started.tool_name.clone())
    .kind(tool_kind(&started.tool_name))
    .status(ToolCallStatus::InProgress)
    .raw_input(tool_arguments(&started.arguments));
    SessionUpdate::ToolCall(call)
}

/// Maps a broker tool-call result onto an ACP `ToolCallUpdate`, closing the card.
pub fn tool_call_finished_update(finished: &ToolCallFinished) -> SessionUpdate {
    let status = match finished.status {
        ToolCallOutcome::Completed => ToolCallStatus::Completed,
        ToolCallOutcome::Failed => ToolCallStatus::Failed,
    };
    let mut fields = ToolCallUpdateFields::new().status(status);
    if let Some(title) = sandbox_step_title(finished) {
        fields = fields.title(title);
    }
    if let Some(output) = finished.output.as_deref() {
        fields = fields
            .raw_output(json!({ "output": output, "truncated": finished.truncated }))
            .content(vec![tool_content(output)]);
    }
    if let Some(error) = finished.error.as_deref() {
        fields = fields
            .raw_output(json!({ "error": error, "truncated": finished.truncated }))
            .content(vec![tool_content(error)]);
    }
    let mut meta = Map::new();
    if let Some(read_only_calls) = finished.read_only_calls {
        let mut workbee = Map::new();
        workbee.insert("readOnlyCalls".to_string(), json!(read_only_calls));
        meta.insert("workbee".to_string(), Value::Object(workbee));
    }
    let update = ToolCallUpdate::new(ToolCallId::new(finished.call_id.clone()), fields);
    if meta.is_empty() {
        SessionUpdate::ToolCallUpdate(update)
    } else {
        SessionUpdate::ToolCallUpdate(update.meta(meta))
    }
}

/// Maps one token-usage event onto an ACP `UsageUpdate` (context tokens used, window size).
///
/// ACP v1 only standardises `used`/`size`, so the provider's prompt-cache counters travel in
/// `_meta`: clients that understand them can show cache reads/writes and the per-response
/// prompt-cache hit rate without a WorkBee-specific update kind.
pub fn usage_update(usage: &TokenUsageUpdate) -> SessionUpdate {
    let prompt_cache_hit_rate = if usage.input_tokens == 0 {
        0.0
    } else {
        usage.cache_read_tokens as f64 / usage.input_tokens as f64
    };
    let mut meta = Map::new();
    meta.insert(
        "cacheReadTokens".to_string(),
        json!(usage.cache_read_tokens),
    );
    meta.insert(
        "cacheWriteTokens".to_string(),
        json!(usage.cache_write_tokens),
    );
    meta.insert(
        "promptCacheHitRate".to_string(),
        json!(prompt_cache_hit_rate),
    );
    SessionUpdate::UsageUpdate(
        UsageUpdate::new(usage.context_used_tokens, usage.context_size_tokens).meta(meta),
    )
}

/// Builds the `_meta.workbee` object that links a child card to its outer `execute_code` card.
fn sandbox_parent_meta(parent_call_id: &str) -> Meta {
    let mut workbee = Map::new();
    workbee.insert(
        "parentToolCallId".to_string(),
        Value::String(parent_call_id.to_string()),
    );
    let mut meta = Map::new();
    meta.insert("workbee".to_string(), Value::Object(workbee));
    meta
}

fn sandbox_tool_kind(kind: SandboxActionKind) -> ToolKind {
    match kind {
        SandboxActionKind::Edit => ToolKind::Edit,
        SandboxActionKind::Delete => ToolKind::Delete,
        SandboxActionKind::Move => ToolKind::Move,
        SandboxActionKind::Execute => ToolKind::Execute,
        SandboxActionKind::PublishPr | SandboxActionKind::Other | SandboxActionKind::Unknown => {
            ToolKind::Other
        }
    }
}

fn sandbox_locations(action: &BrokerSandboxAction) -> Vec<ToolCallLocation> {
    let lines = &action.action.lines;
    action
        .action
        .paths
        .iter()
        .enumerate()
        .map(|(index, path)| {
            let line = lines.get(index).or_else(|| lines.first()).copied();
            let mut location = ToolCallLocation::new(path.clone());
            if let Some(line) = line {
                location = location.line(line);
            }
            location
        })
        .collect()
}

fn sandbox_content(action: &BrokerSandboxAction) -> Vec<ToolCallContent> {
    let detail = &action.action;
    if detail.phase != SandboxActionPhase::Finished {
        return Vec::new();
    }
    let mut content = Vec::new();
    if detail.kind == SandboxActionKind::Edit
        && let (Some(path), Some(new_text)) = (detail.paths.first(), detail.new_text.as_deref())
    {
        let mut diff = Diff::new(path.clone(), new_text);
        if let Some(old_text) = detail.old_text.as_deref() {
            diff = diff.old_text(old_text);
        }
        content.push(ToolCallContent::Diff(diff));
    }
    if let Some(text) = detail
        .output_preview
        .as_deref()
        .or(detail.url.as_deref())
        .or(detail.error.as_deref())
    {
        content.push(tool_content(text));
    }
    if detail.truncated && detail.new_text.is_none() && detail.output_preview.is_none() {
        content.push(tool_content("content omitted for size or safety"));
    }
    content
}

/// Raw input for an execute card: T3 Code reads `rawInput.command` to render the real command
/// line instead of the generic `Ran command`.
fn sandbox_raw_input(action: &BrokerSandboxAction) -> Option<Value> {
    action
        .action
        .command
        .as_ref()
        .map(|command| json!({ "command": command }))
}

/// Raw output carrying the process exit facts T3 Code renders as the card's exit code.
fn sandbox_raw_output(action: &BrokerSandboxAction) -> Option<Value> {
    let detail = &action.action;
    match (detail.exit_code, detail.timed_out) {
        (Some(exit_code), timed_out) => Some(json!({
            "exitCode": exit_code,
            "timedOut": timed_out.unwrap_or(false),
        })),
        (None, Some(true)) => Some(json!({ "timedOut": true })),
        (None, _) => None,
    }
}

/// Maps one broker sandbox action onto an ACP child tool card.
///
/// The first event for an action id opens the card (`ToolCall`); every later event for the same
/// id, including the summary card's final count, updates it (`ToolCallUpdate`). Clients that
/// upsert by id would tolerate repeated `ToolCall`s, but other clients would render duplicates.
pub fn sandbox_action_update(action: &BrokerSandboxAction) -> SessionUpdate {
    let detail = &action.action;
    let status = match detail.phase {
        SandboxActionPhase::Started => ToolCallStatus::InProgress,
        SandboxActionPhase::Finished if detail.success => ToolCallStatus::Completed,
        SandboxActionPhase::Finished => ToolCallStatus::Failed,
    };
    let call_id = format!("{}:{}", action.parent_call_id, detail.action_id);
    let meta = sandbox_parent_meta(&action.parent_call_id);
    match detail.phase {
        SandboxActionPhase::Started => {
            let mut call = AcpToolCall::new(ToolCallId::new(call_id), detail.title.clone())
                .name(detail.tool_name.clone())
                .kind(sandbox_tool_kind(detail.kind))
                .status(status)
                .locations(sandbox_locations(action))
                .content(sandbox_content(action))
                .meta(meta);
            if let Some(raw_input) = sandbox_raw_input(action) {
                call = call.raw_input(raw_input);
            }
            SessionUpdate::ToolCall(call)
        }
        SandboxActionPhase::Finished => {
            let mut fields = ToolCallUpdateFields::new().status(status);
            if detail.summary {
                // The collapsed count grows after the first overflow; the final update carries it.
                fields = fields.title(detail.title.clone());
            }
            let locations = sandbox_locations(action);
            if !locations.is_empty() {
                fields = fields.locations(locations);
            }
            let content = sandbox_content(action);
            if !content.is_empty() {
                fields = fields.content(content);
            }
            if let Some(raw_input) = sandbox_raw_input(action) {
                fields = fields.raw_input(raw_input);
            }
            if let Some(raw_output) = sandbox_raw_output(action) {
                fields = fields.raw_output(raw_output);
            }
            SessionUpdate::ToolCallUpdate(
                ToolCallUpdate::new(ToolCallId::new(call_id), fields).meta(meta),
            )
        }
    }
}

/// Final title of the outer `execute_code` card: what the step actually did.
///
/// Returns `None` when every count is zero or absent, so an older broker without the counters
/// keeps the opening title instead of replacing it with an empty summary.
fn sandbox_step_title(finished: &ToolCallFinished) -> Option<String> {
    let mut parts = Vec::new();
    for (count, one, many) in [
        (finished.read_only_calls, "read", "reads"),
        (finished.changed_files, "change", "changes"),
        (finished.commands, "command", "commands"),
    ] {
        if let Some(count) = count.filter(|count| *count > 0) {
            let noun = if count == 1 { one } else { many };
            parts.push(format!("{count} {noun}"));
        }
    }
    (!parts.is_empty()).then(|| format!("Sandbox: {}", parts.join(" · ")))
}

/// Human-readable card title for one WorkBee meta-tool.
fn tool_title(tool_name: &str) -> String {
    match tool_name {
        "search_tools" => "Search WorkBee tools".to_string(),
        // The outer sandbox card is a container: its kind is `other`, so clients render this
        // title, and the child cards below it carry the concrete preset commands.
        "execute_code" => "Sandbox step".to_string(),
        other => other.to_string(),
    }
}

/// ACP tool category for one WorkBee meta-tool.
pub fn tool_kind(tool_name: &str) -> ToolKind {
    match tool_name {
        "search_tools" => ToolKind::Search,
        // `execute` cards make clients read `rawInput.command` and fall back to `Ran command`;
        // `other` cards render the title, which distinguishes the sandbox step from a preset.
        "execute_code" => ToolKind::Other,
        _ => ToolKind::Other,
    }
}

/// Parses the broker's argument preview into the raw input a client can expand.
///
/// A truncated preview is not valid JSON any more, so it is forwarded as a plain string instead of
/// being dropped.
fn tool_arguments(arguments: &str) -> Value {
    serde_json::from_str(arguments).unwrap_or_else(|_| Value::from(arguments.to_string()))
}

/// Wraps tool output or error text in a text content block for the tool card body.
fn tool_content(text: &str) -> ToolCallContent {
    ToolCallContent::Content(Content::new(ContentBlock::Text(TextContent::new(
        text.to_string(),
    ))))
}

/// Builds a text chunk whose text always ends in exactly one newline.
///
/// Clients concatenate chunks verbatim, so two adjacent updates without a newline collapse into a
/// single line; every chunk this module emits is therefore newline-terminated.
fn chunk(text: &str) -> ContentChunk {
    ContentChunk::new(ContentBlock::Text(TextContent::new(terminated(text))))
}

/// Trims trailing whitespace and appends exactly one newline.
fn terminated(text: &str) -> String {
    format!("{}\n", text.trim_end())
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
            changed_files: Vec::new(),
            preset_runs: Vec::new(),
            structured_output: None,
            structured_output_error: None,
            stop_detail: None,
            dependency_notes: Vec::new(),
            tags: workbee_core::Tags::new(),
            summary: Some("stopped at the step ceiling".to_string()),
            caller: None,
            repo_root: None,
            prompt_preview: None,
            model: None,
            batch_id: None,
            cost_usd: None,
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
            read_only: false,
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
            allow_publish_pr: true,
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
            BrokerStopReason::Stalled,
            BrokerStopReason::LoopBreaker,
            BrokerStopReason::PolicyDenied,
            BrokerStopReason::ContextExhausted,
            BrokerStopReason::Failed,
        ] {
            assert_eq!(acp_stop_reason(reason), AcpStopReason::Refusal);
        }
    }

    #[test]
    fn a_max_steps_turn_with_a_summary_ends_gracefully() {
        assert_eq!(
            turn_stop_reason(BrokerStopReason::MaxSteps, Some("done: report"), true),
            AcpStopReason::EndTurn
        );
        for summary in [None, Some(""), Some("   \n")] {
            assert_eq!(
                turn_stop_reason(BrokerStopReason::MaxSteps, summary, true),
                AcpStopReason::MaxTurnRequests,
                "an empty max-steps turn must stay a failure"
            );
        }
        assert_eq!(
            turn_stop_reason(BrokerStopReason::MaxSteps, Some("done"), false),
            AcpStopReason::MaxTurnRequests,
            "the graceful mapping is opt-out"
        );
        assert_eq!(
            turn_stop_reason(BrokerStopReason::Stalled, Some("partial"), true),
            AcpStopReason::Refusal,
            "only max_steps is reported as a graceful end of turn"
        );
        assert_eq!(
            turn_stop_reason(BrokerStopReason::Completed, Some("done"), true),
            AcpStopReason::EndTurn
        );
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
        let meta = telemetry_meta(&status(), &resolved(), "sess_test", false);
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

    #[test]
    fn a_graceful_max_steps_turn_keeps_the_reason_but_ends_the_turn() {
        let meta = telemetry_meta(&status(), &resolved(), "sess_test", true);
        let telemetry = serde_json::Value::Object(meta)["telemetry"].clone();
        assert_eq!(telemetry["stopReason"], json!("max_steps"));
        assert_eq!(telemetry["acpStopReason"], json!("end_turn"));
        assert_eq!(telemetry["gracefulMaxSteps"], json!(true));
    }

    fn tool_started() -> ToolCallStarted {
        ToolCallStarted {
            session_id: "sess_test".to_string(),
            run_id: "run_test".to_string(),
            step: 2,
            call_id: "call_1".to_string(),
            tool_name: "execute_code".to_string(),
            arguments: json!({ "code": "return await tools.readFile({ path: 'src/lib.rs' });" })
                .to_string(),
            truncated: false,
        }
    }

    fn tool_finished(
        status: ToolCallOutcome,
        output: Option<&str>,
        error: Option<&str>,
    ) -> ToolCallFinished {
        ToolCallFinished {
            session_id: "sess_test".to_string(),
            run_id: "run_test".to_string(),
            step: 2,
            call_id: "call_1".to_string(),
            tool_name: "execute_code".to_string(),
            status,
            output: output.map(str::to_string),
            error: error.map(str::to_string),
            truncated: false,
            read_only_calls: None,
            changed_files: None,
            commands: None,
        }
    }

    fn progress(step: u32, phase: &str, message: &str) -> AgentProgress {
        AgentProgress {
            session_id: "sess_test".to_string(),
            run_id: "run_test".to_string(),
            step,
            phase: phase.to_string(),
            message: message.to_string(),
            stop_reason: None,
        }
    }

    fn thought(step: u32, phase: &str, text: &str) -> AgentThought {
        AgentThought {
            session_id: "sess_test".to_string(),
            run_id: "run_test".to_string(),
            step,
            phase: phase.to_string(),
            text: text.to_string(),
            truncated: false,
        }
    }

    /// Text of the single content block inside one chunk-style update.
    fn chunk_text(update: &SessionUpdate) -> String {
        let block = match update {
            SessionUpdate::AgentThoughtChunk(chunk) => &chunk.content,
            SessionUpdate::AgentMessageChunk(chunk) => &chunk.content,
            other => panic!("expected a chunk update, got {other:?}"),
        };
        match block {
            ContentBlock::Text(text) => text.text.clone(),
            other => panic!("expected a text block, got {other:?}"),
        }
    }

    #[test]
    fn tool_call_start_opens_an_in_progress_card_carrying_the_arguments() {
        let update = tool_call_update(&tool_started());
        let SessionUpdate::ToolCall(call) = &update else {
            panic!("expected a tool_call, got {update:?}");
        };
        assert_eq!(call.tool_call_id, ToolCallId::new("call_1"));
        assert_eq!(call.title, "Sandbox step");
        assert_eq!(call.name.as_deref(), Some("execute_code"));
        assert_eq!(call.kind, ToolKind::Other);
        assert_eq!(call.status, ToolCallStatus::InProgress);
        assert_eq!(
            call.raw_input,
            Some(json!({ "code": "return await tools.readFile({ path: 'src/lib.rs' });" }))
        );

        let wire = serde_json::to_value(&update).expect("serialize tool_call");
        assert_eq!(wire["sessionUpdate"], json!("tool_call"));
        assert_eq!(wire["toolCallId"], json!("call_1"));
        assert_eq!(wire["status"], json!("in_progress"));
        // `other` is ToolKind's default, so the schema omits it and clients default to it.
        assert!(
            wire.get("kind").is_none(),
            "an Other card must not serialize an execute kind: {wire}"
        );
        assert_eq!(wire["title"], json!("Sandbox step"));
    }

    #[test]
    fn search_tools_calls_use_the_search_card_metadata() {
        let mut started = tool_started();
        started.tool_name = "search_tools".to_string();
        started.arguments = json!({ "query": "tokio" }).to_string();
        let SessionUpdate::ToolCall(call) = tool_call_update(&started) else {
            panic!("expected a tool_call");
        };
        assert_eq!(call.title, "Search WorkBee tools");
        assert_eq!(call.kind, ToolKind::Search);
    }

    #[test]
    fn a_truncated_argument_preview_still_reaches_the_client_as_raw_input() {
        let mut started = tool_started();
        started.arguments = "{\"code\":\"return awa".to_string();
        started.truncated = true;
        let SessionUpdate::ToolCall(call) = tool_call_update(&started) else {
            panic!("expected a tool_call");
        };
        // Half a JSON document cannot be parsed, so the preview travels as plain text instead of
        // being dropped from the card.
        assert_eq!(call.raw_input, Some(json!("{\"code\":\"return awa")));
    }

    #[test]
    fn a_settled_tool_call_closes_the_card_with_its_output() {
        let update = tool_call_finished_update(&tool_finished(
            ToolCallOutcome::Completed,
            Some("42 lines"),
            None,
        ));
        let SessionUpdate::ToolCallUpdate(card) = &update else {
            panic!("expected a tool_call_update, got {update:?}");
        };
        assert_eq!(card.tool_call_id, ToolCallId::new("call_1"));
        assert_eq!(card.fields.status, Some(ToolCallStatus::Completed));
        assert_eq!(
            card.fields.raw_output,
            Some(json!({ "output": "42 lines", "truncated": false }))
        );
        assert_eq!(card.fields.content, Some(vec![tool_content("42 lines")]));

        let wire = serde_json::to_value(&update).expect("serialize tool_call_update");
        assert_eq!(wire["sessionUpdate"], json!("tool_call_update"));
        assert_eq!(wire["toolCallId"], json!("call_1"));
        assert_eq!(wire["status"], json!("completed"));
    }

    #[test]
    fn a_failed_tool_call_reports_the_error_on_the_same_card() {
        let update = tool_call_finished_update(&tool_finished(
            ToolCallOutcome::Failed,
            None,
            Some("policy denied: src/secret"),
        ));
        let SessionUpdate::ToolCallUpdate(card) = &update else {
            panic!("expected a tool_call_update");
        };
        assert_eq!(card.fields.status, Some(ToolCallStatus::Failed));
        assert_eq!(
            card.fields.raw_output,
            Some(json!({ "error": "policy denied: src/secret", "truncated": false }))
        );
        assert_eq!(
            card.fields.content,
            Some(vec![tool_content("policy denied: src/secret")])
        );
        assert_eq!(
            serde_json::to_value(&update).expect("serialize")["status"],
            json!("failed")
        );
    }

    #[test]
    fn the_outer_card_settles_with_the_sandbox_step_counts() {
        let mut finished = tool_finished(ToolCallOutcome::Completed, Some("ok"), None);
        finished.read_only_calls = Some(5);
        finished.changed_files = Some(2);
        finished.commands = Some(1);
        let update = tool_call_finished_update(&finished);
        let SessionUpdate::ToolCallUpdate(card) = &update else {
            panic!("expected a tool_call_update");
        };
        assert_eq!(
            card.fields.title.as_deref(),
            Some("Sandbox: 5 reads · 2 changes · 1 command")
        );
        // The read-only count keeps its own `_meta` slot for clients that read it there.
        let wire = serde_json::to_value(&update).expect("serialize");
        assert_eq!(wire["_meta"]["workbee"]["readOnlyCalls"], json!(5));

        finished.read_only_calls = Some(1);
        finished.changed_files = Some(1);
        let SessionUpdate::ToolCallUpdate(card) = tool_call_finished_update(&finished) else {
            panic!("expected a tool_call_update");
        };
        assert_eq!(
            card.fields.title.as_deref(),
            Some("Sandbox: 1 read · 1 change · 1 command"),
            "a single item is singular"
        );

        finished.read_only_calls = Some(0);
        finished.changed_files = Some(2);
        let SessionUpdate::ToolCallUpdate(card) = tool_call_finished_update(&finished) else {
            panic!("expected a tool_call_update");
        };
        assert_eq!(
            card.fields.title.as_deref(),
            Some("Sandbox: 2 changes · 1 command"),
            "zero counts are omitted"
        );
    }

    #[test]
    fn an_outer_card_without_counts_keeps_its_opening_title() {
        for (reads, changes, commands) in [(None, None, None), (Some(0), Some(0), Some(0))] {
            let mut finished = tool_finished(ToolCallOutcome::Completed, Some("ok"), None);
            finished.read_only_calls = reads;
            finished.changed_files = changes;
            finished.commands = commands;
            let SessionUpdate::ToolCallUpdate(card) = tool_call_finished_update(&finished) else {
                panic!("expected a tool_call_update");
            };
            assert_eq!(
                card.fields.title, None,
                "absent or zero counters must not overwrite the opening title"
            );
        }
    }

    #[test]
    fn model_reasoning_and_step_progress_both_land_in_the_thought_stream() {
        let update = thought_event_update(&thought(1, "reasoning", "  check the signature\n"))
            .expect("reasoning chunk");
        assert_eq!(chunk_text(&update), "check the signature\n");

        assert!(
            thought_event_update(&thought(1, "reasoning", "   \n")).is_none(),
            "blank reasoning is not worth a thought chunk"
        );

        let tool_progress = progress(3, "tool_result", "execute_code finished");
        let update = progress_update(&tool_progress).expect("progress chunk");
        assert_eq!(
            chunk_text(&update),
            "[tool_result] step 3: execute_code finished\n"
        );
        assert!(
            matches!(update, SessionUpdate::AgentThoughtChunk(_)),
            "progress must never enter the assistant message stream"
        );

        let lifecycle = progress(0, "llm_request", "calling model");
        assert_eq!(
            chunk_text(&progress_update(&lifecycle).expect("chunk")),
            "[llm_request] calling model\n"
        );
    }

    #[test]
    fn information_free_progress_never_reaches_the_client() {
        for message in ["stream completed", "stream complete", " stream completed "] {
            let quiet = progress(2, "llm_response", message);
            assert!(is_noise_progress(&quiet), "{message}");
            assert!(progress_update(&quiet).is_none(), "{message}");
        }

        let meaningful = progress(2, "llm_response", "model requested execute_code");
        assert!(!is_noise_progress(&meaningful));
        assert!(progress_update(&meaningful).is_some());

        let blank = progress(4, "compaction", "   ");
        assert!(
            progress_update(&blank).is_none(),
            "a phase without a message carries no information"
        );
    }

    #[test]
    fn usage_events_fill_the_context_meter() {
        let update = usage_update(&TokenUsageUpdate {
            session_id: "sess_test".to_string(),
            step: 2,
            input_tokens: 9_000,
            cache_read_tokens: 1_500,
            cache_write_tokens: 300,
            output_tokens: 400,
            total_tokens: 9_400,
            context_used_tokens: 9_400,
            context_size_tokens: 128_000,
        });
        let SessionUpdate::UsageUpdate(meter) = &update else {
            panic!("expected a usage_update, got {update:?}");
        };
        assert_eq!(meter.used, 9_400);
        assert_eq!(meter.size, 128_000);
        let wire = serde_json::to_value(&update).expect("serialize usage_update");
        assert_eq!(wire["sessionUpdate"], json!("usage_update"));
        assert_eq!(wire["used"], json!(9_400));
        assert_eq!(wire["size"], json!(128_000));
        assert_eq!(wire["_meta"]["cacheReadTokens"], json!(1_500));
        assert_eq!(wire["_meta"]["cacheWriteTokens"], json!(300));
        let hit_rate = wire["_meta"]["promptCacheHitRate"]
            .as_f64()
            .expect("prompt cache hit rate");
        assert!((hit_rate - 1_500.0 / 9_000.0).abs() < 1e-12, "{hit_rate}");
    }

    #[test]
    fn a_usage_event_without_prompt_tokens_reports_a_zero_cache_rate() {
        let update = usage_update(&TokenUsageUpdate {
            session_id: "sess_test".to_string(),
            step: 0,
            input_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            context_used_tokens: 0,
            context_size_tokens: 128_000,
        });
        let wire = serde_json::to_value(&update).expect("serialize usage_update");
        assert_eq!(wire["_meta"]["promptCacheHitRate"], json!(0.0));
    }

    #[test]
    fn answer_chunks_never_run_together() {
        let mut answer = String::new();
        for update in [
            message_update("3 files changed"),
            message_update("editor report: cargo test passed  \n"),
        ] {
            answer.push_str(&chunk_text(&update));
        }
        assert_eq!(
            answer,
            "3 files changed\neditor report: cargo test passed\n"
        );
    }

    use workbee_broker::protocol::SandboxActionEvent;

    fn sandbox(
        kind: SandboxActionKind,
        phase: SandboxActionPhase,
        success: bool,
    ) -> BrokerSandboxAction {
        BrokerSandboxAction {
            session_id: "sess_test".to_string(),
            run_id: "run_test".to_string(),
            parent_call_id: "call_outer".to_string(),
            workspace_root: PathBuf::from("/workspace"),
            action: SandboxActionEvent {
                action_id: "sandbox-2-0".to_string(),
                step: 2,
                tool_name: "editFile".to_string(),
                kind,
                phase,
                success,
                title: "Edit /workspace/src/lib.rs".to_string(),
                paths: vec![PathBuf::from("/workspace/src/lib.rs")],
                lines: vec![7],
                old_text: Some("old line\n".to_string()),
                new_text: Some("new line\n".to_string()),
                output_preview: None,
                error: None,
                url: None,
                command: None,
                exit_code: None,
                timed_out: None,
                truncated: false,
                summary: false,
            },
        }
    }

    #[test]
    fn sandbox_edit_cards_carry_absolute_locations_a_diff_and_the_parent_call() {
        let started = sandbox_action_update(&sandbox(
            SandboxActionKind::Edit,
            SandboxActionPhase::Started,
            true,
        ));
        let SessionUpdate::ToolCall(call) = &started else {
            panic!("expected a tool_call, got {started:?}");
        };
        assert_eq!(call.kind, ToolKind::Edit);
        assert_eq!(call.status, ToolCallStatus::InProgress);
        assert_eq!(
            call.locations,
            vec![ToolCallLocation::new("/workspace/src/lib.rs").line(7)]
        );
        assert!(call.content.is_empty(), "no diff before the result");
        let wire = serde_json::to_value(&started).expect("serialize");
        assert_eq!(
            wire["_meta"]["workbee"]["parentToolCallId"],
            json!("call_outer")
        );

        let finished = sandbox_action_update(&sandbox(
            SandboxActionKind::Edit,
            SandboxActionPhase::Finished,
            true,
        ));
        let SessionUpdate::ToolCallUpdate(card) = &finished else {
            panic!("expected a tool_call_update, got {finished:?}");
        };
        assert_eq!(card.tool_call_id, ToolCallId::new("call_outer:sandbox-2-0"));
        assert_eq!(card.fields.status, Some(ToolCallStatus::Completed));
        assert_eq!(
            card.fields.locations,
            Some(vec![ToolCallLocation::new("/workspace/src/lib.rs").line(7)])
        );
        let Some([ToolCallContent::Diff(diff)]) = card.fields.content.as_deref() else {
            panic!("expected one diff, got {:?}", card.fields.content);
        };
        assert_eq!(diff.path, PathBuf::from("/workspace/src/lib.rs"));
        assert_eq!(diff.old_text.as_deref(), Some("old line\n"));
        assert_eq!(diff.new_text, "new line\n");
    }

    #[test]
    fn sandbox_move_delete_execute_and_publish_cards_use_their_acp_kinds() {
        for (kind, expected) in [
            (SandboxActionKind::Move, ToolKind::Move),
            (SandboxActionKind::Delete, ToolKind::Delete),
            (SandboxActionKind::Execute, ToolKind::Execute),
            (SandboxActionKind::PublishPr, ToolKind::Other),
        ] {
            let started = sandbox_action_update(&sandbox(kind, SandboxActionPhase::Started, true));
            let SessionUpdate::ToolCall(call) = &started else {
                panic!("expected a tool_call for {kind:?}, got {started:?}");
            };
            assert_eq!(call.kind, expected, "{kind:?}");
        }

        let mut moved = sandbox(SandboxActionKind::Move, SandboxActionPhase::Finished, true);
        moved.action.paths = vec![
            PathBuf::from("/workspace/src/old.rs"),
            PathBuf::from("/workspace/src/new.rs"),
        ];
        let SessionUpdate::ToolCallUpdate(card) = sandbox_action_update(&moved) else {
            panic!("expected a tool_call_update");
        };
        assert_eq!(
            card.fields.locations,
            Some(vec![
                ToolCallLocation::new("/workspace/src/old.rs").line(7),
                ToolCallLocation::new("/workspace/src/new.rs").line(7),
            ])
        );

        let mut preset = sandbox(
            SandboxActionKind::Execute,
            SandboxActionPhase::Finished,
            true,
        );
        preset.action.tool_name = "runPreset".to_string();
        preset.action.title = "Run preset env FOO=1".to_string();
        preset.action.output_preview = Some("build ok".to_string());
        preset.action.exit_code = Some(0);
        preset.action.timed_out = Some(false);
        let SessionUpdate::ToolCallUpdate(card) = sandbox_action_update(&preset) else {
            panic!("expected a tool_call_update");
        };
        assert_eq!(card.fields.content, Some(vec![tool_content("build ok")]));
        assert_eq!(
            card.fields.raw_output,
            Some(json!({ "exitCode": 0, "timedOut": false }))
        );

        let mut published = sandbox(
            SandboxActionKind::PublishPr,
            SandboxActionPhase::Finished,
            true,
        );
        published.action.tool_name = "publishPr".to_string();
        published.action.url = Some("https://example.invalid/pr/1".to_string());
        let SessionUpdate::ToolCallUpdate(card) = sandbox_action_update(&published) else {
            panic!("expected a tool_call_update");
        };
        assert_eq!(
            card.fields.content,
            Some(vec![tool_content("https://example.invalid/pr/1")])
        );
    }

    #[test]
    fn failed_sandbox_cards_report_the_error_and_the_read_only_count_rides_the_outer_card() {
        let mut failed = sandbox(SandboxActionKind::Edit, SandboxActionPhase::Finished, false);
        failed.action.new_text = None;
        failed.action.error = Some("policy denied: .env".to_string());
        let SessionUpdate::ToolCallUpdate(card) = sandbox_action_update(&failed) else {
            panic!("expected a tool_call_update");
        };
        assert_eq!(card.fields.status, Some(ToolCallStatus::Failed));
        assert_eq!(
            card.fields.content,
            Some(vec![tool_content("policy denied: .env")])
        );

        let mut finished = tool_finished(ToolCallOutcome::Completed, Some("ok"), None);
        finished.read_only_calls = Some(3);
        let update = tool_call_finished_update(&finished);
        let wire = serde_json::to_value(&update).expect("serialize");
        assert_eq!(wire["_meta"]["workbee"]["readOnlyCalls"], json!(3));
    }

    #[test]
    fn preset_cards_expose_the_command_and_exit_facts() {
        let mut started = sandbox(
            SandboxActionKind::Execute,
            SandboxActionPhase::Started,
            true,
        );
        started.action.tool_name = "runPreset".to_string();
        started.action.title = "Run preset cargo test -p x".to_string();
        started.action.command = Some("cargo test -p x".to_string());
        let SessionUpdate::ToolCall(call) = sandbox_action_update(&started) else {
            panic!("expected a tool_call");
        };
        assert_eq!(
            call.raw_input,
            Some(json!({ "command": "cargo test -p x" }))
        );

        let mut finished = sandbox(
            SandboxActionKind::Execute,
            SandboxActionPhase::Finished,
            false,
        );
        finished.action.tool_name = "runPreset".to_string();
        finished.action.title = "Run preset cargo test -p x".to_string();
        finished.action.command = Some("cargo test -p x".to_string());
        finished.action.exit_code = Some(101);
        finished.action.timed_out = Some(false);
        finished.action.output_preview = Some("thread 'x' panicked".to_string());
        let SessionUpdate::ToolCallUpdate(card) = sandbox_action_update(&finished) else {
            panic!("expected a tool_call_update");
        };
        assert_eq!(card.tool_call_id, call.tool_call_id);
        assert_eq!(card.fields.status, Some(ToolCallStatus::Failed));
        assert_eq!(
            card.fields.raw_input,
            Some(json!({ "command": "cargo test -p x" }))
        );
        assert_eq!(
            card.fields.raw_output,
            Some(json!({ "exitCode": 101, "timedOut": false }))
        );

        let mut timed_out = finished.clone();
        timed_out.action.exit_code = None;
        timed_out.action.timed_out = Some(true);
        let SessionUpdate::ToolCallUpdate(card) = sandbox_action_update(&timed_out) else {
            panic!("expected a tool_call_update");
        };
        assert_eq!(card.fields.raw_output, Some(json!({ "timedOut": true })));
    }

    #[test]
    fn the_summary_card_updates_with_the_final_collapsed_count() {
        let mut started = sandbox(SandboxActionKind::Other, SandboxActionPhase::Started, true);
        started.action.tool_name = "execute_code".to_string();
        started.action.title = "1 more sandbox actions".to_string();
        started.action.summary = true;
        let SessionUpdate::ToolCall(call) = sandbox_action_update(&started) else {
            panic!("expected a tool_call");
        };
        assert_eq!(
            call.kind,
            ToolKind::Other,
            "a summary is not an execute card"
        );

        let mut finished = started.clone();
        finished.action.phase = SandboxActionPhase::Finished;
        finished.action.title = "8 more sandbox actions".to_string();
        let SessionUpdate::ToolCallUpdate(card) = sandbox_action_update(&finished) else {
            panic!("expected a tool_call_update");
        };
        assert_eq!(card.tool_call_id, call.tool_call_id);
        assert_eq!(card.fields.title.as_deref(), Some("8 more sandbox actions"));
    }

    #[test]
    fn an_unknown_action_kind_maps_to_a_generic_card() {
        let action = sandbox(
            SandboxActionKind::Unknown,
            SandboxActionPhase::Started,
            true,
        );
        let SessionUpdate::ToolCall(call) = sandbox_action_update(&action) else {
            panic!("expected a tool_call");
        };
        assert_eq!(call.kind, ToolKind::Other);
    }
}
