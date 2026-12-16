//! Context compaction: three-layer pruning, hand-off summaries and calibration.
//!
//! Fill is measured from the provider's own count for the previous turn plus an
//! incremental estimate, so a conversation written in another script is not
//! misjudged by `bytes / 4`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use workbee_core::{
    CompactionConfig, CompactionMode, StopReason, TranscriptRole, estimate_tokens,
    format_blake3_hash, truncate_to_tokens,
};

use crate::llm::{ChatCompletion, ChatMessage, LlmError, LlmUsage, RequestOptions, ToolChoice};

use super::{AgentError, AgentSession, transcript_entry, truncate_chars};

/// Marker prefix of a tool result the pruning layer replaced with a stub.
const PRUNED_TOOL_MARKER: &str = "[pruned tool output]";
/// Tool results below this estimated size are never pruned.
const PRUNE_MIN_TOKENS: usize = 256;
/// Marker prefix of the hand-off summary a compaction leaves in the conversation.
const HANDOFF_MARKER: &str = "[CONTEXT_HANDOFF]";
/// Consecutive compactions that each reclaimed less than `min_reclaim_ratio` before the session
/// gives the context up as exhausted.
const INEFFECTIVE_COMPACTION_LIMIT: u32 = 2;
/// Budget for one model-written hand-off summary.
const HANDOFF_SUMMARY_TIMEOUT_SECS: u64 = 60;
/// Most characters of the deterministic summary sent to the model as source material.
const HANDOFF_SOURCE_MAX_CHARS: usize = 24_000;
/// Longest hand-off summary kept in the conversation.
const HANDOFF_MAX_TOKENS: usize = 2_400;
/// Final report turn requested once the context can no longer be compacted safely.
const CONTEXT_EXHAUSTED_PROMPT: &str = "The context window is exhausted and can no longer be \
     compacted safely. Do not call tools; output a concise hand-off report of what was done, what \
     is verified, and what remains.";

/// Three-layer compaction thresholds resolved for one context ceiling.
#[derive(Debug, Clone, Copy)]
pub(super) struct CompactionCeilings {
    /// Layers enabled for this session.
    mode: CompactionMode,
    /// Fill at which stale tool output is pruned.
    prune_at: u64,
    /// Fill at which older turns are folded into a hand-off summary.
    compact_at: u64,
    /// Most recent turns kept verbatim.
    keep_recent_turns: usize,
    /// Token budget of the verbatim tail: the tighter of the ratio share and `max_tail_tokens`.
    tail_budget: u64,
    /// Reclaim below which one compaction counts as ineffective.
    min_reclaim_tokens: u64,
    /// Reclaim below which a Layer 1 pruning batch is deferred instead of invalidating the cache.
    min_prune_reclaim_tokens: u64,
}

impl CompactionCeilings {
    /// Resolves the configured ratios against the session's effective context ceiling.
    pub(super) fn new(config: &CompactionConfig, ceiling: usize) -> Self {
        let tokens_at = |ratio: f64| config.tokens_at(ceiling, ratio);
        Self {
            mode: config.mode,
            prune_at: tokens_at(config.prune_trigger_ratio),
            compact_at: tokens_at(config.compact_trigger_ratio),
            keep_recent_turns: config.keep_recent_turns.max(1),
            tail_budget: config.tail_budget_tokens(ceiling),
            min_reclaim_tokens: tokens_at(config.min_reclaim_ratio),
            // Absolute rather than a share of the ceiling: what a prune costs in cache
            // invalidation does not shrink with the size of the window.
            min_prune_reclaim_tokens: u64::from(config.min_prune_reclaim_tokens),
        }
    }
}

/// Provider-anchored context measurement for one session.
///
/// `tokens` is the provider's own input count for the prompt of the last request; only messages
/// appended after `verified_through` are estimated incrementally. A provider that reports no
/// usage leaves the previous anchor in place.
#[derive(Debug, Clone, Copy)]
pub(super) struct ContextCalibration {
    /// Number of messages covered by `tokens` (the prompt of the last request).
    verified_through: usize,
    /// Provider-counted input tokens for that prompt.
    tokens: u64,
}

impl ContextCalibration {
    /// Anchors a measurement on the provider's own count for the prompt it just answered.
    ///
    /// `usage.input` is the total prompt count, cache reads and cache writes included, so the
    /// fill describes everything the request sent instead of its uncached remainder alone. A
    /// provider that reports no prompt tokens at all leaves the previous anchor in place.
    fn from_usage(verified_through: usize, usage: LlmUsage) -> Option<Self> {
        (usage.input > 0).then_some(Self {
            verified_through,
            tokens: usage.input,
        })
    }
}

/// Rebuilt cacheable prefix left behind by a compaction.
#[derive(Debug, Clone)]
pub(super) struct CacheBreakpoint {
    /// Messages before this index form the stable prefix shared with the next requests.
    stable_through: usize,
}

impl CacheBreakpoint {
    /// Index of the message that closes the stable prefix.
    ///
    /// `stable_through` is an exclusive bound, so the message just before it is the
    /// `[CONTEXT_HANDOFF]` turn the transports mark with an extra `cache_control` breakpoint.
    pub(super) fn anchor_message(&self) -> Option<usize> {
        self.stable_through.checked_sub(1)
    }
}

/// What one pruning pass freed.
#[derive(Debug, Default, Clone, Copy)]
struct PruneOutcome {
    /// Estimated tokens freed in total.
    total: usize,
    /// Part of `total` the last provider count already covers, so the calibration can be rebased
    /// without double counting.
    in_baseline: usize,
}

/// One stale tool result the pruning layer can replace with a stub.
///
/// The batch is planned before anything is rewritten, so a pass that frees too little to pay for
/// the cache it invalidates can be dropped without touching the history.
#[derive(Debug)]
struct PruneCandidate {
    /// Position of the message in the session's message list.
    index: usize,
    /// Estimated tokens the stub frees.
    freed: usize,
    /// Text that replaces the tool output, keeping the facts the model needs to avoid re-reading.
    stub: String,
}

