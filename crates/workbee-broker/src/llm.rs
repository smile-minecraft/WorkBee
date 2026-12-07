//! OpenAI-compatible streaming chat client used by the Agent Loop.
//!
//! Only `reqwest` features `rustls`, `stream`, and `json` are enabled, so the daemon has no
//! native-OpenSSL dependency and builds on macOS and Linux. The API key is read from its configured
//! source (environment variable, file, or command) for each request and is never logged or
//! included in an error message; only a command's output is cached, for five minutes.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use workbee_core::{ApiKeySource, ResolvedLlmEndpoint};

pub use workbee_core::{DEFAULT_LLM_MODEL, ENV_WORKBEE_LLM_API_KEY as WORKBEE_LLM_API_KEY_ENV};

/// Base URL used by [`LlmClientConfig::default`] (a local OpenAI-compatible endpoint).
pub const DEFAULT_LLM_BASE_URL: &str = "http://127.0.0.1:11434/v1";

/// Longest `Retry-After` honoured before the next attempt.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

/// Fail-closed client configuration. The key itself is never part of this struct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmClientConfig {
    /// OpenAI-compatible base URL, without the trailing `/chat/completions`.
    pub base_url: String,
    /// Model name sent in every request.
    pub model: String,
    /// Where the API key is read from on each request.
    pub api_key: ApiKeySource,
    /// Optional `max_tokens` ceiling sent to the endpoint.
    pub max_tokens: Option<u32>,
    /// Whether a missing API key is a hard error (never silently unauthenticated).
    pub require_api_key: bool,
    /// TCP/TLS connect timeout.
    pub connect_timeout: Duration,
    /// Longest silence tolerated before the response headers or between two chunks.
    pub stream_idle_timeout: Duration,
    /// Retries of a request that failed before any byte was streamed.
    pub max_retries: u32,
    /// Base delay of the exponential backoff.
    pub retry_backoff: Duration,
}

impl Default for LlmClientConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_LLM_BASE_URL.to_string(),
            model: DEFAULT_LLM_MODEL.to_string(),
            api_key: ApiKeySource::Env {
                name: WORKBEE_LLM_API_KEY_ENV.to_string(),
            },
            max_tokens: None,
            require_api_key: false,
            connect_timeout: Duration::from_secs(10),
            stream_idle_timeout: Duration::from_secs(120),
            max_retries: 2,
            retry_backoff: Duration::from_millis(500),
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

    /// Builds the client configuration for one endpoint resolved from `[llm]`.
    pub fn from_resolved(endpoint: &ResolvedLlmEndpoint) -> Self {
        Self {
            base_url: endpoint.base_url.clone(),
            model: endpoint.model.clone(),
            api_key: endpoint.api_key.clone(),
            max_tokens: endpoint.max_tokens,
            require_api_key: endpoint.require_api_key,
            connect_timeout: Duration::from_secs(endpoint.connect_timeout_secs.max(1)),
            stream_idle_timeout: Duration::from_secs(endpoint.stream_idle_timeout_secs.max(1)),
            max_retries: endpoint.max_retries,
            retry_backoff: Duration::from_millis(endpoint.retry_backoff_ms),
        }
    }

    /// Overrides the environment variable name used for the API key.
    pub fn with_api_key_env(mut self, name: impl Into<String>) -> Self {
        self.api_key = ApiKeySource::Env { name: name.into() };
        self
    }

    /// Sets the optional `max_tokens` request field.
    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }

    /// Requires an API key, failing closed when none can be read.
    pub fn requiring_api_key(mut self) -> Self {
        self.require_api_key = true;
        self
    }

    /// Overrides the retry policy.
    pub fn with_retries(mut self, max_retries: u32, backoff: Duration) -> Self {
        self.max_retries = max_retries;
        self.retry_backoff = backoff;
        self
    }

    /// Overrides the stream idle timeout.
    pub fn with_stream_idle_timeout(mut self, timeout: Duration) -> Self {
        self.stream_idle_timeout = timeout;
        self
    }

    fn base(&self) -> Result<&str, LlmError> {
        let base = self.base_url.trim().trim_end_matches('/');
        if !base.starts_with("http://") && !base.starts_with("https://") {
            return Err(LlmError::InvalidConfig(
                "baseUrl must start with http:// or https://".to_string(),
            ));
        }
        Ok(base)
    }

    fn endpoint(&self) -> Result<String, LlmError> {
        Ok(format!("{}/chat/completions", self.base()?))
    }

    fn models_endpoint(&self) -> Result<String, LlmError> {
        Ok(format!("{}/models", self.base()?))
    }

    fn backoff(&self, attempt: u32) -> Duration {
        self.retry_backoff
            .saturating_mul(1u32 << attempt.min(6))
            .min(MAX_RETRY_AFTER)
    }
}

