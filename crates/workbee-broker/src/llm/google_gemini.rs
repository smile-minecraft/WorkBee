//! Google Gemini transport (`POST {base_url}/models/{model}:streamGenerateContent?alt=sse`).
//!
//! Gemini authenticates with `x-goog-api-key`, takes the frozen prefix as `systemInstruction`,
//! declares tools through `tools[].functionDeclarations`, and answers tool calls with
//! `functionCall` parts that the client replies to with `functionResponse` parts in a `user` turn.
//! Thoughts stream as parts flagged `thought: true`, and prompt cache traffic arrives as
//! `usageMetadata.cachedContentTokenCount`.
//!
//! The stream has no end sentinel: the last event carries `finishReason`, and the response ends
//! when the body closes.

use serde_json::{Value, json};

use super::{
    Assembler, ChatMessage, EventOutcome, LlmClientConfig, LlmError, LlmUsage, PreparedRequest,
    ToolChoice, normalize_stop_reason, parse_event,
};

/// `alt=sse` makes the endpoint stream server-sent events instead of a JSON array.
pub(crate) const STREAM_QUERY: &str = "alt=sse";

/// Builds one `streamGenerateContent` request.
pub(crate) fn prepare(
    config: &LlmClientConfig,
    messages: &[ChatMessage],
    tools: &[Value],
    tool_choice: Option<ToolChoice>,
) -> Result<PreparedRequest, LlmError> {
    let mut system = String::new();
    let mut contents: Vec<Content> = Vec::new();
    // Gemini matches a function response to its call by name, so names are recovered from the
    // assistant turns' own tool calls as the history is walked.
    let mut call_names: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();

    for message in messages {
        match message {
            ChatMessage::System { content } => {
                if !system.is_empty() {
                    system.push_str("\n\n");
                }
                system.push_str(content);
            }
            ChatMessage::User { content, images } => {
                let mut parts = vec![json!({ "text": content })];
                parts.extend(images.iter().map(|image| {
                    json!({
                        "inline_data": {
                            "mime_type": image.mime,
                            "data": image.base64(),
                        },
                    })
                }));
                push_parts(&mut contents, "user", parts);
            }
            ChatMessage::Assistant {
                content,
                tool_calls,
            } => {
                let mut parts = Vec::new();
                if let Some(text) = content.as_deref().filter(|text| !text.trim().is_empty()) {
                    parts.push(json!({ "text": text }));
                }
                for call in tool_calls {
                    call_names.insert(call.id.clone(), call.function.name.clone());
                    parts.push(json!({
                        "functionCall": {
                            "name": call.function.name,
                            "args": parse_arguments(&call.function.arguments),
                        },
                    }));
                }
                // Gemini rejects an empty part list, so an assistant turn with neither text nor
                // tool calls is dropped instead of being sent as blank content.
                if parts.is_empty() {
                    continue;
                }
                push_parts(&mut contents, "model", parts);
            }
            ChatMessage::Tool {
                tool_call_id,
                content,
            } => {
                let name = call_names
                    .get(tool_call_id)
                    .cloned()
                    .unwrap_or_else(|| "tool".to_string());
                push_parts(
                    &mut contents,
                    "user",
                    vec![json!({
                        "functionResponse": {
                            "name": name,
                            "response": { "result": content },
                        },
                    })],
                );
            }
        }
    }

    let mut body = serde_json::Map::new();
    if !system.is_empty() {
        body.insert(
            "systemInstruction".to_string(),
            json!({ "parts": [{ "text": system }] }),
        );
    }
    body.insert(
        "contents".to_string(),
        Value::Array(
            contents
                .into_iter()
                .map(|content| json!({ "role": content.role, "parts": content.parts }))
                .collect(),
        ),
    );

    if !tools.is_empty() {
        let declarations: Vec<Value> = tools
            .iter()
            .map(|tool| {
                let mut value = tool.clone();
                if let Some(object) = value.as_object_mut() {
                    object.remove("type");
                    if let Some(parameters) = object.get_mut("parameters") {
                        sanitize_schema(parameters);
                    }
                }
                value
            })
            .collect();
        body.insert(
            "tools".to_string(),
            Value::Array(vec![json!({ "functionDeclarations": declarations })]),
        );
        if tool_choice == Some(ToolChoice::None) {
            body.insert(
                "toolConfig".to_string(),
                json!({ "functionCallingConfig": { "mode": "NONE" } }),
            );
        }
    }

    let mut generation = serde_json::Map::new();
    if let Some(max_tokens) = config.max_tokens {
        generation.insert("maxOutputTokens".to_string(), json!(max_tokens));
    }
    if let Some(budget) = config.thinking_budget_tokens {
        generation.insert(
            "thinkingConfig".to_string(),
            json!({ "thinkingBudget": budget, "includeThoughts": true }),
        );
    }
    if !generation.is_empty() {
        body.insert("generationConfig".to_string(), Value::Object(generation));
    }

    Ok(PreparedRequest {
        url: config.endpoint()?,
        headers: Vec::new(),
        body: Value::Object(body),
    })
}