impl AgentSession {
    /// Applies the three layers of context compaction before a turn is sent.
    ///
    /// Layer 1 (`prune_trigger_ratio`) replaces stale tool output with stubs, which frees the most
    /// space per prefix invalidation and postpones the full compaction; it rewrites history only
    /// when the batch frees enough to pay for the prefix it invalidates. Layer 2
    /// (`compact_trigger_ratio`) folds the older turns into one structured hand-off summary -
    /// written by the model when `[compaction].mode` allows it, and by the deterministic
    /// summarizer otherwise or when that request fails. Layer 3 rebuilds the cacheable prefix with
    /// the hand-off directly behind the frozen system turn and the task tail.
    ///
    /// Fill is measured from the provider's own count for the previous turn plus an incremental
    /// estimate, so a conversation written in another script is not misjudged by `bytes / 4`.
    pub(super) async fn compact_context(&mut self) -> Result<(), AgentError> {
        if self.summary_requested.is_some() || self.context_exhausted.is_some() {
            return Ok(());
        }
        let ceils = self.compaction;
        if self.context_fill_tokens() < ceils.prune_at {
            return Ok(());
        }

        // Layer 1: prune stale tool output first; it only touches the oldest messages, so the
        // prefix up to the first pruned result stays cached. `llm_summary` deliberately skips it.
        if ceils.mode != CompactionMode::LlmSummary {
            let pruned = self.prune_stale_tool_results();
            if pruned.total > 0 {
                if let Some(calibration) = self.calibration.as_mut() {
                    calibration.tokens =
                        calibration.tokens.saturating_sub(pruned.in_baseline as u64);
                }
                self.emit(
                    self.meter.steps(),
                    "prune",
                    &format!(
                        "stale tool output pruned (~{} tokens); fill is ~{} of {}",
                        pruned.total,
                        self.context_fill_tokens(),
                        self.task.limits.max_context_tokens
                    ),
                    None,
                );
            }
        }
        if self.context_fill_tokens() < ceils.compact_at {
            return Ok(());
        }

        if self.max_compactions != 0 && self.compaction_count >= self.max_compactions {
            self.mark_context_exhausted(format!(
                "max_compactions = {} reached while the context stayed above the compaction trigger",
                self.max_compactions
            ));
            return Ok(());
        }

        let Some(system) = self.messages.first().cloned() else {
            return Err(AgentError::Internal(
                "chat message list is empty".to_string(),
            ));
        };
        let task_tail = self.messages.get(1).map(without_image_bytes);

        // Everything that borrows the message list is resolved in this block, because the
        // hand-off summary request below needs the session mutably.
        let (digest, rules_summary, kept_tail) = {
            // Group messages[2..] into atomic turn units so an Assistant message with tool_calls
            // is never separated from its matching Tool responses.
            let groups = group_conversation_turns(&self.messages[2..]);
            if groups.is_empty() {
                return Ok(());
            }

            // Keep the newest turns that fit the tail budget, bounded by `keep_recent_turns`, and
            // always drop at least one group so a compaction always frees something.
            let mut keep_groups = 0usize;
            let mut tail_tokens = 0u64;
            for group in groups.iter().rev() {
                if keep_groups >= ceils.keep_recent_turns
                    || keep_groups >= groups.len().saturating_sub(1)
                {
                    break;
                }
                let group_tokens: u64 = group
                    .iter()
                    .copied()
                    .map(|message| estimate_message_tokens(message) as u64)
                    .sum();
                if keep_groups > 0 && tail_tokens.saturating_add(group_tokens) > ceils.tail_budget {
                    break;
                }
                tail_tokens = tail_tokens.saturating_add(group_tokens);
                keep_groups += 1;
            }

            let split_at = groups.len().saturating_sub(keep_groups);
            // Compaction is the point where image bytes become history. Replace them with the
            // same safe summary used in transcripts before hashing or rebuilding the conversation.
            let dropped: Vec<ChatMessage> = groups[..split_at]
                .iter()
                .flat_map(|group| group.iter())
                .map(|message| without_image_bytes(message))
                .collect();
            if dropped.is_empty() {
                return Ok(());
            }
            let digest = format_blake3_hash(serde_json::to_string(&dropped)?.as_bytes());
            let dropped_refs: Vec<&ChatMessage> = dropped.iter().collect();
            let rules_summary = build_handoff_summary(&dropped_refs, &digest, &self.task.prompt);
            // The newest group is kept whole even when it alone overflows the tail budget, so one
            // oversized tool result there would otherwise ride along on every compaction. Its
            // output becomes the recoverable stub Layer 1 uses, oldest first, until the tail fits.
            let mut kept_tool_names: BTreeMap<String, String> = BTreeMap::new();
            for message in groups[split_at..]
                .iter()
                .flat_map(|group| group.iter().copied())
            {
                if let ChatMessage::Assistant { tool_calls, .. } = message {
                    for call in tool_calls {
                        kept_tool_names.insert(call.id.clone(), call.function.name.clone());
                    }
                }
            }
            let kept_tail = fit_tail_to_budget(
                groups[split_at..]
                    .iter()
                    .flat_map(|group| group.iter())
                    .map(|message| without_image_bytes(message))
                    .collect(),
                &kept_tool_names,
                ceils.tail_budget,
            );
            (digest, rules_summary, kept_tail)
        };

        let (summary, source) = match ceils.mode {
            CompactionMode::Heuristic => (rules_summary, "rules"),
            CompactionMode::Hybrid | CompactionMode::LlmSummary => {
                match self.handoff_summary_from_llm(&rules_summary, &digest).await {
                    Some(summary) => (summary, "llm"),
                    None => (rules_summary, "rules"),
                }
            }
        };

        let before = self.raw_context_tokens();
        let mut compacted = vec![system];
        if let Some(task_tail) = task_tail {
            compacted.push(task_tail);
        }
        compacted.push(ChatMessage::User {
            content: summary.clone(),
            images: Vec::new(),
        });
        compacted.extend(kept_tail);
        self.messages = compacted;
        // A rebuild reorders history, so the provider's next count becomes the new baseline.
        self.calibration = None;
        self.compaction_count = self.compaction_count.saturating_add(1);

        let after = self.raw_context_tokens();
        let reclaimed = before.saturating_sub(after);
        if reclaimed < ceils.min_reclaim_tokens {
            self.ineffective_compactions = self.ineffective_compactions.saturating_add(1);
            if self.ineffective_compactions >= INEFFECTIVE_COMPACTION_LIMIT {
                self.mark_context_exhausted(format!(
                    "{} consecutive compactions reclaimed less than {} tokens each",
                    self.ineffective_compactions, ceils.min_reclaim_tokens
                ));
            }
        } else {
            self.ineffective_compactions = 0;
        }

        // Layer 3: the frozen system turn and the task tail stay byte-identical and the hand-off
        // sits right behind them, so the transports' cache breakpoints land on the rebuilt prefix
        // instead of the dropped history.
        self.mark_cache_breakpoint();

        self.transcript.push(transcript_entry(
            &self.task.session_id,
            &self.run_id,
            self.task.work_id.as_deref(),
            self.meter.steps(),
            TranscriptRole::User,
            None,
            summary,
        ));
        self.emit(
            self.meter.steps(),
            "compaction",
            &format!(
                "context compacted ({source} hand-off #{}, reclaimed ~{reclaimed} tokens)",
                self.compaction_count
            ),
            None,
        );
        Ok(())
    }