/// Future returned by [`ApiKeyProvider::api_key`].
pub type ApiKeyFuture<'a> = Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>>;

/// Supplies the bearer token for one request.
///
/// Production code uses [`SourceApiKeyProvider`], which reads the key from its configured source
/// for every request and never stores it beyond a short command cache. Tests inject a fixed
/// provider so endpoints can assert the header without mutating process-wide state. The lookup is
/// asynchronous because a key command (a keychain prompt, a password manager) can take seconds and
/// must never pin a Tokio worker that other bees share.
pub trait ApiKeyProvider: std::fmt::Debug + Send + Sync {
    /// Returns the API key, or `None` for endpoints that do not authenticate.
    fn api_key(&self) -> ApiKeyFuture<'_>;
}

/// How long a key produced by `api_key_command` is reused before the command runs again.
const COMMAND_KEY_TTL: Duration = Duration::from_secs(300);

/// Longest an `api_key_command` may run before it is killed and the key counts as missing.
const COMMAND_KEY_TIMEOUT: Duration = Duration::from_secs(10);

/// Default [`ApiKeyProvider`]: reads an [`ApiKeySource`] on each call.
#[derive(Debug)]
pub struct SourceApiKeyProvider {
    source: ApiKeySource,
    /// Held across the command run, so concurrent bees on a cold cache wait for one command
    /// instead of each starting their own (and each raising its own keychain prompt).
    command_cache: tokio::sync::Mutex<Option<(Instant, String)>>,
    command_timeout: Duration,
}

impl SourceApiKeyProvider {
    /// Reads keys from `source`.
    pub fn new(source: ApiKeySource) -> Self {
        Self {
            source,
            command_cache: tokio::sync::Mutex::new(None),
            command_timeout: COMMAND_KEY_TIMEOUT,
        }
    }

    /// Reads keys from the environment variable `name`.
    pub fn env(name: impl Into<String>) -> Self {
        Self::new(ApiKeySource::Env { name: name.into() })
    }

    /// Replaces the `api_key_command` timeout (tests use a short one).
    pub fn with_command_timeout(mut self, timeout: Duration) -> Self {
        self.command_timeout = timeout;
        self
    }

    async fn read_file(path: &Path) -> Option<String> {
        let raw = tokio::fs::read_to_string(path).await.ok()?;
        first_line(&raw)
    }

    async fn run_command(&self, argv: &[String]) -> Option<String> {
        let mut cache = self.command_cache.lock().await;
        if let Some((at, key)) = cache.as_ref()
            && at.elapsed() < COMMAND_KEY_TTL
        {
            return Some(key.clone());
        }
        let (program, args) = argv.split_first()?;
        let child = tokio::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn();
        let child = match child {
            Ok(child) => child,
            Err(err) => {
                tracing::warn!(program = %program, error = %err, "api_key_command did not start");
                return None;
            }
        };
        let output =
            match tokio::time::timeout(self.command_timeout, child.wait_with_output()).await {
                Ok(Ok(output)) => output,
                Ok(Err(err)) => {
                    tracing::warn!(program = %program, error = %err, "api_key_command failed");
                    return None;
                }
                Err(_) => {
                    // Dropping the future kills the child (`kill_on_drop`).
                    tracing::warn!(
                        program = %program,
                        timeout = ?self.command_timeout,
                        "api_key_command timed out and was killed"
                    );
                    return None;
                }
            };
        if !output.status.success() {
            tracing::warn!(program = %program, status = %output.status, "api_key_command exited unsuccessfully");
            return None;
        }
        let key = first_line(&String::from_utf8_lossy(&output.stdout))?;
        *cache = Some((Instant::now(), key.clone()));
        Some(key)
    }
}

