//! OpenAI Chat Completions transport (`POST {base_url}/chat/completions`).
//!
//! This is the protocol WorkBee has always spoken, and its request body is unchanged: the frozen
//! tool schema is sent flat with an added `type: "function"`, and `stream_options.include_usage`
//! asks providers to report token usage on the final chunk. The optional fields
//! (`reasoning_effort`, `prompt_cache_key`, `prompt_cache_retention`) are only added when the
//! operator configured them, so an unmodified `[llm]` keeps producing byte-identical requests.
//! `cache_control_mode = "anthropic_ephemeral"` opts into Anthropic-style cache breakpoints for
//! gateways that proxy them: the system prefix becomes a cache-controlled text block, the last
//! tool definition carries `cache_control`, and the last stable conversation turn keeps a rolling
//! marker, so a long session stays cached across turns.

use serde::Serialize;
use serde_json::{Value, json};

use super::{
    Assembler, BreakpointBudget, CacheControlMode, ChatMessage, EventOutcome, LlmClientConfig,
    LlmError, LlmUsage, PreparedRequest, RequestOptions, ToolChoice, normalize_stop_reason,
    parse_event, slice_is_empty,
};

/// Path appended to `base_url`.
pub(crate) const ENDPOINT_SUFFIX: &str = "/chat/completions";

/// Builds one Chat Completions request.
pub(crate) fn prepare(
    config: &LlmClientConfig,
    messages: &[ChatMessage],
    tools: &[Value],
    tool_choice: Option<ToolChoice>,
    options: RequestOptions,
) -> Result<PreparedRequest, LlmError> {
    // `anthropic_ephemeral` turns on the breakpoints Anthropic-style gateways understand: a text
    // block covering the system prefix, a marker on the last tool definition, and a rolling
    // marker on the last stable conversation turn. The default path serializes the message
    // structs unchanged, so an unmodified config stays byte-identical.
    let cached = config.cache_control_mode == CacheControlMode::AnthropicEphemeral;
    let last_tool = tools.len().saturating_sub(1);
    let tools: Vec<Value> = tools
        .iter()
        .enumerate()
        .map(|(index, tool)| {
            let mut value = tool.clone();
            if let Some(object) = value.as_object_mut() {
                object.insert("type".to_string(), Value::String("function".to_string()));
                if cached && index == last_tool {
                    object.insert("cache_control".to_string(), ephemeral_cache());
                }
            }
            value
        })
        .collect();
    let has_images = messages
        .iter()
        .any(|message| matches!(message, ChatMessage::User { images, .. } if !images.is_empty()));
    // The frozen prefix spends the first breakpoints; the conversation markers get what is left.
    let marked = if cached {
        let system_breakpoints = messages
            .iter()
            .filter(|message| matches!(message, ChatMessage::System { .. }))
            .count();
        conversation_markers(
            messages,
            options,
            system_breakpoints + usize::from(!tools.is_empty()),
        )
    } else {
        Vec::new()
    };
    let messages = if cached || has_images {
        ChatMessages::CacheControlled(wire_messages(messages, cached, &marked)?)
    } else {
        ChatMessages::Plain(messages)
    };

    let body = ChatRequest {
        model: &config.model,
        messages,
        tools: &tools,
        tool_choice,
        stream: true,
        stream_options: StreamOptions {
            include_usage: true,
        },
        max_tokens: config.max_tokens,
        reasoning_effort: config.reasoning_effort.as_deref(),
        prompt_cache_key: config.prompt_cache_key.as_deref(),
        prompt_cache_retention: config.prompt_cache_retention.as_deref(),
    };
    let body = serde_json::to_value(body)
        .map_err(|err| LlmError::InvalidConfig(format!("cannot encode chat request: {err}")))?;
    Ok(PreparedRequest {
        url: config.endpoint()?,
        headers: Vec::new(),
        body,
    })
}

/// Marks one content block as a prompt-cache boundary for Anthropic-compatible gateways.
fn ephemeral_cache() -> Value {
    json!({ "type": "ephemeral" })
}