    /// Replaces stale, bulky tool results with compact stubs and reports the tokens freed.
    ///
    /// Only tool results older than the `keep_recent_turns` window (and outside the rebuilt cache
    /// prefix) are touched. The stub keeps the facts the model needs to avoid re-reading: the tool
    /// name, file paths with line ranges, and the spill id holding the full output.
    ///
    /// Rewriting an old message invalidates the provider's KV cache from that message on, so the
    /// whole batch is planned first and applied only when it frees at least
    /// `[compaction].min_prune_reclaim_tokens`. A batch below that threshold is deferred: the
    /// history stays untouched until enough stale tool output accumulated, or until the Layer 2
    /// compaction folds the prefix once and rebuilds it.
    fn prune_stale_tool_results(&mut self) -> PruneOutcome {
        let plan = self.prune_plan();
        let reclaimable: u64 = plan.iter().map(|candidate| candidate.freed as u64).sum();
        if reclaimable < self.compaction.min_prune_reclaim_tokens {
            return PruneOutcome::default();
        }
        let verified_through = self
            .calibration
            .map(|calibration| calibration.verified_through)
            .unwrap_or_default();
        let mut outcome = PruneOutcome::default();
        for candidate in plan {
            let Some(ChatMessage::Tool { content, .. }) = self.messages.get_mut(candidate.index)
            else {
                continue;
            };
            *content = candidate.stub;
            outcome.total = outcome.total.saturating_add(candidate.freed);
            if candidate.index < verified_through {
                outcome.in_baseline = outcome.in_baseline.saturating_add(candidate.freed);
            }
        }
        outcome
    }

    /// Plans the Layer 1 batch without rewriting any message.
    ///
    /// Every stale, bulky tool result outside the verbatim tail and the rebuilt cache prefix is a
    /// candidate. The caller weighs the whole batch before paying for the cache it invalidates.
    fn prune_plan(&self) -> Vec<PruneCandidate> {
        let keeps = self.compaction.keep_recent_turns;
        let groups = group_conversation_turns(&self.messages[2..]);
        let mut split_at = 2 + groups[..groups.len().saturating_sub(keeps)]
            .iter()
            .map(|group| group.len())
            .sum::<usize>();
        if let Some(breakpoint) = &self.cache_breakpoint {
            split_at = split_at.max(breakpoint.stable_through.min(self.messages.len()));
        }
        let mut tool_names: BTreeMap<String, String> = BTreeMap::new();
        for message in &self.messages[..split_at] {
            if let ChatMessage::Assistant { tool_calls, .. } = message {
                for call in tool_calls {
                    tool_names.insert(call.id.clone(), call.function.name.clone());
                }
            }
        }

        let mut plan = Vec::new();
        for (index, message) in self.messages.iter().enumerate().take(split_at).skip(2) {
            let ChatMessage::Tool {
                content,
                tool_call_id,
            } = message
            else {
                continue;
            };
            if content.starts_with(PRUNED_TOOL_MARKER) {
                continue;
            }
            let tokens = estimate_tokens(content);
            if tokens < PRUNE_MIN_TOKENS {
                continue;
            }
            let stub = pruned_tool_stub(tool_names.get(tool_call_id).map(String::as_str), content);
            let freed = tokens.saturating_sub(estimate_tokens(&stub));
            if freed == 0 {
                // A stub that frees nothing only costs the cached prefix it rewrites.
                continue;
            }
            plan.push(PruneCandidate { index, freed, stub });
        }
        plan
    }

