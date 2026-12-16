//! Anthropic Messages API transport (`POST {base_url}/v1/messages`).
//!
//! Anthropic authenticates with `x-api-key` plus an `anthropic-version` header, requires
//! `max_tokens`, and takes the frozen prefix as `system` content blocks. Prompt caching is explicit:
//! up to four `cache_control: {"type": "ephemeral"}` breakpoints mark the parts that stay stable
//! across turns, and the response reports `cache_creation_input_tokens` /
//! `cache_read_input_tokens` so the loop can report real cache traffic.
//!
//! This transport keeps the breakpoints WorkBee benefits from: the system prefix, the last tool
//! definition, the turn before the newest one — the boundary that stops moving as the conversation
//! grows — and, after a compaction, the `[CONTEXT_HANDOFF]` turn that closes the rebuilt prefix.
//! `[llm].cache_control_mode = "off"` removes all of them; the default `"auto"` and
//! `"anthropic_ephemeral"` both keep them.

use serde_json::{Value, json};

use super::{
    Assembler, BreakpointBudget, ChatMessage, EventOutcome, LlmClientConfig, LlmError, LlmUsage,
    PreparedRequest, RequestOptions, ToolChoice, normalize_stop_reason, parse_event,
};

/// `max_tokens` sent when neither `[llm] max_tokens` nor a thinking budget is configured.
const DEFAULT_MAX_TOKENS: u32 = 8192;

/// Marks one block as a prompt-cache boundary.
fn ephemeral_cache() -> Value {
    json!({ "type": "ephemeral" })
}

