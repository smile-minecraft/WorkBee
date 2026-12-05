//! OpenAI-compatible streaming chat client used by the Agent Loop.
//!
//! Only `reqwest` features `rustls`, `stream`, and `json` are enabled, so the daemon has no
//! native-OpenSSL dependency and builds on macOS and Linux. The API key is read directly from the
//! environment for each request and is never stored, logged, or included in an error message.

use std::collections::BTreeMap;
use std::env;
use std::sync::Arc;

use futures::StreamExt;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio_util::sync::CancellationToken;

/// Environment variable holding the optional LLM API key.
pub const WORKBEE_LLM_API_KEY_ENV: &str = "WORKBEE_LLM_API_KEY";
/// Environment variable overriding the OpenAI-compatible base URL.
pub const WORKBEE_LLM_BASE_URL_ENV: &str = "WORKBEE_LLM_BASE_URL";
/// Environment variable overriding the default model name.
pub const WORKBEE_LLM_MODEL_ENV: &str = "WORKBEE_LLM_MODEL";
/// Base URL used when no override is configured (a local OpenAI-compatible endpoint).
pub const DEFAULT_LLM_BASE_URL: &str = "http://127.0.0.1:11434/v1";
/// Model used when no override is configured.
pub const DEFAULT_LLM_MODEL: &str = "workbee-local";

/// Fail-closed client configuration. The key itself is never part of this struct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmClientConfig {
    /// OpenAI-compatible base URL, without the trailing `/chat/completions`.
    pub base_url: String,
    /// Model name sent in every request.
    pub model: String,
    /// Name of the environment variable from which the API key is read.
    pub api_key_env: String,
    /// Optional `max_tokens` ceiling sent to the endpoint.
    pub max_tokens: Option<u32>,
    /// Whether a missing API key is a hard error (never silently unauthenticated).
    pub require_api_key: bool,
}

impl Default for LlmClientConfig {
    fn default() -> Self {
        Self {
            base_url: env::var(WORKBEE_LLM_BASE_URL_ENV)
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| DEFAULT_LLM_BASE_URL.to_string()),
            model: env::var(WORKBEE_LLM_MODEL_ENV)
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| DEFAULT_LLM_MODEL.to_string()),
            api_key_env: WORKBEE_LLM_API_KEY_ENV.to_string(),
            max_tokens: None,
            require_api_key: false,
        }
    }
}

impl LlmClientConfig {
    /// Builds a config for an explicit base URL and model, keeping the default key environment.
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            model: model.into(),
            ..Self::default()
        }
    }

    /// Overrides the environment variable name used for the API key.
    pub fn with_api_key_env(mut self, name: impl Into<String>) -> Self {
        self.api_key_env = name.into();
        self
    }

    /// Sets the optional `max_tokens` request field.
    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }

    /// Requires an API key, failing closed when the environment variable is unset.
    pub fn requiring_api_key(mut self) -> Self {
        self.require_api_key = true;
        self
    }

    fn endpoint(&self) -> Result<String, LlmError> {
        let base = self.base_url.trim().trim_end_matches('/');
        if !base.starts_with("http://") && !base.starts_with("https://") {
            return Err(LlmError::InvalidConfig(
                "baseUrl must start with http:// or https://".to_string(),
            ));
        }
        Ok(format!("{base}/chat/completions"))
    }
}

/// Supplies the bearer token for one request.
///
/// Production code uses [`EnvApiKeyProvider`], which reads the key from the environment for every
/// request and never stores it. Tests inject a fixed provider so endpoints can assert the header
/// without mutating process-wide state.
pub trait ApiKeyProvider: std::fmt::Debug + Send + Sync {
    /// Returns the API key, or `None` for endpoints that do not authenticate.
    fn api_key(&self) -> Option<String>;
}

/// Default [`ApiKeyProvider`] reading `<env_var>` on each call.
#[derive(Debug, Clone)]
pub struct EnvApiKeyProvider {
    env_var: String,
}

impl EnvApiKeyProvider {
    /// Reads the key from `env_var`.
    pub fn new(env_var: impl Into<String>) -> Self {
        Self {
            env_var: env_var.into(),
        }
    }
}

impl ApiKeyProvider for EnvApiKeyProvider {
    fn api_key(&self) -> Option<String> {
        env::var(&self.env_var)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    }
}