    /// Asks the model to rewrite the deterministic hand-off into its structured form.
    ///
    /// The request reuses the session's frozen system turn and frozen tool schema and sends only
    /// the bounded deterministic summary as source material, so the compaction call itself cannot
    /// overflow the window and does not drop the prefix the main conversation already warmed. Any
    /// failure, timeout, or empty answer returns `None` and the loop keeps the deterministic
    /// summary.
    async fn handoff_summary_from_llm(
        &mut self,
        rules_summary: &str,
        digest: &str,
    ) -> Option<String> {
        let system = self.messages.first().cloned()?;
        let request = vec![
            system,
            ChatMessage::User {
                content: handoff_summary_prompt(rules_summary, digest),
                images: Vec::new(),
            },
        ];
        let timeout = Duration::from_secs(HANDOFF_SUMMARY_TIMEOUT_SECS);
        let outcome = tokio::time::timeout(timeout, self.stream_handoff_summary(&request)).await;
        let completion = match outcome {
            Ok(Ok(completion)) => completion,
            Ok(Err(err)) => {
                self.emit(
                    self.meter.steps(),
                    "compaction",
                    &format!("hand-off summary failed ({err}); using the deterministic summary"),
                    None,
                );
                return None;
            }
            Err(_) => {
                self.emit(
                    self.meter.steps(),
                    "compaction",
                    &format!(
                        "hand-off summary timed out after {}s; using the deterministic summary",
                        timeout.as_secs()
                    ),
                    None,
                );
                return None;
            }
        };
        self.activity.touch();
        // The hand-off request is real spend, so its usage joins the session totals.
        self.tokens.input = self.tokens.input.saturating_add(completion.usage.input);
        self.tokens.cache_read = self
            .tokens
            .cache_read
            .saturating_add(completion.usage.cache_read);
        self.tokens.cache_write = self
            .tokens
            .cache_write
            .saturating_add(completion.usage.cache_write);
        self.tokens.output = self.tokens.output.saturating_add(completion.usage.output);

        let text = completion.content.trim();
        if text.is_empty() {
            self.emit(
                self.meter.steps(),
                "compaction",
                "hand-off summary came back empty; using the deterministic summary",
                None,
            );
            return None;
        }
        let (capped, truncated) = truncate_to_tokens(text, HANDOFF_MAX_TOKENS);
        if truncated {
            self.emit(
                self.meter.steps(),
                "compaction",
                "hand-off summary truncated to its token budget",
                None,
            );
        }
        Some(format!(
            "{HANDOFF_MARKER} source=llm digest={digest}\n{capped}"
        ))
    }