/// Applies one `data:` payload of the `streamGenerateContent` stream.
pub(crate) fn apply_event(payload: &str, state: &mut Assembler) -> Result<EventOutcome, LlmError> {
    let chunk = parse_event(payload, "gemini")?;
    if let Some(error) = chunk.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("the Gemini API reported an error");
        return Err(LlmError::Provider(message.to_string()));
    }
    if let Some(candidates) = chunk.get("candidates").and_then(Value::as_array) {
        for candidate in candidates {
            if let Some(parts) = candidate
                .pointer("/content/parts")
                .and_then(Value::as_array)
            {
                for part in parts {
                    if let Some(call) = part.get("functionCall") {
                        let index = state.next_tool_index();
                        let entry = state.tool_call(index);
                        if let Some(name) = call.get("name").and_then(Value::as_str) {
                            entry.name = name.to_string();
                        }
                        if let Some(args) = call.get("args") {
                            entry.arguments = args.to_string();
                        }
                    } else if let Some(text) = part.get("text").and_then(Value::as_str) {
                        if part
                            .get("thought")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                        {
                            state.push_reasoning(text);
                        } else {
                            state.push_text(text);
                        }
                    }
                }
            }
            if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
                state.set_finish_reason(normalize_stop_reason(reason));
            }
        }
    }
    if let Some(usage) = chunk.get("usageMetadata") {
        let field = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or_default();
        state.merge_usage(LlmUsage {
            input: field("promptTokenCount"),
            cache_read: field("cachedContentTokenCount"),
            cache_write: 0,
            output: field("candidatesTokenCount").saturating_add(field("thoughtsTokenCount")),
        });
    }
    Ok(EventOutcome::Continue)
}

/// Reads `models[].name` from a Gemini model listing, dropping the `models/` prefix.
pub(crate) fn parse_models(body: &Value) -> Option<Vec<String>> {
    body.get("models").and_then(Value::as_array).map(|models| {
        models
            .iter()
            .filter_map(|model| model.get("name").and_then(Value::as_str))
            .map(|name| name.trim_start_matches("models/").to_string())
            .collect()
    })
}

/// One `contents` entry under construction.
#[derive(Debug)]
struct Content {
    role: &'static str,
    parts: Vec<Value>,
}

/// Appends parts to the newest turn when the role matches, else opens a new turn.
fn push_parts(contents: &mut Vec<Content>, role: &'static str, parts: Vec<Value>) {
    if let Some(last) = contents.last_mut()
        && last.role == role
    {
        last.parts.extend(parts);
        return;
    }
    contents.push(Content { role, parts });
}

/// Removes JSON Schema keywords that Gemini's declaration subset rejects.
///
/// The shared tool schemas are strict JSON Schema; `generateContent` answers a 400 for
/// `additionalProperties` and `$schema` rather than ignoring them, so the declaration carries the
/// subset Gemini documents instead.
fn sanitize_schema(schema: &mut Value) {
    match schema {
        Value::Object(object) => {
            object.remove("additionalProperties");
            object.remove("$schema");
            for value in object.values_mut() {
                sanitize_schema(value);
            }
        }
        Value::Array(items) => {
            for item in items {
                sanitize_schema(item);
            }
        }
        _ => {}
    }
}

/// Parses an assembled tool-call argument string into the object Gemini expects as `args`.
fn parse_arguments(arguments: &str) -> Value {
    match serde_json::from_str::<Value>(arguments) {
        Ok(value @ Value::Object(_)) => value,
        _ => Value::Object(serde_json::Map::new()),
    }
}
