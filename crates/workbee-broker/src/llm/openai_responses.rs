//! OpenAI Responses API transport (`POST {base_url}/responses`).
//!
//! The Responses API differs from Chat Completions in more than the path: the frozen system
//! prefix travels as `instructions`, conversation turns are `input` items, a tool call is its own
//! `function_call` item answered by a `function_call_output` item, and the stream is a sequence of
//! `response.*` events rather than one delta per chunk. Tool definitions are flat
//! (`type: "function"` with `name`, `description`, `parameters`), and prompt caching is steered by
//! `prompt_cache_key` plus the reported `input_tokens_details.cached_tokens`.

use serde_json::{Map, Value, json};

use super::{
    Assembler, ChatMessage, EventOutcome, LlmClientConfig, LlmError, LlmUsage, PreparedRequest,
    ToolChoice, normalize_stop_reason, parse_event,
};

/// Path appended to `base_url`.
pub(crate) const ENDPOINT_SUFFIX: &str = "/responses";

/// Builds one Responses request.
pub(crate) fn prepare(
    config: &LlmClientConfig,
    messages: &[ChatMessage],
    tools: &[Value],
    tool_choice: Option<ToolChoice>,
) -> Result<PreparedRequest, LlmError> {
    let mut instructions = String::new();
    let mut input: Vec<Value> = Vec::new();
    for message in messages {
        match message {
            ChatMessage::System { content } => {
                if !instructions.is_empty() {
                    instructions.push_str("\n\n");
                }
                instructions.push_str(content);
            }
            ChatMessage::User { content, images } => {
                if images.is_empty() {
                    input.push(json!({
                        "role": "user",
                        "content": content,
                    }));
                } else {
                    let mut parts = vec![json!({ "type": "input_text", "text": content })];
                    parts.extend(images.iter().map(|image| {
                        json!({
                            "type": "input_image",
                            "image_url": image.data_url(),
                        })
                    }));
                    input.push(json!({ "role": "user", "content": parts }));
                }
            }
            ChatMessage::Assistant {
                content,
                tool_calls,
            } => {
                if let Some(text) = content.as_deref().filter(|text| !text.trim().is_empty()) {
                    input.push(json!({
                        "role": "assistant",
                        "content": text,
                    }));
                }
                for call in tool_calls {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": call.id,
                        "name": call.function.name,
                        "arguments": call.function.arguments,
                    }));
                }
            }
            ChatMessage::Tool {
                tool_call_id,
                content,
            } => input.push(json!({
                "type": "function_call_output",
                "call_id": tool_call_id,
                "output": content,
            })),
        }
    }

    let mut body = Map::new();
    body.insert("model".to_string(), json!(config.model));
    if !instructions.is_empty() {
        body.insert("instructions".to_string(), json!(instructions));
    }
    body.insert("input".to_string(), Value::Array(input));
    body.insert("stream".to_string(), Value::Bool(true));

    if !tools.is_empty() {
        let tools: Vec<Value> = tools
            .iter()
            .map(|tool| {
                let mut value = tool.clone();
                if let Some(object) = value.as_object_mut() {
                    object.insert("type".to_string(), json!("function"));
                }
                value
            })
            .collect();
        body.insert("tools".to_string(), Value::Array(tools));
        if tool_choice == Some(ToolChoice::None) {
            body.insert("tool_choice".to_string(), json!("none"));
        }
    }
    if let Some(max_tokens) = config.max_tokens {
        body.insert("max_output_tokens".to_string(), json!(max_tokens));
    }
    if let Some(effort) = &config.reasoning_effort {
        body.insert("reasoning".to_string(), json!({ "effort": effort }));
    }
    if let Some(key) = &config.prompt_cache_key {
        body.insert("prompt_cache_key".to_string(), json!(key));
    }
    if let Some(retention) = &config.prompt_cache_retention {
        body.insert("prompt_cache_retention".to_string(), json!(retention));
    }

    Ok(PreparedRequest {
        url: config.endpoint()?,
        headers: Vec::new(),
        body: Value::Object(body),
    })
}