/// Message indices whose last content block earns a `cache_control` marker.
///
/// The newest message is never marked because it changes on every request: the rolling marker
/// goes on the newest message before it that can hold one, which is the last prefix the next
/// request repeats verbatim. A compaction also hands over the `[CONTEXT_HANDOFF]` turn that
/// closes the prefix it rebuilt, and that anchor only adds a marker when it is not already the
/// rolling one. Both markers are dropped once the frozen prefix spent the breakpoint budget.
fn conversation_markers(
    messages: &[ChatMessage],
    options: RequestOptions,
    spent: usize,
) -> Vec<usize> {
    let mut budget = BreakpointBudget::with_spent(spent);
    let mut marked = Vec::new();
    let conversation: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| !matches!(message, ChatMessage::System { .. }))
        .map(|(index, _)| index)
        .collect();
    let rolling = conversation
        .iter()
        .rev()
        .skip(1)
        .find(|index| can_be_marked(&messages[**index]));
    if let Some(rolling) = rolling
        && budget.take()
    {
        marked.push(*rolling);
    }
    if let Some(anchor) = options.stable_anchor
        && anchor < messages.len()
        && can_be_marked(&messages[anchor])
        && !marked.contains(&anchor)
        && budget.take()
    {
        marked.push(anchor);
    }
    marked
}

/// Whether a message has a content block a `cache_control` marker can attach to.
///
/// An assistant turn that only carries tool calls serializes without any content, so the rolling
/// marker walks back to the newest message that does have one.
fn can_be_marked(message: &ChatMessage) -> bool {
    match message {
        ChatMessage::Assistant { content, .. } => {
            content.as_deref().is_some_and(|text| !text.is_empty())
        }
        _ => true,
    }
}

/// Serializes the conversation, adding provider-native image blocks only where needed.
///
/// With no images and no cache-control mode, callers keep the plain struct encoding. When either
/// feature is active, each message is converted individually so a text-only turn stays in its
/// original shape.
fn wire_messages(
    messages: &[ChatMessage],
    cached: bool,
    marked: &[usize],
) -> Result<Vec<Value>, LlmError> {
    messages
        .iter()
        .enumerate()
        .map(|(index, message)| {
            let mut value = serde_json::to_value(message).map_err(|err| {
                LlmError::InvalidConfig(format!("cannot encode chat message: {err}"))
            })?;
            if cached
                && value.get("role").and_then(Value::as_str) == Some("system")
                && let Some(text) = value.get("content").and_then(Value::as_str)
            {
                value["content"] = json!([{
                    "type": "text",
                    "text": text,
                    "cache_control": ephemeral_cache(),
                }]);
            }
            if let ChatMessage::User { content, images } = message
                && !images.is_empty()
            {
                let mut parts = vec![json!({ "type": "text", "text": content })];
                parts.extend(images.iter().map(|image| {
                    json!({
                        "type": "image_url",
                        "image_url": { "url": image.data_url() },
                    })
                }));
                value["content"] = Value::Array(parts);
            }
            if cached && marked.contains(&index) {
                mark_last_block(&mut value);
            }
            Ok(value)
        })
        .collect()
}

/// Adds the rolling or anchor `cache_control` to the last content block of one message.
///
/// A body that is still a plain string becomes a single cache-controlled text block; an array
/// body (a user turn carrying inline images) keeps every block as it was and only its last one
/// gains the marker, so no text or image payload is reshaped.
fn mark_last_block(value: &mut Value) {
    let Some(content) = value.get_mut("content") else {
        return;
    };
    if let Some(blocks) = content.as_array_mut() {
        if let Some(block) = blocks.last_mut().and_then(Value::as_object_mut)
            && !block.contains_key("cache_control")
        {
            block.insert("cache_control".to_string(), ephemeral_cache());
        }
        return;
    }
    if let Some(text) = content.as_str() {
        if text.is_empty() {
            return;
        }
        let text = text.to_string();
        *content = json!([{
            "type": "text",
            "text": text,
            "cache_control": ephemeral_cache(),
        }]);
    }
}