    /// Sends the hand-off summary request on the prefix the main conversation already warmed.
    ///
    /// The first attempt carries the session's real tool schema with `tool_choice: "none"`, so the
    /// request keeps the frozen `tools` prefix instead of dropping it and invalidating the
    /// provider's prompt cache. Only a provider that rejects that combination (a 4xx) makes the
    /// loop retry once as a plain text request without any `tools` field, and the rejection is
    /// remembered in `summary_tools_omitted` so later summary turns do not hit it again.
    async fn stream_handoff_summary(
        &mut self,
        request: &[ChatMessage],
    ) -> Result<ChatCompletion, LlmError> {
        loop {
            let omit_tools = self.summary_tools_omitted;
            let tools: &[Value] = if omit_tools { &[] } else { &self.tools };
            let tool_choice = (!omit_tools).then_some(ToolChoice::None);
            let activity = Arc::clone(&self.activity);
            let result = self
                .llm
                .stream_chat_with(
                    request,
                    tools,
                    tool_choice,
                    &self.io_cancel,
                    Some(&move || activity.touch()),
                    // The hand-off request has no rebuilt prefix of its own: it is the frozen system
                    // turn plus the summary prompt, and the frozen schema above is what keeps it on
                    // the cached prefix.
                    RequestOptions::default(),
                )
                .await;
            match result {
                Ok(completion) => return Ok(completion),
                Err(LlmError::HttpStatus(status))
                    if !omit_tools && (400..500).contains(&status) =>
                {
                    self.summary_tools_omitted = true;
                    self.emit(
                        self.meter.steps(),
                        "compaction",
                        &format!(
                            "provider rejected the tool hint on the hand-off summary (HTTP {status}); retrying without tools"
                        ),
                        None,
                    );
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Records the compacted prefix as the cacheable boundary the next requests continue from.
    ///
    /// The hand-off summary sits directly behind the frozen system turn and the task tail, so the
    /// longest common prefix of every later request covers it and the transports that inject
    /// `cache_control` breakpoints keep that rebuilt prefix warm instead of the dropped history.
    /// The boundary also shields the prefix from the pruning layer.
    fn mark_cache_breakpoint(&mut self) {
        let stable_through = self
            .messages
            .iter()
            .position(|message| {
                matches!(
                    message,
                    ChatMessage::User { content, .. } if content.starts_with(HANDOFF_MARKER)
                )
            })
            .map(|index| index + 1)
            .unwrap_or(self.messages.len());
        let digest = format_blake3_hash(
            serde_json::to_string(&self.messages[..stable_through])
                .unwrap_or_default()
                .as_bytes(),
        );
        self.cache_breakpoint = Some(CacheBreakpoint { stable_through });
        self.emit(
            self.meter.steps(),
            "cache_breakpoint",
            &format!(
                "compacted prefix marked as the cache breakpoint ({stable_through} messages, {digest})"
            ),
            None,
        );
    }

    /// Closes the context question for this session: one final report turn is requested and the
    /// loop then ends with [`StopReason::ContextExhausted`] instead of a provider HTTP 400.
    fn mark_context_exhausted(&mut self, reason: String) {
        if self.context_exhausted.is_some() {
            return;
        }
        self.emit(
            self.meter.steps(),
            "context_exhausted",
            &reason,
            Some(StopReason::ContextExhausted),
        );
        self.context_exhausted = Some(reason);
        if self.summary_requested.is_none() {
            self.summary_requested = Some(StopReason::ContextExhausted);
            self.messages.push(ChatMessage::User {
                content: CONTEXT_EXHAUSTED_PROMPT.to_string(),
                images: Vec::new(),
            });
            self.transcript.push(transcript_entry(
                &self.task.session_id,
                &self.run_id,
                self.task.work_id.as_deref(),
                self.meter.steps(),
                TranscriptRole::User,
                None,
                CONTEXT_EXHAUSTED_PROMPT.to_string(),
            ));
        }
    }

    /// Anchors the context measurement on the provider's own count for the request it just
    /// answered. Only messages appended after this point are estimated incrementally.
    pub(super) fn record_calibration(&mut self, completion: &ChatCompletion) {
        if let Some(calibration) =
            ContextCalibration::from_usage(self.messages.len(), completion.usage)
        {
            self.calibration = Some(calibration);
        }
    }

    /// Current context fill: the provider's last count plus an estimate of what was appended
    /// since, or a pure estimate before the first count.
    fn context_fill_tokens(&self) -> u64 {
        match &self.calibration {
            Some(calibration) => {
                let start = calibration.verified_through.min(self.messages.len());
                calibration.tokens
                    + self.messages[start..]
                        .iter()
                        .map(|message| estimate_message_tokens(message) as u64)
                        .sum::<u64>()
            }
            None => self.raw_context_tokens(),
        }
    }

    /// Estimate of the whole message list, used before the first provider count and to measure
    /// what a compaction reclaimed with one consistent estimator.
    fn raw_context_tokens(&self) -> u64 {
        self.messages
            .iter()
            .map(|message| estimate_message_tokens(message) as u64)
            .sum()
    }
}

/// Replaces a user turn's image parts with their safe summaries.
///
/// Compacted and carried history must never resend image bytes; the summary preserves the MIME,
/// decoded size, and digest prefix without keeping base64 in the conversation.
fn without_image_bytes(message: &ChatMessage) -> ChatMessage {
    match message {
        ChatMessage::User { content, images } if !images.is_empty() => {
            let mut text = content.clone();
            for image in images {
                text.push('\n');
                text.push_str(&image.summary());
            }
            ChatMessage::User {
                content: text,
                images: Vec::new(),
            }
        }
        other => other.clone(),
    }
}

/// Estimates tokens for a single chat message.
pub(super) fn estimate_message_tokens(message: &ChatMessage) -> usize {
    match message {
        ChatMessage::System { content } => estimate_tokens(content),
        ChatMessage::User { content, images } => {
            estimate_tokens(content)
                + images
                    .iter()
                    .map(|image| estimate_tokens(&image.summary()))
                    .sum::<usize>()
        }
        ChatMessage::Assistant {
            content,
            tool_calls,
        } => {
            estimate_tokens(content.as_deref().unwrap_or(""))
                + tool_calls
                    .iter()
                    .map(|call| estimate_tokens(&call.function.arguments))
                    .sum::<usize>()
        }
        ChatMessage::Tool { content, .. } => estimate_tokens(content),
    }
}

/// Groups conversation messages after the initial system+task pair into atomic turn units so an
/// `Assistant` message with `tool_calls` is never separated from its subsequent `Tool` responses.
fn group_conversation_turns(messages: &[ChatMessage]) -> Vec<Vec<&ChatMessage>> {
    let mut groups: Vec<Vec<&ChatMessage>> = Vec::new();
    let mut idx = 0usize;
    while idx < messages.len() {
        let mut group = vec![&messages[idx]];
        if matches!(
            messages[idx],
            ChatMessage::Assistant { ref tool_calls, .. } if !tool_calls.is_empty()
        ) {
            idx += 1;
            while idx < messages.len() && matches!(messages[idx], ChatMessage::Tool { .. }) {
                group.push(&messages[idx]);
                idx += 1;
            }
        } else {
            idx += 1;
        }
        groups.push(group);
    }
    groups
}

/// Builds the deterministic, structured hand-off that replaces the dropped turns.
///
/// It keeps the facts a resumed model needs: the objective, the files already read with their
/// line windows (so nothing is read twice), the files written, the latest verification lines,
/// open errors, recent tool calls, the last plan note, and the previous hand-off when one is
/// folded into this one.
fn build_handoff_summary(dropped: &[&ChatMessage], digest: &str, objective: &str) -> String {
    const MAX_VERIFICATION: usize = 5;
    const MAX_ERRORS: usize = 5;
    const MAX_ACTIONS: usize = 8;
    const MAX_NOTES: usize = 3;

    let mut read_files: Vec<String> = Vec::new();
    let mut modified_files: Vec<String> = Vec::new();
    let mut verification: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut actions: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut prior: Option<String> = None;

    for message in dropped {
        match message {
            ChatMessage::Assistant {
                content,
                tool_calls,
            } => {
                if let Some(text) = content.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    notes.push(truncate_chars(text.lines().next().unwrap_or(text), 160));
                }
                for call in tool_calls {
                    let arg_preview =
                        truncate_chars(call.function.arguments.lines().next().unwrap_or(""), 100);
                    actions.push(format!("{}({})", call.function.name, arg_preview));
                }
            }
            ChatMessage::Tool { content, .. } => {
                if content.starts_with(PRUNED_TOOL_MARKER) {
                    collect_stub_index(content, &mut read_files);
                    continue;
                }
                if let Ok(value) = serde_json::from_str::<Value>(content) {
                    collect_read_index(&value, &mut read_files, 0);
                    collect_modified_files(&value, &mut modified_files, 0);
                }
                for line in content
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                {
                    if is_error_line(line) {
                        push_recent(&mut errors, truncate_chars(line, 200), MAX_ERRORS);
                    } else if is_verification_line(line) {
                        push_recent(
                            &mut verification,
                            truncate_chars(line, 200),
                            MAX_VERIFICATION,
                        );
                    }
                }
            }
            ChatMessage::User { content, .. } if content.starts_with(HANDOFF_MARKER) => {
                prior = Some(truncate_chars(content, 1_200));
            }
            ChatMessage::System { .. } | ChatMessage::User { .. } => {}
        }
    }

    let mut out = format!(
        "{HANDOFF_MARKER} source=rules digest={digest} dropped={} messages",
        dropped.len()
    );
    out.push_str(&format!(
        "\nobjective: {}",
        truncate_chars(objective.lines().next().unwrap_or(objective), 200)
    ));
    if !read_files.is_empty() {
        out.push_str(&format!("\nread_files: {}", read_files.join(", ")));
    }
    if !modified_files.is_empty() {
        out.push_str(&format!("\nmodified_files: {}", modified_files.join(", ")));
    }
    for (name, items) in [("verification", &verification), ("open_errors", &errors)] {
        if !items.is_empty() {
            out.push_str(&format!("\n{name}:\n- {}", items.join("\n- ")));
        }
    }
    if !actions.is_empty() {
        let recent: Vec<&str> = actions
            .iter()
            .rev()
            .take(MAX_ACTIONS)
            .rev()
            .map(String::as_str)
            .collect();
        out.push_str(&format!("\nrecent_tool_calls: {}", recent.join("; ")));
    }
    if !notes.is_empty() {
        let recent: Vec<&str> = notes
            .iter()
            .rev()
            .take(MAX_NOTES)
            .rev()
            .map(String::as_str)
            .collect();
        out.push_str(&format!("\nlast_plan:\n- {}", recent.join("\n- ")));
    }
    if let Some(prior) = prior {
        out.push_str(&format!("\nprior_handoff: {prior}"));
    }
    out
}

/// Instruction that turns the deterministic hand-off into the model-written structured one.
fn handoff_summary_prompt(rules_summary: &str, digest: &str) -> String {
    let source = truncate_chars(rules_summary, HANDOFF_SOURCE_MAX_CHARS);
    format!(
        "The conversation is being compacted to stay inside the context window. Rewrite the \
         factual notes below as the hand-off that replaces the dropped turns.\n\
         Rules:\n\
         - Keep every file path together with its line range, every symbol location, modified \
         file, verification result and open error exactly as recorded.\n\
         - Do not invent facts, do not mention the compaction itself, and do not address the user.\n\
         - Be terse; the whole answer must stay under {HANDOFF_MAX_TOKENS} tokens.\n\
         - Use exactly these sections in this order, writing `none` for an empty one:\n\
         objective: <one line>\n\
         confirmed_facts: <facts with symbol locations, one per line>\n\
         read_files: <path:startLine-endLine, ... so no file is read twice>\n\
         modified_files: <path, ...>\n\
         verification: <latest test or build result>\n\
         open_errors: <unresolved errors>\n\
         next_steps: <what remains>\n\
         \n\
         Notes (digest {digest}):\n{source}"
    )
}

/// Collects a file window (`path:startLine-endLine`) from a JSON tool result into a bounded,
/// deduplicated read index.
fn collect_read_index(value: &Value, index: &mut Vec<String>, depth: usize) {
    const MAX_READ_FILES: usize = 40;
    if depth > 4 {
        return;
    }
    match value {
        Value::Object(map) => {
            if let Some(path) = map.get("path").and_then(Value::as_str) {
                let start = map.get("startLine").and_then(Value::as_u64);
                let end = map.get("endLine").and_then(Value::as_u64);
                let entry = match (start, end) {
                    (Some(start), Some(end)) => format!("{path}:{start}-{end}"),
                    _ => path.to_string(),
                };
                push_index(index, entry, MAX_READ_FILES);
            }
            for nested in map.values() {
                collect_read_index(nested, index, depth + 1);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_read_index(item, index, depth + 1);
            }
        }
        _ => {}
    }
}

/// Collects written files (a `path` next to a write marker) from a JSON tool result.
fn collect_modified_files(value: &Value, files: &mut Vec<String>, depth: usize) {
    const MAX_MODIFIED_FILES: usize = 20;
    if depth > 4 {
        return;
    }
    match value {
        Value::Object(map) => {
            let touched = map.contains_key("replacements")
                || map.contains_key("bytes")
                || map.get("created").is_some()
                || map.get("deleted").is_some();
            if touched && let Some(path) = map.get("path").and_then(Value::as_str) {
                push_index(files, path.to_string(), MAX_MODIFIED_FILES);
            }
            for nested in map.values() {
                collect_modified_files(nested, files, depth + 1);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_modified_files(item, files, depth + 1);
            }
        }
        _ => {}
    }
}

/// Adds an entry to a bounded, deduplicated index.
fn push_index(index: &mut Vec<String>, entry: String, max: usize) {
    if index.len() < max && !index.iter().any(|existing| existing == &entry) {
        index.push(entry);
    }
}

/// Adds an entry to a bounded list that keeps the most recent items.
fn push_recent(items: &mut Vec<String>, entry: String, max: usize) {
    if items.iter().any(|existing| existing == &entry) {
        return;
    }
    items.push(entry);
    if items.len() > max {
        items.remove(0);
    }
}

/// Returns `true` for a tool-output line that reports a verification outcome.
fn is_verification_line(line: &str) -> bool {
    line.starts_with("test result:")
        || line.contains(" tests passed")
        || line.contains(" tests failed")
        || line.starts_with("FAILED ")
        || line.contains("cargo test")
        || line.contains("cargo clippy")
        || line.contains("cargo fmt")
        || line.contains("All tests passed")
        || line.contains("checks passed")
        || line.starts_with("ok:")
        || line.starts_with("PASS ")
        || line.starts_with("FAIL ")
}

/// Returns `true` for a tool-output line that reports a failure.
fn is_error_line(line: &str) -> bool {
    line.starts_with("tool failed")
        || line.starts_with("error[E")
        || line.starts_with("error:")
        || line.starts_with("Error:")
        || line.contains("panicked at")
        || line.contains("mismatch")
        || line.contains("FAILED")
}

/// Re-reads the path index a pruned stub kept, so a later hand-off still lists those files.
fn collect_stub_index(stub: &str, index: &mut Vec<String>) {
    for line in stub.lines() {
        if let Some(paths) = line.strip_prefix("paths: ") {
            for path in paths.split(", ") {
                push_index(index, path.to_string(), 40);
            }
        }
    }
}

/// Builds the stub that replaces one stale tool result, keeping its recoverable facts.
fn pruned_tool_stub(tool: Option<&str>, content: &str) -> String {
    let mut hints: Vec<String> = Vec::new();
    let mut spill: Option<String> = None;
    if let Ok(value) = serde_json::from_str::<Value>(content) {
        collect_read_index(&value, &mut hints, 0);
        collect_spill_ids(&value, &mut spill, 0);
    }
    if spill.is_none() {
        spill = find_spill_id(content);
    }
    let mut stub = format!(
        "{PRUNED_TOOL_MARKER} tool={} bytes={} est_tokens={}",
        tool.unwrap_or("unknown"),
        content.len(),
        estimate_tokens(content),
    );
    if !hints.is_empty() {
        stub.push_str(&format!("\npaths: {}", hints.join(", ")));
    }
    if let Some(id) = spill {
        stub.push_str(&format!(
            "\nspill: {id} (recover with tools.readSpill({{ id: \"{id}\" }}))"
        ));
    }
    stub
}

/// Replaces oversized tool output inside the verbatim tail with stubs until the tail fits.
///
/// The newest turn group is kept whole even when it alone overflows the tail budget, so one large
/// tool result there would otherwise survive every compaction at full size — the cold write that
/// makes a "compaction" reclaim far less than its trigger implies. The oldest oversized results
/// are stubbed first so the freshest output stays verbatim, and the pass stops as soon as the
/// estimated tail fits. Each stub keeps what Layer 1 keeps: the tool name, the `paths:` index with
/// its line ranges, and the `spill:` id that recovers the full output.
fn fit_tail_to_budget(
    kept: Vec<ChatMessage>,
    tool_names: &BTreeMap<String, String>,
    tail_budget: u64,
) -> Vec<ChatMessage> {
    let mut kept = kept;
    let mut tokens: u64 = kept
        .iter()
        .map(|message| estimate_message_tokens(message) as u64)
        .sum();
    if tokens <= tail_budget {
        return kept;
    }
    for message in &mut kept {
        if tokens <= tail_budget {
            break;
        }
        let ChatMessage::Tool {
            content,
            tool_call_id,
        } = message
        else {
            continue;
        };
        if content.starts_with(PRUNED_TOOL_MARKER) || estimate_tokens(content) < PRUNE_MIN_TOKENS {
            continue;
        }
        let stub = pruned_tool_stub(tool_names.get(tool_call_id).map(String::as_str), content);
        let freed = estimate_tokens(content).saturating_sub(estimate_tokens(&stub)) as u64;
        if freed == 0 {
            // A stub that frees nothing would only drop the facts the output still carries.
            continue;
        }
        tokens = tokens.saturating_sub(freed);
        *content = stub;
    }
    kept
}

/// Collects spill ids from a JSON tool result (`spillId`, `spill_id`, ...).
fn collect_spill_ids(value: &Value, spill: &mut Option<String>, depth: usize) {
    if depth > 4 {
        return;
    }
    match value {
        Value::Object(map) => {
            for (key, nested) in map {
                if key.to_ascii_lowercase().contains("spill")
                    && let Some(id) = nested.as_str()
                {
                    spill.get_or_insert_with(|| id.to_string());
                }
                collect_spill_ids(nested, spill, depth + 1);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_spill_ids(item, spill, depth + 1);
            }
        }
        _ => {}
    }
}

/// Extracts the spill id from a spilled-output preview (`output spilled (id=spill_...`).
fn find_spill_id(content: &str) -> Option<String> {
    let anchor = content.find("spill").unwrap_or(0);
    let start = content[anchor..].find("id=")? + anchor + 3;
    let id: String = content[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .collect();
    (!id.is_empty()).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{Assembler, ImagePart, ToolCall, ToolFunction, anthropic_messages};
    use serde_json::json;

    #[test]
    fn compaction_groups_preserve_tool_pairs_and_extract_structured_summary() {
        let msgs = vec![
            ChatMessage::Assistant {
                content: Some("Inspecting src/lib.rs first.".to_string()),
                tool_calls: vec![ToolCall {
                    id: "c1".to_string(),
                    kind: "function".to_string(),
                    function: ToolFunction {
                        name: "execute_code".to_string(),
                        arguments: r#"{"code":"await tools.editFile(...)"}"#.to_string(),
                    },
                }],
            },
            ChatMessage::Tool {
                tool_call_id: "c1".to_string(),
                content: r#"{"path":"src/lib.rs","bytes":128,"replacements":1}"#.to_string(),
            },
            ChatMessage::Assistant {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "c2".to_string(),
                    kind: "function".to_string(),
                    function: ToolFunction {
                        name: "execute_code".to_string(),
                        arguments: r#"{"code":"await tools.runPreset(...)"}"#.to_string(),
                    },
                }],
            },
            ChatMessage::Tool {
                tool_call_id: "c2".to_string(),
                content: "tool failed (fp): error: expected `;`".to_string(),
            },
        ];

        let groups = group_conversation_turns(&msgs);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].len(), 2);
        assert_eq!(groups[1].len(), 2);

        let all: Vec<&ChatMessage> = msgs.iter().collect();
        let summary = build_handoff_summary(&all, "blake3:deadbeef", "fix the parser");
        assert!(summary.contains("[CONTEXT_HANDOFF] source=rules digest=blake3:deadbeef"));
        assert!(summary.contains("objective: fix the parser"));
        assert!(summary.contains("modified_files: src/lib.rs"));
        assert!(summary.contains("recent_tool_calls:"));
        assert!(summary.contains("open_errors:"));
        assert!(summary.contains("last_plan:"));
    }