/// Builds one Messages request.
pub(crate) fn prepare(
    config: &LlmClientConfig,
    messages: &[ChatMessage],
    tools: &[Value],
    tool_choice: Option<ToolChoice>,
    options: RequestOptions,
) -> Result<PreparedRequest, LlmError> {
    let max_tokens = match (config.max_tokens, config.thinking_budget_tokens) {
        (Some(max_tokens), Some(budget)) if max_tokens <= budget => {
            return Err(LlmError::InvalidConfig(format!(
                "anthropic_messages: max_tokens ({max_tokens}) must be greater than \
                 thinking_budget_tokens ({budget})"
            )));
        }
        (Some(max_tokens), _) => max_tokens,
        (None, Some(budget)) => budget.saturating_add(DEFAULT_MAX_TOKENS),
        (None, None) => DEFAULT_MAX_TOKENS,
    };

    let mut system = String::new();
    let mut turns: Vec<Turn> = Vec::new();
    // The compaction anchor is one message of the conversation. Turns merge consecutive
    // same-role messages, so its position is tracked while the turns are built instead of being
    // searched for afterwards.
    let anchor_message = options
        .stable_anchor
        .filter(|index| *index < messages.len());
    let mut anchor_block: Option<(usize, usize)> = None;
    for (index, message) in messages.iter().enumerate() {
        let position = match message {
            ChatMessage::System { content } => {
                if !system.is_empty() {
                    system.push_str("\n\n");
                }
                system.push_str(content);
                None
            }
            ChatMessage::User { content, images } => {
                let mut blocks = vec![text_block(content)];
                blocks.extend(images.iter().map(|image| {
                    json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": image.mime,
                            "data": image.base64(),
                        },
                    })
                }));
                Some(push_blocks(&mut turns, "user", blocks))
            }
            ChatMessage::Assistant {
                content,
                tool_calls,
            } => {
                let mut blocks = Vec::new();
                if let Some(text) = content.as_deref().filter(|text| !text.trim().is_empty()) {
                    blocks.push(text_block(text));
                }
                for call in tool_calls {
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.function.name,
                        "input": parse_arguments(&call.function.arguments),
                    }));
                }
                // Anthropic rejects an empty text block, so an assistant turn with neither text
                // nor tool calls is dropped instead of being sent as blank content.
                if blocks.is_empty() {
                    continue;
                }
                Some(push_blocks(&mut turns, "assistant", blocks))
            }
            ChatMessage::Tool {
                tool_call_id,
                content,
            } => Some(push_blocks(
                &mut turns,
                "user",
                vec![json!({
                    "type": "tool_result",
                    "tool_use_id": tool_call_id,
                    "content": content,
                })],
            )),
        };
        if Some(index) == anchor_message {
            anchor_block = position;
        }
    }

    // The system block and the last tool definition already spent two of the four breakpoints
    // Anthropic accepts, so the rolling turn and the compaction anchor share what is left.
    let cache_control = config.cache_control_mode.injects_breakpoints();
    let mut budget = BreakpointBudget::with_spent(
        usize::from(!system.is_empty()) + usize::from(!tools.is_empty()),
    );
    // The turn before the newest one is the last stable prefix: everything before it is identical
    // to the previous request, so it earns the third breakpoint.
    if cache_control && turns.len() >= 2 && budget.take() {
        let index = turns.len() - 2;
        if let Some(block) = turns[index].blocks.last_mut()
            && block.get("cache_control").is_none()
        {
            block["cache_control"] = ephemeral_cache();
        }
    }
    // The `[CONTEXT_HANDOFF]` turn a compaction rebuilt the prefix around earns the fourth
    // breakpoint, unless the rolling marker already sits on the same block.
    if cache_control
        && budget.take()
        && let Some((turn, block)) = anchor_block
        && let Some(entry) = turns
            .get_mut(turn)
            .and_then(|turn| turn.blocks.get_mut(block))
        && entry.get("cache_control").is_none()
    {
        entry["cache_control"] = ephemeral_cache();
    }

    let mut body = serde_json::Map::new();
    body.insert("model".to_string(), json!(config.model));
    body.insert("max_tokens".to_string(), json!(max_tokens));
    body.insert("stream".to_string(), Value::Bool(true));
    if !system.is_empty() {
        let mut block = text_block(&system);
        if cache_control {
            block["cache_control"] = ephemeral_cache();
        }
        body.insert("system".to_string(), Value::Array(vec![block]));
    }
    body.insert(
        "messages".to_string(),
        Value::Array(
            turns
                .into_iter()
                .map(|turn| json!({ "role": turn.role, "content": turn.blocks }))
                .collect(),
        ),
    );

    if !tools.is_empty() {
        let last = tools.len() - 1;
        let tools: Vec<Value> = tools
            .iter()
            .enumerate()
            .map(|(index, tool)| {
                let mut value = tool.clone();
                if let Some(object) = value.as_object_mut() {
                    object.remove("type");
                    if let Some(parameters) = object.remove("parameters") {
                        object.insert("input_schema".to_string(), parameters);
                    }
                    if cache_control && index == last {
                        object.insert("cache_control".to_string(), ephemeral_cache());
                    }
                }
                value
            })
            .collect();
        body.insert("tools".to_string(), Value::Array(tools));
        if tool_choice == Some(ToolChoice::None) {
            body.insert("tool_choice".to_string(), json!({ "type": "none" }));
        }
    }
    if let Some(budget) = config.thinking_budget_tokens {
        body.insert(
            "thinking".to_string(),
            json!({ "type": "enabled", "budget_tokens": budget }),
        );
    }

    Ok(PreparedRequest {
        url: config.endpoint()?,
        headers: Vec::new(),
        body: Value::Object(body),
    })
}