/// Applies one `data:` payload of the Responses stream.
pub(crate) fn apply_event(payload: &str, state: &mut Assembler) -> Result<EventOutcome, LlmError> {
    let event = parse_event(payload, "responses")?;
    let kind = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match kind {
        "response.output_text.delta" | "response.refusal.delta" => {
            if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                state.push_text(delta);
            }
        }
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                state.push_reasoning(delta);
            }
        }
        "response.output_item.added" => {
            if let Some(item) = event.get("item")
                && item.get("type").and_then(Value::as_str) == Some("function_call")
            {
                let index = output_index(&event, state);
                let entry = state.tool_call(index);
                if let Some(id) = item.get("call_id").and_then(Value::as_str) {
                    entry.id = id.to_string();
                }
                if let Some(name) = item.get("name").and_then(Value::as_str) {
                    entry.name = name.to_string();
                }
                if let Some(arguments) = item.get("arguments").and_then(Value::as_str) {
                    entry.arguments.push_str(arguments);
                }
            }
        }
        "response.function_call_arguments.delta" => {
            let index = output_index(&event, state);
            if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                state.tool_call(index).arguments.push_str(delta);
            }
        }
        "response.function_call_arguments.done" => {
            let index = output_index(&event, state);
            let entry = state.tool_call(index);
            if let Some(arguments) = event.get("arguments").and_then(Value::as_str) {
                entry.arguments = arguments.to_string();
            }
            if let Some(name) = event.get("name").and_then(Value::as_str) {
                entry.name = name.to_string();
            }
        }
        "response.output_item.done" => {
            if let Some(item) = event.get("item")
                && item.get("type").and_then(Value::as_str) == Some("function_call")
            {
                let index = output_index(&event, state);
                let entry = state.tool_call(index);
                if let Some(id) = item.get("call_id").and_then(Value::as_str) {
                    entry.id = id.to_string();
                }
                if let Some(name) = item.get("name").and_then(Value::as_str) {
                    entry.name = name.to_string();
                }
                if let Some(arguments) = item.get("arguments").and_then(Value::as_str)
                    && !arguments.is_empty()
                {
                    entry.arguments = arguments.to_string();
                }
            }
        }
        "response.completed" | "response.incomplete" => {
            if let Some(response) = event.get("response") {
                if let Some(usage) = response.get("usage") {
                    state.merge_usage(usage_from(usage));
                }
                if let Some(reason) = response
                    .get("incomplete_details")
                    .and_then(|details| details.get("reason"))
                    .and_then(Value::as_str)
                {
                    state.set_finish_reason(normalize_stop_reason(reason));
                } else if response.get("status").and_then(Value::as_str) == Some("incomplete") {
                    state.set_finish_reason("length");
                }
            }
            return Ok(EventOutcome::Done);
        }
        "response.failed" => {
            let message = event
                .pointer("/response/error/message")
                .and_then(Value::as_str)
                .unwrap_or("the responses API reported a failed response");
            return Err(LlmError::Provider(message.to_string()));
        }
        "error" => {
            let message = event
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| event.pointer("/error/message").and_then(Value::as_str))
                .unwrap_or("the responses API reported an error");
            return Err(LlmError::Provider(message.to_string()));
        }
        // Lifecycle markers (`response.created`, `content_part.added`, ...) carry no state here.
        _ => {}
    }
    Ok(EventOutcome::Continue)
}

/// Reads `data[].id` from an OpenAI-style model listing.
pub(crate) fn parse_models(body: &Value) -> Option<Vec<String>> {
    body.get("data").and_then(Value::as_array).map(|data| {
        data.iter()
            .filter_map(|model| model.get("id").and_then(Value::as_str).map(str::to_string))
            .collect()
    })
}

/// Index to key one function call by: the event's `output_index`, else the next free slot.
fn output_index(event: &Value, state: &mut Assembler) -> usize {
    event
        .get("output_index")
        .and_then(Value::as_u64)
        .map_or_else(
            || state.next_tool_index(),
            |index| usize::try_from(index).unwrap_or(usize::MAX),
        )
}

/// Maps a Responses `usage` object onto the shared counters.
fn usage_from(usage: &Value) -> LlmUsage {
    let field = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or_default();
    LlmUsage {
        input: field("input_tokens"),
        cache_read: usage
            .pointer("/input_tokens_details/cached_tokens")
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        cache_write: field("cache_creation_input_tokens"),
        output: field("output_tokens"),
    }
}