fn first_line(raw: &str) -> Option<String> {
    raw.lines()
        .next()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
}

impl ApiKeyProvider for SourceApiKeyProvider {
    fn api_key(&self) -> ApiKeyFuture<'_> {
        Box::pin(async move {
            match &self.source {
                ApiKeySource::Env { name } => std::env::var(name)
                    .ok()
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty()),
                ApiKeySource::File { path } => Self::read_file(path).await,
                ApiKeySource::Command { argv } => self.run_command(argv).await,
            }
        })
    }
}

/// Result of [`LlmClient::probe`]: whether the endpoint answered and knows the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeReport {
    /// Whether an API key was found for the configured source.
    pub key_found: bool,
    /// Model ids listed by `GET /models` (empty when the endpoint does not list models).
    pub models: Vec<String>,
    /// `Some(true/false)` when the list was available; `None` when it was not.
    pub model_listed: Option<bool>,
}

/// Errors raised while talking to the LLM endpoint. Never contains request headers or API keys.
#[derive(Debug, Error)]
pub enum LlmError {
    /// Invalid client configuration.
    #[error("invalid LLM configuration: {0}")]
    InvalidConfig(String),
    /// The configured key source did not produce an API key.
    #[error("missing LLM API key ({0})")]
    MissingApiKey(String),
    /// No byte arrived within the stream idle timeout.
    #[error("LLM endpoint was silent for {0:?}")]
    IdleTimeout(Duration),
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
    /// Concatenated reasoning/thinking text reported by providers that stream it.
    ///
    /// Empty for OpenAI-compatible endpoints that keep reasoning out of the stream.
    pub reasoning: String,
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

/// Tool-selection hint sent with a chat request.
///
/// Only the variant WorkBee needs is modelled: the summary turn keeps the frozen tool schema
/// (so the provider's prompt cache and the message history stay valid) but forbids calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoice {
    /// The model must answer in text; tool calls are not allowed.
    None,
}

/// Callback invoked whenever a byte of the response body arrived, so a caller can keep a
/// liveness watchdog fed without owning the HTTP stream.
pub type ActivityCallback<'a> = dyn Fn() + Send + Sync + 'a;

/// Client that streams chat completions from an OpenAI-compatible endpoint.
#[derive(Debug, Clone)]
pub struct LlmClient {
    config: LlmClientConfig,
    keys: Arc<dyn ApiKeyProvider>,
    http: reqwest::Client,
}

impl LlmClient {
    /// Builds a client whose key comes from `config.api_key` at request time.
    pub fn new(config: LlmClientConfig) -> Result<Self, LlmError> {
        let keys = Arc::new(SourceApiKeyProvider::new(config.api_key.clone()));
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
            .connect_timeout(config.connect_timeout)
            .build()
            .map_err(|err| LlmError::Transport(err.to_string()))?;
        Ok(Self { config, keys, http })
    }

    /// Returns the immutable client configuration.
    pub fn config(&self) -> &LlmClientConfig {
        &self.config
    }

    async fn bearer(&self) -> Result<Option<String>, LlmError> {
        match self.keys.api_key().await {
            Some(key) => Ok(Some(key)),
            None if self.config.require_api_key => {
                Err(LlmError::MissingApiKey(self.config.api_key.describe()))
            }
            None => Ok(None),
        }
    }