/// Applies one `data:` payload of the Messages stream.
pub(crate) fn apply_event(payload: &str, state: &mut Assembler) -> Result<EventOutcome, LlmError> {
    let event = parse_event(payload, "anthropic messages")?;
    let kind = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match kind {
        "message_start" => {
            if let Some(usage) = event.pointer("/message/usage") {
                state.merge_usage(usage_from(usage));
            }
        }
        "content_block_start" => {
            let index = block_index(&event);
            match event.pointer("/content_block/type").and_then(Value::as_str) {
                Some("tool_use") => {
                    let block = event.get("content_block").cloned().unwrap_or(Value::Null);
                    let entry = state.tool_call(index);
                    if let Some(id) = block.get("id").and_then(Value::as_str) {
                        entry.id = id.to_string();
                    }
                    if let Some(name) = block.get("name").and_then(Value::as_str) {
                        entry.name = name.to_string();
                    }
                }
                Some("text") => {
                    if let Some(text) = event.pointer("/content_block/text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        state.push_text(text);
                    }
                }
                Some("thinking") => {
                    if let Some(text) = event
                        .pointer("/content_block/thinking")
                        .and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        state.push_reasoning(text);
                    }
                }
                _ => {}
            }
        }
        "content_block_delta" => {
            let index = block_index(&event);
            let delta = event.get("delta").cloned().unwrap_or(Value::Null);
            match delta.get("type").and_then(Value::as_str) {
                Some("text_delta") => {
                    if let Some(text) = delta.get("text").and_then(Value::as_str) {
                        state.push_text(text);
                    }
                }
                Some("thinking_delta") => {
                    if let Some(text) = delta.get("thinking").and_then(Value::as_str) {
                        state.push_reasoning(text);
                    }
                }
                Some("input_json_delta") => {
                    if let Some(partial) = delta.get("partial_json").and_then(Value::as_str) {
                        state.tool_call(index).arguments.push_str(partial);
                    }
                }
                // `signature_delta` carries the thinking signature; it is not sent back.
                _ => {}
            }
        }
        "message_delta" => {
            if let Some(reason) = event.pointer("/delta/stop_reason").and_then(Value::as_str) {
                state.set_finish_reason(normalize_stop_reason(reason));
            }
            if let Some(usage) = event.get("usage") {
                state.merge_usage(usage_from(usage));
            }
        }
        "message_stop" => return Ok(EventOutcome::Done),
        "error" => {
            let message = event
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("the messages API reported an error");
            return Err(LlmError::Provider(message.to_string()));
        }
        // `ping`, `content_block_stop`, and future event types carry no state here.
        _ => {}
    }
    Ok(EventOutcome::Continue)
}

/// Reads `data[].id` from an Anthropic-style model listing.
pub(crate) fn parse_models(body: &Value) -> Option<Vec<String>> {
    body.get("data").and_then(Value::as_array).map(|data| {
        data.iter()
            .filter_map(|model| model.get("id").and_then(Value::as_str).map(str::to_string))
            .collect()
    })
}

/// One conversation turn under construction.
#[derive(Debug)]
struct Turn {
    role: &'static str,
    blocks: Vec<Value>,
}

/// Appends blocks to the newest turn when the role matches, else opens a new turn.
///
/// The Messages API expects alternating roles and merges consecutive ones, so building the merged
/// shape here keeps the request deterministic and the cache breakpoints meaningful. The returned
/// `(turn, block)` pair points at the last block these blocks produced, so a caller can mark one
/// exact message after the merge.
fn push_blocks(turns: &mut Vec<Turn>, role: &'static str, blocks: Vec<Value>) -> (usize, usize) {
    if let Some(last) = turns.last_mut()
        && last.role == role
    {
        last.blocks.extend(blocks);
    } else {
        turns.push(Turn { role, blocks });
    }
    let turn = turns.len() - 1;
    (turn, turns[turn].blocks.len().saturating_sub(1))
}

fn text_block(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

/// Parses an assembled tool-call argument string into the object Anthropic expects.
fn parse_arguments(arguments: &str) -> Value {
    match serde_json::from_str::<Value>(arguments) {
        Ok(value @ Value::Object(_)) => value,
        _ => Value::Object(serde_json::Map::new()),
    }
}

fn block_index(event: &Value) -> usize {
    event
        .get("index")
        .and_then(Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .unwrap_or_default()
}

/// Maps a Messages `usage` object onto the shared counters.
///
/// `input_tokens` counts only the prompt tokens that were sent uncached; the cache reads and the
/// cache writes are reported beside it. The shared `input` counter is the total prompt, which is
/// what the prompt-cache hit rate, the cost estimate and the context calibration all assume, so
/// the three buckets are added together here instead of hiding the cache traffic from every
/// consumer.
fn usage_from(usage: &Value) -> LlmUsage {
    let field = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or_default();
    let cache_read = field("cache_read_input_tokens");
    let cache_write = field("cache_creation_input_tokens");
    LlmUsage {
        input: field("input_tokens")
            .saturating_add(cache_read)
            .saturating_add(cache_write),
        cache_read,
        cache_write,
        output: field("output_tokens"),
    }
}