/// Errors raised while talking to the LLM endpoint. Never contains request headers or API keys.
#[derive(Debug, Error)]
pub enum LlmError {
    /// Invalid client configuration.
    #[error("invalid LLM configuration: {0}")]
    InvalidConfig(String),
    /// The configured environment variable did not contain an API key.
    #[error("missing LLM API key in environment variable {0}")]
    MissingApiKey(String),
    /// Transport error with a stable, secret-free message.
    #[error("LLM request failed: {0}")]
    Transport(String),
    /// Endpoint returned a non-success HTTP status.
    #[error("LLM endpoint returned HTTP {0}")]
    HttpStatus(u16),
    /// A streamed chunk was not valid OpenAI-compatible JSON.
    #[error("invalid SSE payload: {0}")]
    InvalidSse(String),
    /// Cancellation was requested while the stream was open.
    #[error("LLM stream cancelled")]
    Cancelled,
    /// The endpoint finished without any assistant content or tool call.
    #[error("LLM response contained no assistant message")]
    EmptyResponse,
}

/// Chat roles accepted by OpenAI-compatible endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum ChatMessage {
    /// Frozen prefix instruction block.
    System {
        /// Instruction text.
        content: String,
    },
    /// User message (the dynamic task tail or a tool result follow-up).
    User {
        /// Message text.
        content: String,
    },
    /// Assistant message, optionally carrying tool calls.
    Assistant {
        /// Text reply, omitted when the message only contains tool calls.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<String>,
        /// Tool calls requested by the model.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
    },
    /// Result of one tool call, matched by `tool_call_id`.
    Tool {
        /// Id of the originating tool call.
        tool_call_id: String,
        /// Serialized tool result.
        content: String,
    },
}

/// A fully assembled tool call emitted incrementally over SSE.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Provider tool call id.
    pub id: String,
    /// Always `function` for OpenAI-compatible tools.
    #[serde(rename = "type")]
    pub kind: String,
    /// Function name (`search_tools` or `execute_code`).
    pub function: ToolFunction,
}

/// Function payload of a [`ToolCall`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolFunction {
    /// Function name.
    pub name: String,
    /// JSON-encoded arguments string.
    pub arguments: String,
}

/// Token usage extracted from the final SSE chunk.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmUsage {
    /// Input tokens, including cached tokens on providers that report them separately.
    pub input: u64,
    /// Tokens served from prompt cache.
    pub cache_read: u64,
    /// Tokens written into prompt cache.
    pub cache_write: u64,
    /// Generated output tokens.
    pub output: u64,
}

/// Final result of one streamed chat completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatCompletion {
    /// Concatenated assistant text.
    pub content: String,
    /// Tool calls assembled from deltas in arrival order.
    pub tool_calls: Vec<ToolCall>,
    /// Provider finish reason (`stop`, `tool_calls`, etc.).
    pub finish_reason: Option<String>,
    /// Usage reported by the endpoint.
    pub usage: LlmUsage,
}

impl ChatCompletion {
    /// Returns `true` when the model requested at least one tool call.
    pub fn wants_tool(&self) -> bool {
        !self.tool_calls.is_empty()
    }
}

/// Client that streams chat completions from an OpenAI-compatible endpoint.
#[derive(Debug, Clone)]
pub struct LlmClient {
    config: LlmClientConfig,
    keys: Arc<dyn ApiKeyProvider>,
    http: reqwest::Client,
}

impl LlmClient {
    /// Builds a client whose key comes from `config.api_key_env` at request time.
    pub fn new(config: LlmClientConfig) -> Result<Self, LlmError> {
        let keys = Arc::new(EnvApiKeyProvider::new(config.api_key_env.clone()));
        Self::with_api_key_provider(config, keys)
    }

    /// Builds a client with an explicit [`ApiKeyProvider`].
    pub fn with_api_key_provider(
        config: LlmClientConfig,
        keys: Arc<dyn ApiKeyProvider>,
    ) -> Result<Self, LlmError> {
        config.endpoint()?;
        let http = reqwest::Client::builder()
            .tls_backend_rustls()
            .build()
            .map_err(|err| LlmError::Transport(err.to_string()))?;
        Ok(Self { config, keys, http })
    }

    /// Returns the immutable client configuration.
    pub fn config(&self) -> &LlmClientConfig {
        &self.config
    }