    /// Checks the endpoint without spending tokens: reads the key and lists `GET /models`.
    ///
    /// A non-success status is an error; an endpoint that answers but does not return an
    /// OpenAI-style list reports `model_listed: None`.
    pub async fn probe(&self) -> Result<ProbeReport, LlmError> {
        let key = self.keys.api_key().await;
        if key.is_none() && self.config.require_api_key {
            return Err(LlmError::MissingApiKey(self.config.api_key.describe()));
        }
        let mut request = self.http.get(self.config.models_endpoint()?);
        if let Some(key) = &key {
            request = request.header(AUTHORIZATION, header_value(&format!("Bearer {key}"))?);
        }
        let response = tokio::time::timeout(self.config.stream_idle_timeout, request.send())
            .await
            .map_err(|_| LlmError::IdleTimeout(self.config.stream_idle_timeout))?
            .map_err(|err| LlmError::Transport(transport_message(err)))?;
        let status = response.status();
        if !status.is_success() {
            return Err(LlmError::HttpStatus(status.as_u16()));
        }
        let body: Value = response.json().await.unwrap_or(Value::Null);
        let models: Option<Vec<String>> = body.get("data").and_then(Value::as_array).map(|data| {
            data.iter()
                .filter_map(|model| model.get("id").and_then(Value::as_str).map(str::to_string))
                .collect()
        });
        let model_listed = models
            .as_ref()
            .map(|list| list.iter().any(|id| id == &self.config.model));
        Ok(ProbeReport {
            key_found: key.is_some(),
            models: models.unwrap_or_default(),
            model_listed,
        })
    }

    /// Streams one completion. Cancellation drops the HTTP stream immediately.
    ///
    /// Transport errors, timeouts and HTTP 408/409/429/5xx are retried with exponential backoff
    /// (honouring `Retry-After`) as long as no byte of the body was consumed, so a retry never
    /// duplicates streamed output.
    pub async fn stream_chat(
        &self,
        messages: &[ChatMessage],
        tools: &[Value],
        cancel: &CancellationToken,
    ) -> Result<ChatCompletion, LlmError> {
        self.stream_chat_with(messages, tools, None, cancel, None)
            .await
    }

    /// Streams one completion with an explicit tool-selection hint and liveness callback.
    ///
    /// An empty `tools` slice is omitted from the request instead of being sent as `"tools": []`:
    /// several OpenAI-compatible gateways and Anthropic translation layers reject an empty array,
    /// and dropping the field without `tool_choice` is the portable way to ask for plain text.
    /// `on_activity` fires for every received body chunk.
    pub async fn stream_chat_with(
        &self,
        messages: &[ChatMessage],
        tools: &[Value],
        tool_choice: Option<ToolChoice>,
        cancel: &CancellationToken,
        on_activity: Option<&ActivityCallback<'_>>,
    ) -> Result<ChatCompletion, LlmError> {
        if cancel.is_cancelled() {
            return Err(LlmError::Cancelled);
        }
        let endpoint = self.config.endpoint()?;
        let api_key = self.bearer().await?;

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
            tool_choice,
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
            max_tokens: self.config.max_tokens,
        };

        let mut attempt = 0u32;
        let response = loop {
            let mut request = self
                .http
                .post(&endpoint)
                .header(CONTENT_TYPE, "application/json");
            if let Some(key) = &api_key {
                request = request.header(AUTHORIZATION, header_value(&format!("Bearer {key}"))?);
            }
            let sent = tokio::select! {
                _ = cancel.cancelled() => return Err(LlmError::Cancelled),
                sent = tokio::time::timeout(self.config.stream_idle_timeout, request.json(&body).send()) => sent,
            };
            let (error, retry_after) = match sent {
                Err(_) => (LlmError::IdleTimeout(self.config.stream_idle_timeout), None),
                Ok(Err(err)) => (LlmError::Transport(transport_message(err)), None),
                Ok(Ok(response)) if response.status().is_success() => break response,
                Ok(Ok(response)) => {
                    let status = response.status().as_u16();
                    let retry_after = response
                        .headers()
                        .get(RETRY_AFTER)
                        .and_then(|value| value.to_str().ok())
                        .and_then(|value| value.trim().parse::<u64>().ok())
                        .map(|secs| Duration::from_secs(secs).min(MAX_RETRY_AFTER));
                    if !is_retryable_status(status) {
                        return Err(LlmError::HttpStatus(status));
                    }
                    (LlmError::HttpStatus(status), retry_after)
                }
            };
            if attempt >= self.config.max_retries {
                return Err(error);
            }
            let delay = retry_after.unwrap_or_else(|| self.config.backoff(attempt));
            tracing::warn!(attempt = attempt + 1, ?delay, error = %error, "retrying LLM request");
            attempt += 1;
            tokio::select! {
                _ = cancel.cancelled() => return Err(LlmError::Cancelled),
                () = tokio::time::sleep(delay) => {}
            }
        };