/// Applies one `data:` payload of the Chat Completions stream.
pub(crate) fn apply_event(payload: &str, state: &mut Assembler) -> Result<EventOutcome, LlmError> {
    let chunk: StreamChunk = serde_json::from_value(parse_event(payload, "chat completions")?)
        .map_err(|err| LlmError::InvalidSse(format!("invalid chat completions chunk: {err}")))?;
    if let Some(reason) = chunk
        .choices
        .iter()
        .filter_map(|choice| choice.finish_reason.as_deref())
        .next()
    {
        state.set_finish_reason(normalize_stop_reason(reason));
    }
    for choice in chunk.choices {
        if let Some(content) = choice.delta.content {
            state.push_text(&content);
        }
        if let Some(reasoning) = choice.delta.reasoning_content {
            state.push_reasoning(&reasoning);
        }
        for delta in choice.delta.tool_calls.unwrap_or_default() {
            let entry = state.tool_call(delta.index);
            if let Some(id) = delta.id {
                entry.id = id;
            }
            if let Some(kind) = delta.kind {
                entry.kind = kind;
            }
            if let Some(function) = delta.function {
                if let Some(name) = function.name {
                    entry.name.push_str(&name);
                }
                if let Some(arguments) = function.arguments {
                    entry.arguments.push_str(&arguments);
                }
            }
        }
    }
    if let Some(usage) = chunk.usage {
        state.merge_usage(usage.normalized());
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

#[derive(Debug, Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: ChatMessages<'a>,
    /// Omitted entirely when empty: an empty array is rejected by several gateways.
    #[serde(skip_serializing_if = "slice_is_empty")]
    tools: &'a [Value],
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<ToolChoice>,
    stream: bool,
    stream_options: StreamOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_retention: Option<&'a str>,
}

/// Message encoding: the unchanged struct encoding, or cache-controlled content blocks.
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ChatMessages<'a> {
    /// The legacy shape every request has always used.
    Plain(&'a [ChatMessage]),
    /// OpenAI-compatible gateways that proxy Anthropic caching take cache-controlled blocks.
    CacheControlled(Vec<Value>),
}

#[derive(Debug, Serialize)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Debug, serde::Deserialize)]
struct StreamChunk {
    #[serde(default)]
    choices: Vec<StreamChoice>,
    usage: Option<RawUsage>,
}

#[derive(Debug, serde::Deserialize)]
struct StreamChoice {
    #[serde(default)]
    delta: StreamDelta,
    finish_reason: Option<String>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct StreamDelta {
    content: Option<String>,
    /// Reasoning text under any of the provider spellings; never sent back to the endpoint.
    #[serde(default, alias = "reasoning", alias = "thinking")]
    reasoning_content: Option<String>,
    tool_calls: Option<Vec<ToolCallDelta>>,
}

#[derive(Debug, serde::Deserialize)]
struct ToolCallDelta {
    index: usize,
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    function: Option<ToolFunctionDelta>,
}

#[derive(Debug, serde::Deserialize)]
struct ToolFunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct RawUsage {
    input: Option<u64>,
    input_tokens: Option<u64>,
    prompt_tokens: Option<u64>,
    #[serde(rename = "cacheRead")]
    cache_read_camel: Option<u64>,
    cache_read: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    #[serde(rename = "cacheWrite")]
    cache_write_camel: Option<u64>,
    cache_write: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    output: Option<u64>,
    output_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    prompt_tokens_details: Option<PromptTokenDetails>,
    #[serde(rename = "promptTokensDetails")]
    prompt_tokens_details_camel: Option<PromptTokenDetails>,
    input_tokens_details: Option<PromptTokenDetails>,
    completion_tokens_details: Option<CompletionTokenDetails>,
    #[serde(rename = "completionTokensDetails")]
    completion_tokens_details_camel: Option<CompletionTokenDetails>,
    output_tokens_details: Option<CompletionTokenDetails>,
}

impl RawUsage {
    fn prompt_details_field(
        &self,
        pick: impl Fn(&PromptTokenDetails) -> Option<u64>,
    ) -> Option<u64> {
        [
            self.prompt_tokens_details.as_ref(),
            self.prompt_tokens_details_camel.as_ref(),
            self.input_tokens_details.as_ref(),
        ]
        .into_iter()
        .flatten()
        .find_map(pick)
    }

    fn completion_details_field(
        &self,
        pick: impl Fn(&CompletionTokenDetails) -> Option<u64>,
    ) -> Option<u64> {
        [
            self.completion_tokens_details.as_ref(),
            self.completion_tokens_details_camel.as_ref(),
            self.output_tokens_details.as_ref(),
        ]
        .into_iter()
        .flatten()
        .find_map(pick)
    }

    fn input(&self) -> Option<u64> {
        self.input
            .or(self.input_tokens)
            .or(self.prompt_tokens)
            .or_else(|| self.prompt_details_field(|d| d.input.or(d.input_tokens)))
    }

    fn cache_read(&self) -> Option<u64> {
        self.cache_read_camel
            .or(self.cache_read)
            .or(self.cache_read_input_tokens)
            .or_else(|| self.prompt_details_field(|d| d.cached_tokens.or(d.cached_tokens_camel)))
    }

    fn cache_write(&self) -> Option<u64> {
        self.cache_write_camel
            .or(self.cache_write)
            .or(self.cache_creation_input_tokens)
            .or_else(|| {
                self.prompt_details_field(|d| {
                    d.cache_creation_tokens.or(d.cache_creation_tokens_camel)
                })
            })
    }

    fn output(&self) -> Option<u64> {
        self.output
            .or(self.output_tokens)
            .or(self.completion_tokens)
            .or_else(|| self.completion_details_field(|d| d.output.or(d.output_tokens)))
    }

    /// Resolves the reported counters into the shared shape, where `input` is the total prompt
    /// token count and therefore already contains `cache_read` and `cache_write`.
    ///
    /// OpenAI, and the gateways that copy its shape, report that total directly in `prompt_tokens`
    /// and only break the cached part out under `prompt_tokens_details`, so nothing is added to
    /// it. Anthropic - and the gateways that forward its raw usage object - instead report
    /// `input_tokens` as the uncached remainder beside separate `cache_read_input_tokens` /
    /// `cache_creation_input_tokens` counters, a spelling recognized here by its own field names.
    /// A reported total that is smaller than the cache counters it ships with can only be the
    /// uncached remainder as well, so it is normalized the same way instead of letting the cache
    /// read exceed the prompt it was part of.
    fn normalized(&self) -> LlmUsage {
        let cache_read = self.cache_read().unwrap_or_default();
        let cache_write = self.cache_write().unwrap_or_default();
        let reported = self.input().unwrap_or_default();
        let cached = cache_read.saturating_add(cache_write);
        let input = if self.anthropic_counters() || reported < cached {
            reported.saturating_add(cached)
        } else {
            reported
        };
        LlmUsage {
            input,
            cache_read,
            cache_write,
            output: self.output().unwrap_or_default(),
        }
    }

    /// `true` when the object reports Anthropic's uncached-remainder counters and no OpenAI field
    /// that would already carry the total prompt.
    fn anthropic_counters(&self) -> bool {
        let openai_total = self.prompt_tokens.is_some()
            || self.prompt_tokens_details.is_some()
            || self.prompt_tokens_details_camel.is_some()
            || self.input_tokens_details.is_some();
        let anthropic_cache =
            self.cache_read_input_tokens.is_some() || self.cache_creation_input_tokens.is_some();
        !openai_total && (anthropic_cache || self.input_tokens.is_some())
    }
}

#[derive(Debug, serde::Deserialize)]
struct PromptTokenDetails {
    input: Option<u64>,
    input_tokens: Option<u64>,
    cached_tokens: Option<u64>,
    #[serde(rename = "cachedTokens")]
    cached_tokens_camel: Option<u64>,
    cache_creation_tokens: Option<u64>,
    #[serde(rename = "cacheCreationTokens")]
    cache_creation_tokens_camel: Option<u64>,
}

#[derive(Debug, serde::Deserialize)]
struct CompletionTokenDetails {
    output: Option<u64>,
    output_tokens: Option<u64>,
}