    #[test]
    fn pruning_keeps_a_recoverable_index_of_the_dropped_tool_output() {
        let bulky = format!(
            r#"{{"path":"src/lib.rs","startLine":10,"endLine":40,"spillId":"spill_abc","content":"{}"}}"#,
            "x".repeat(8_000)
        );
        let stub = pruned_tool_stub(Some("execute_code"), &bulky);
        assert!(stub.starts_with(PRUNED_TOOL_MARKER));
        assert!(stub.contains("tool=execute_code"));
        assert!(stub.contains("paths: src/lib.rs:10-40"));
        assert!(stub.contains("spill: spill_abc"));
        assert!(stub.len() < bulky.len() / 4);
        assert!(estimate_tokens(&stub) < estimate_tokens(&bulky) / 4);

        let preview =
            "output spilled (id=spill_xyz, 9000 bytes, 12 preview lines); call tools.readSpill";
        let stub = pruned_tool_stub(Some("execute_code"), preview);
        assert!(stub.contains("spill: spill_xyz"));
        assert!(find_spill_id(preview).as_deref() == Some("spill_xyz"));
    }

    #[test]
    fn an_oversized_tool_result_in_the_verbatim_tail_is_stubbed_until_the_tail_fits() {
        let tool = |id: &str, repeated: usize| ChatMessage::Tool {
            tool_call_id: id.to_string(),
            content: format!(
                r#"{{"path":"src/huge.rs","startLine":3,"endLine":900,"spillId":"spill_huge","content":"{}"}}"#,
                "x".repeat(repeated)
            ),
        };
        let mut names: BTreeMap<String, String> = BTreeMap::new();
        names.insert("older".to_string(), "execute_code".to_string());
        names.insert("newer".to_string(), "execute_code".to_string());

        // The 16K cap cannot carry both results, so the older one goes and the freshest — which
        // fits the budget on its own (~10K tokens) — rides along verbatim.
        let kept = vec![tool("older", 240_000), tool("newer", 40_000)];
        let fitted = fit_tail_to_budget(kept, &names, 16_384);
        let stubbed: Vec<&String> = fitted
            .iter()
            .filter_map(|message| match message {
                ChatMessage::Tool { content, .. } => {
                    content.starts_with(PRUNED_TOOL_MARKER).then_some(content)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            stubbed.len(),
            1,
            "one oversized result is enough to overrun"
        );
        assert!(
            stubbed[0].contains("paths: src/huge.rs:3-900"),
            "{}",
            stubbed[0]
        );
        assert!(stubbed[0].contains("spill: spill_huge"), "{}", stubbed[0]);
        let remaining: u64 = fitted
            .iter()
            .map(|message| estimate_message_tokens(message) as u64)
            .sum();
        assert!(
            remaining <= 16_384,
            "once the oldest result is stubbed the tail fits the budget: {remaining}"
        );
        let fresh = fitted
            .iter()
            .find(|message| {
                matches!(
                    message,
                    ChatMessage::Tool { tool_call_id, .. } if tool_call_id == "newer"
                )
            })
            .expect("the newest result rides along");
        assert!(
            matches!(fresh, ChatMessage::Tool { content, .. } if content.contains("spill_huge")),
            "the freshest output stays verbatim"
        );

        // A single result bigger than the whole budget is stubbed too — the forced tail group
        // must not re-inflate the rebuilt conversation.
        let single = fit_tail_to_budget(vec![tool("older", 240_000)], &names, 16_384);
        assert!(
            matches!(
                &single[0],
                ChatMessage::Tool { content, .. } if content.starts_with(PRUNED_TOOL_MARKER)
            ),
            "even the last kept group is bounded by the tail budget"
        );
        let remaining: u64 = single
            .iter()
            .map(|message| estimate_message_tokens(message) as u64)
            .sum();
        assert!(
            remaining <= 16_384,
            "the stubbed tail fits the budget: {remaining}"
        );

        // A tail that already fits keeps every result verbatim, however large each one looks.
        let small = ChatMessage::Tool {
            tool_call_id: "older".to_string(),
            content: "x".repeat(4_000),
        };
        let untouched = fit_tail_to_budget(vec![small.clone()], &names, 16_384);
        assert_eq!(untouched[0], small);
    }

    #[test]
    fn image_bytes_become_summaries_when_history_is_rebuilt() {
        let image = ImagePart {
            mime: "image/png".to_string(),
            bytes: vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
            sha256: "abcdef0123456789".repeat(4),
        };
        let original = ChatMessage::User {
            content: "review".to_string(),
            images: vec![image.clone()],
        };
        let compacted = without_image_bytes(&original);
        let compacted_tokens = estimate_message_tokens(&compacted);
        let ChatMessage::User { content, images } = compacted else {
            panic!("user turn must stay a user turn");
        };
        assert!(images.is_empty());
        assert!(content.contains("review"), "{content}");
        assert!(
            content.contains("[image: image/png, 8 bytes, sha256:abcdef012345]"),
            "{content}"
        );
        assert!(!content.contains("89504e470d0a1a0a"));
        assert!(estimate_message_tokens(&original) >= compacted_tokens);
    }

    /// A calibration anchored on the uncached remainder measured 200 tokens for a 9200-token
    /// prompt, so the compaction trigger stayed out of reach until the provider answered HTTP 400.
    #[test]
    fn calibration_anchors_on_the_total_prompt_a_provider_reports() {
        let mut state = Assembler::default();
        let start = json!({
            "type": "message_start",
            "message": {
                "id": "msg_1",
                "usage": {
                    "input_tokens": 200,
                    "cache_read_input_tokens": 8000,
                    "cache_creation_input_tokens": 1000,
                    "output_tokens": 1
                }
            }
        });
        anthropic_messages::apply_event(&start.to_string(), &mut state).expect("message_start");
        let completion = state.finish();

        let calibration = ContextCalibration::from_usage(4, completion.usage).expect("anchor");
        assert_eq!(calibration.tokens, 9200);
        assert_eq!(calibration.verified_through, 4);

        // A turn that reported no prompt tokens leaves the previous anchor in place.
        assert!(ContextCalibration::from_usage(4, LlmUsage::default()).is_none());
    }
}