    /// Streams one completion. Cancellation drops the HTTP stream immediately.
    pub async fn stream_chat(
        &self,
        messages: &[ChatMessage],
        tools: &[Value],
        cancel: &CancellationToken,
    ) -> Result<ChatCompletion, LlmError> {
        if cancel.is_cancelled() {
            return Err(LlmError::Cancelled);
        }
        let endpoint = self.config.endpoint()?;
        let api_key = match self.keys.api_key() {
            Some(key) => key,
            None if self.config.require_api_key => {
                return Err(LlmError::MissingApiKey(self.config.api_key_env.clone()));
            }
            None => String::new(),
        };

        let tools: Vec<Value> = tools
            .iter()
            .map(|tool| {
                let mut value = tool.clone();
                if let Some(object) = value.as_object_mut() {
                    object.insert("type".to_string(), Value::String("function".to_string()));
                }
                value
            })
            .collect();

        let body = ChatRequest {
            model: &self.config.model,
            messages,
            tools: &tools,
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
            max_tokens: self.config.max_tokens,
        };

        let mut request = self
            .http
            .post(endpoint)
            .header(CONTENT_TYPE, "application/json");
        if !api_key.is_empty() {
            request = request.header(AUTHORIZATION, header_value(&format!("Bearer {api_key}"))?);
        }
        let response = request
            .json(&body)
            .send()
            .await
            .map_err(|err| LlmError::Transport(err.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(LlmError::HttpStatus(status.as_u16()));
        }

        let mut stream = response.bytes_stream();
        let mut buffer: Vec<u8> = Vec::new();
        let mut state = StreamState::default();

        loop {
            let item = tokio::select! {
                _ = cancel.cancelled() => return Err(LlmError::Cancelled),
                item = stream.next() => item,
            };
            let Some(item) = item else {
                break;
            };
            let chunk = item.map_err(|err| LlmError::Transport(err.to_string()))?;
            buffer.extend_from_slice(&chunk);
            while let Some(position) = buffer.iter().position(|byte| *byte == b'\n') {
                let raw: Vec<u8> = buffer.drain(..=position).collect();
                let line = String::from_utf8_lossy(&raw[..raw.len() - 1])
                    .trim_end_matches('\r')
                    .to_string();
                if apply_sse_line(&line, &mut state)? {
                    return Ok(state.finish());
                }
            }
        }

        if !buffer.is_empty() {
            let line = String::from_utf8_lossy(&buffer)
                .trim_end_matches('\r')
                .to_string();
            if apply_sse_line(&line, &mut state)? {
                return Ok(state.finish());
            }
        }
        Ok(state.finish())
    }
}

fn header_value(raw: &str) -> Result<reqwest::header::HeaderValue, LlmError> {
    let value = reqwest::header::HeaderValue::from_str(raw).map_err(|_| {
        LlmError::InvalidConfig("API key contains invalid header bytes".to_string())
    })?;
    Ok(value)
}

#[derive(Debug, Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: &'a [ChatMessage],
    tools: &'a [Value],
    stream: bool,
    stream_options: StreamOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
}

#[derive(Debug, Serialize)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Debug, Default)]
struct ToolCallBuilder {
    id: String,
    kind: String,
    name: String,
    arguments: String,
}

/// Accumulates one streamed response without exposing provider-specific chunk types.
#[derive(Debug, Default)]
struct StreamState {
    content: String,
    tool_calls: BTreeMap<usize, ToolCallBuilder>,
    tool_order: Vec<usize>,
    finish_reason: Option<String>,
    usage: LlmUsage,
}

impl StreamState {
    fn apply_chunk(&mut self, chunk: StreamChunk) {
        if let Some(reason) = chunk
            .choices
            .iter()
            .filter_map(|choice| choice.finish_reason.as_deref())
            .next()
        {
            self.finish_reason = Some(reason.to_string());
        }
        for choice in chunk.choices {
            if let Some(content) = choice.delta.content {
                self.content.push_str(&content);
            }
            for delta in choice.delta.tool_calls.unwrap_or_default() {
                if !self.tool_order.contains(&delta.index) {
                    self.tool_order.push(delta.index);
                }
                let entry = self.tool_calls.entry(delta.index).or_default();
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
            self.usage.input = self.usage.input.max(usage.input().unwrap_or_default());
            self.usage.cache_read = self
                .usage
                .cache_read
                .max(usage.cache_read().unwrap_or_default());
            self.usage.cache_write = self
                .usage
                .cache_write
                .max(usage.cache_write().unwrap_or_default());
            self.usage.output = self.usage.output.max(usage.output().unwrap_or_default());
        }
    }

    fn finish(self) -> ChatCompletion {
        let tool_calls = self
            .tool_order
            .into_iter()
            .filter_map(|index| self.tool_calls.get(&index).map(|builder| (index, builder)))
            .map(|(index, builder)| ToolCall {
                id: if builder.id.is_empty() {
                    format!("call_{index}")
                } else {
                    builder.id.clone()
                },
                kind: if builder.kind.is_empty() {
                    "function".to_string()
                } else {
                    builder.kind.clone()
                },
                function: ToolFunction {
                    name: builder.name.clone(),
                    arguments: if builder.arguments.is_empty() {
                        "{}".to_string()
                    } else {
                        builder.arguments.clone()
                    },
                },
            })
            .collect();
        ChatCompletion {
            content: self.content,
            tool_calls,
            finish_reason: self.finish_reason,
            usage: self.usage,
        }
    }
}

/// Returns `true` when the `[DONE]` sentinel was reached.
fn apply_sse_line(line: &str, state: &mut StreamState) -> Result<bool, LlmError> {
    let line = line.trim();
    if line.is_empty() || line.starts_with(':') {
        return Ok(false);
    }
    let Some(payload) = line.strip_prefix("data:") else {
        return Ok(false);
    };
    let payload = payload.trim();
    if payload == "[DONE]" {
        return Ok(true);
    }
    let chunk: StreamChunk = serde_json::from_str(payload)
        .map_err(|err| LlmError::InvalidSse(format!("invalid SSE JSON: {err}")))?;
    state.apply_chunk(chunk);
    Ok(false)
}

#[derive(Debug, Deserialize)]
struct StreamChunk {
    #[serde(default)]
    choices: Vec<StreamChoice>,
    usage: Option<RawUsage>,
}

#[derive(Debug, Deserialize)]
struct StreamChoice {
    #[serde(default)]
    delta: StreamDelta,
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct StreamDelta {
    content: Option<String>,
    tool_calls: Option<Vec<ToolCallDelta>>,
}

#[derive(Debug, Deserialize)]
struct ToolCallDelta {
    index: usize,
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    function: Option<ToolFunctionDelta>,
}

#[derive(Debug, Deserialize)]
struct ToolFunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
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
}

#[derive(Debug, Deserialize)]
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

#[derive(Debug, Deserialize)]
struct CompletionTokenDetails {
    output: Option<u64>,
    output_tokens: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_endpoint_normalizes_trailing_slash_and_rejects_non_http_urls() {
        let config = LlmClientConfig::new("http://127.0.0.1:1234/v1/", "mock")
            .with_api_key_env("WORKBEE_TEST_LLM_KEY");
        assert_eq!(
            config.endpoint().expect("endpoint"),
            "http://127.0.0.1:1234/v1/chat/completions"
        );
        let bad = LlmClientConfig::new("ftp://example.test", "mock");
        assert!(matches!(bad.endpoint(), Err(LlmError::InvalidConfig(_))));
    }