        let mut stream = response.bytes_stream();
        let mut buffer: Vec<u8> = Vec::new();
        let mut state = StreamState::default();

        loop {
            let item = tokio::select! {
                _ = cancel.cancelled() => return Err(LlmError::Cancelled),
                item = tokio::time::timeout(self.config.stream_idle_timeout, stream.next()) => {
                    item.map_err(|_| LlmError::IdleTimeout(self.config.stream_idle_timeout))?
                }
            };
            let Some(item) = item else {
                break;
            };
            let chunk = item.map_err(|err| LlmError::Transport(transport_message(err)))?;
            if let Some(on_activity) = on_activity {
                on_activity();
            }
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

/// HTTP statuses worth another attempt: timeouts, conflicts, rate limits and server errors.
fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 409 | 429) || (500..=599).contains(&status)
}

/// Transport error text without the request URL, which may carry credentials in userinfo.
fn transport_message(err: reqwest::Error) -> String {
    err.without_url().to_string()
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
    /// Omitted entirely when empty: `"tools": []` is rejected by several gateways.
    #[serde(skip_serializing_if = "slice_is_empty")]
    tools: &'a [Value],
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<ToolChoice>,
    stream: bool,
    stream_options: StreamOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
}

/// Returns `true` when a slice has no elements, for `skip_serializing_if`.
fn slice_is_empty<T>(slice: &&[T]) -> bool {
    slice.is_empty()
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
    /// Provider reasoning stream (`reasoning_content` with `reasoning`/`thinking` aliases).
    reasoning: String,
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
            if let Some(reasoning) = choice.delta.reasoning_content {
                self.reasoning.push_str(&reasoning);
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
            reasoning: self.reasoning,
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
    /// Reasoning text under any of the provider spellings; never sent back to the endpoint.
    #[serde(default, alias = "reasoning", alias = "thinking")]
    reasoning_content: Option<String>,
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
            config.models_endpoint().expect("models"),
            "http://127.0.0.1:1234/v1/models"
        );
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

    /// Minimal HTTP/1.1 server answering each connection with the next canned response.
    async fn scripted_server(
        responses: Vec<String>,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        tokio::spawn(async move {
            for response in responses {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = vec![0u8; 64 * 1024];
                let mut seen = Vec::new();
                loop {
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    seen.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&seen);
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length = text[..end]
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if seen.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                if response == "HANG" {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    continue;
                }
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (format!("http://{addr}/v1"), hits)
    }

    fn sse_ok(text: &str) -> String {
        let body = format!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{text}\"}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
        );
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn status_only(code: u16, extra: &str) -> String {
        format!("HTTP/1.1 {code} X\r\ncontent-length: 0\r\nconnection: close\r\n{extra}\r\n")
    }

    #[derive(Debug)]
    struct NoKey;
    impl ApiKeyProvider for NoKey {
        fn api_key(&self) -> ApiKeyFuture<'_> {
            Box::pin(async { None })
        }
    }

    fn client(base: &str, retries: u32) -> LlmClient {
        let config = LlmClientConfig::new(base, "mock")
            .with_retries(retries, Duration::from_millis(10))
            .with_stream_idle_timeout(Duration::from_millis(300));
        LlmClient::with_api_key_provider(config, Arc::new(NoKey)).expect("client")
    }

    fn user() -> Vec<ChatMessage> {
        vec![ChatMessage::User {
            content: "hi".to_string(),
        }]
    }

    #[tokio::test]
    async fn rate_limits_and_server_errors_are_retried_until_success() {
        let (base, hits) = scripted_server(vec![
            status_only(429, "retry-after: 0\r\n"),
            status_only(503, ""),
            sse_ok("done"),
        ])
        .await;
        let completion = client(&base, 2)
            .stream_chat(&user(), &[], &CancellationToken::new())
            .await
            .expect("third attempt succeeds");
        assert_eq!(completion.content, "done");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn client_errors_fail_fast_and_retries_are_bounded() {
        let (base, hits) = scripted_server(vec![status_only(401, "")]).await;
        let err = client(&base, 3)
            .stream_chat(&user(), &[], &CancellationToken::new())
            .await
            .expect_err("401 is not retried");
        assert!(matches!(err, LlmError::HttpStatus(401)), "{err:?}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        let (base, hits) = scripted_server(vec![status_only(500, ""), status_only(500, "")]).await;
        let err = client(&base, 1)
            .stream_chat(&user(), &[], &CancellationToken::new())
            .await
            .expect_err("retries exhausted");
        assert!(matches!(err, LlmError::HttpStatus(500)), "{err:?}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_silent_endpoint_hits_the_idle_timeout() {
        let (base, _hits) = scripted_server(vec!["HANG".to_string()]).await;
        let started = Instant::now();
        let err = client(&base, 0)
            .stream_chat(&user(), &[], &CancellationToken::new())
            .await
            .expect_err("silent endpoint");
        assert!(matches!(err, LlmError::IdleTimeout(_)), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn key_sources_read_files_and_commands_without_storing_them_in_config() {
        let tmp = tempfile::tempdir().expect("tmp");
        let file = tmp.path().join("key");
        std::fs::write(&file, "sk-file\nignored\n").expect("write");
        let from_file = SourceApiKeyProvider::new(ApiKeySource::File { path: file });
        assert_eq!(from_file.api_key().await.as_deref(), Some("sk-file"));

        let from_command = SourceApiKeyProvider::new(ApiKeySource::Command {
            argv: vec!["/bin/echo".to_string(), "sk-command".to_string()],
        });
        assert_eq!(from_command.api_key().await.as_deref(), Some("sk-command"));

        let missing = SourceApiKeyProvider::new(ApiKeySource::File {
            path: tmp.path().join("absent"),
        });
        assert_eq!(missing.api_key().await, None);
        assert_eq!(
            ApiKeySource::Command {
                argv: vec!["security".to_string(), "secret".to_string()]
            }
            .describe(),
            "command:security"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_hung_key_command_is_killed_without_blocking_the_runtime() {
        let provider = SourceApiKeyProvider::new(ApiKeySource::Command {
            argv: vec!["/bin/sleep".to_string(), "30".to_string()],
        })
        .with_command_timeout(Duration::from_millis(200));
        // On a single-threaded runtime a blocking lookup would starve this ticker.
        let ticks = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let ticker = {
            let ticks = Arc::clone(&ticks);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    ticks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            })
        };
        let started = Instant::now();
        assert_eq!(provider.api_key().await, None);
        ticker.abort();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(ticks.load(std::sync::atomic::Ordering::Relaxed) >= 3);
    }

    #[tokio::test]
    async fn concurrent_lookups_on_a_cold_cache_run_the_key_command_once() {
        let tmp = tempfile::tempdir().expect("tmp");
        let runs = tmp.path().join("runs");
        let script = format!("echo run >> '{}'; sleep 0.2; echo sk-once", runs.display());
        let provider = Arc::new(SourceApiKeyProvider::new(ApiKeySource::Command {
            argv: vec!["/bin/sh".to_string(), "-c".to_string(), script],
        }));
        let lookups = (0..8).map(|_| {
            let provider = Arc::clone(&provider);
            tokio::spawn(async move { provider.api_key().await })
        });
        for lookup in lookups.collect::<Vec<_>>() {
            assert_eq!(lookup.await.expect("join").as_deref(), Some("sk-once"));
        }
        let count = std::fs::read_to_string(&runs)
            .expect("runs")
            .lines()
            .count();
        assert_eq!(count, 1, "the command ran {count} times");
    }
}