    #[test]
    fn sse_lines_assemble_split_tool_calls_and_provider_usage_aliases() {
        let mut state = StreamState::default();
        let lines = [
            r#"data: {"choices":[{"index":0,"delta":{"content":"working"},"finish_reason":null}]}"#,
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"execute_","arguments":"{\"code\":"}}]},"finish_reason":null}]}"#,
            r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"code","arguments":"\"return 1;\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"input_tokens":100,"cache_read_input_tokens":80,"cache_creation_input_tokens":10,"output_tokens":12}}"#,
        ];
        for line in lines {
            assert!(!apply_sse_line(line, &mut state).expect("parse line"));
        }
        let completion = state.finish();
        assert_eq!(completion.content, "working");
        assert_eq!(completion.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(
            completion.usage,
            LlmUsage {
                input: 100,
                cache_read: 80,
                cache_write: 10,
                output: 12,
            }
        );
        assert_eq!(completion.tool_calls.len(), 1);
        let call = &completion.tool_calls[0];
        assert_eq!(call.id, "call_1");
        assert_eq!(call.function.name, "execute_code");
        assert_eq!(call.function.arguments, r#"{"code":"return 1;"}"#);
    }

    #[test]
    fn done_sentinel_stops_stream_processing() {
        let mut state = StreamState::default();
        assert!(apply_sse_line("data: [DONE]", &mut state).expect("done"));
    }

    #[test]
    fn sse_lines_accept_overlapping_usage_aliases_and_token_details() {
        let mut state = StreamState::default();
        let line = r#"data: {"choices":[],"usage":{"prompt_tokens":120,"input_tokens":100,"cache_read_input_tokens":80,"cacheRead":80,"cache_creation_input_tokens":10,"cacheWrite":10,"completion_tokens":15,"output_tokens":15}}"#;
        assert!(!apply_sse_line(line, &mut state).expect("parse overlapping aliases"));
        let completion = state.finish();
        assert_eq!(completion.usage.input, 100);
        assert_eq!(completion.usage.cache_read, 80);
        assert_eq!(completion.usage.cache_write, 10);
        assert_eq!(completion.usage.output, 15);

        let mut details_state = StreamState::default();
        let details_line = r#"data: {"choices":[],"usage":{"prompt_tokens":200,"completion_tokens":30,"prompt_tokens_details":{"cached_tokens":50,"cache_creation_tokens":25},"completion_tokens_details":{"output":30}}}"#;
        assert!(
            !apply_sse_line(details_line, &mut details_state).expect("parse snake_case details")
        );
        let details_completion = details_state.finish();
        assert_eq!(details_completion.usage.input, 200);
        assert_eq!(details_completion.usage.cache_read, 50);
        assert_eq!(details_completion.usage.cache_write, 25);
        assert_eq!(details_completion.usage.output, 30);
    }
}
