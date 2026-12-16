//! Streaming LLM transports used by the Agent Loop.
//!
//! Four wire protocols are supported and selected per endpoint by
//! [`LlmProtocol`](workbee_core::llm_config::LlmProtocol): OpenAI Chat Completions, the OpenAI
//! Responses API, the Anthropic Messages API, and the Google Gemini API. Each protocol module owns
//! its request body shape, authentication header, and streaming event format; this module owns the
//! parts every protocol shares — key lookup, retries, idle timeouts, cancellation, and the SSE
//! framing — plus the provider-neutral message and completion types the Agent Loop works with.
//!
//! Only `reqwest` features `rustls`, `stream`, and `json` are enabled, so the daemon has no
//! native-OpenSSL dependency and builds on macOS and Linux. The API key is read from its configured
//! source (environment variable, file, or command) for each request and is never logged or
//! included in an error message; only a command's output is cached, for five minutes.

pub mod aimd;
pub mod anthropic_messages;
pub mod google_gemini;
pub mod openai_chat;
pub mod openai_responses;

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use futures::StreamExt;
use reqwest::header::{CONTENT_TYPE, RETRY_AFTER};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use workbee_core::{ApiKeySource, ResolvedLlmEndpoint};

pub use workbee_core::llm_config::{CacheControlMode, LlmProtocol, PromptCacheKeyMode};
pub use workbee_core::{DEFAULT_LLM_MODEL, ENV_WORKBEE_LLM_API_KEY as WORKBEE_LLM_API_KEY_ENV};

/// Base URL used by [`LlmClientConfig::default`] (a local OpenAI-compatible endpoint).
pub const DEFAULT_LLM_BASE_URL: &str = "http://127.0.0.1:11434/v1";

/// User-Agent sent by the shared client so gateway plugins can recognise WorkBee.
const USER_AGENT: &str = concat!("workbee/", env!("CARGO_PKG_VERSION"));

/// Magpie groups model requests through this header. It is attached per request, never to the
/// shared client, because one broker serves many bees at once.
const MAGPIE_SESSION_HEADER: &str = "x-magpie-session";

/// Longest `Retry-After` honoured before the next attempt.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

/// Fail-closed client configuration. The key itself is never part of this struct.
#[derive(Debug, Clone, PartialEq)]
pub struct LlmClientConfig {
    /// Wire protocol this endpoint speaks.
    pub protocol: LlmProtocol,
    /// Base URL without the protocol-specific path.
    pub base_url: String,
    /// Model name sent in every request.
    pub model: String,
    /// Where the API key is read from on each request.
    pub api_key: ApiKeySource,
    /// Optional output-token ceiling sent to the endpoint.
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
    /// `reasoning_effort` for OpenAI Chat and `reasoning.effort` for Responses.
    pub reasoning_effort: Option<String>,
    /// Extended-thinking budget for Anthropic Messages and Google Gemini.
    pub thinking_budget_tokens: Option<u32>,
    /// `anthropic-version` header value.
    pub anthropic_version: String,
    /// `anthropic-beta` header value.
    pub anthropic_beta: Option<String>,
    /// Stable `prompt_cache_key` routing hint for OpenAI-style endpoints.
    pub prompt_cache_key: Option<String>,
    /// `prompt_cache_retention` (`in_memory` or `24h`) for OpenAI-style endpoints.
    pub prompt_cache_retention: Option<String>,
    /// Whether [`Self::prompt_cache_key`] is derived from the frozen prefix when it is unset.
    pub prompt_cache_key_mode: PromptCacheKeyMode,
    /// Which explicit prompt-cache breakpoints the transport attaches.
    pub cache_control_mode: CacheControlMode,
    /// Resolved price of this endpoint, used to account the cost of every turn in real time.
    pub pricing: Option<workbee_core::llm_config::LlmPricing>,
}

impl Default for LlmClientConfig {
    fn default() -> Self {
        Self {
            protocol: LlmProtocol::default(),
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
            reasoning_effort: None,
            thinking_budget_tokens: None,
            anthropic_version: workbee_core::llm_config::DEFAULT_ANTHROPIC_VERSION.to_string(),
            anthropic_beta: None,
            prompt_cache_key: None,
            prompt_cache_retention: None,
            prompt_cache_key_mode: PromptCacheKeyMode::default(),
            cache_control_mode: CacheControlMode::default(),
            pricing: None,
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
            protocol: endpoint.protocol,
            base_url: endpoint.base_url.clone(),
            model: endpoint.model.clone(),
            api_key: endpoint.api_key.clone(),
            max_tokens: endpoint.max_tokens,
            require_api_key: endpoint.require_api_key,
            connect_timeout: Duration::from_secs(endpoint.connect_timeout_secs.max(1)),
            stream_idle_timeout: Duration::from_secs(endpoint.stream_idle_timeout_secs.max(1)),
            max_retries: endpoint.max_retries,
            retry_backoff: Duration::from_millis(endpoint.retry_backoff_ms),
            reasoning_effort: endpoint.reasoning_effort.clone(),
            thinking_budget_tokens: endpoint.thinking_budget_tokens,
            anthropic_version: endpoint.anthropic_version.clone(),
            anthropic_beta: endpoint.anthropic_beta.clone(),
            prompt_cache_key: endpoint.prompt_cache_key.clone(),
            prompt_cache_retention: endpoint.prompt_cache_retention.clone(),
            prompt_cache_key_mode: endpoint.prompt_cache_key_mode,
            cache_control_mode: endpoint.cache_control_mode,
            pricing: endpoint.pricing,
        }
    }

    /// Overrides the environment variable name used for the API key.
    pub fn with_api_key_env(mut self, name: impl Into<String>) -> Self {
        self.api_key = ApiKeySource::Env { name: name.into() };
        self
    }

    /// Selects the wire protocol this endpoint speaks.
    pub fn with_protocol(mut self, protocol: LlmProtocol) -> Self {
        self.protocol = protocol;
        self
    }

    /// Sets the optional output-token ceiling request field.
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

    /// Base URL without a trailing slash, validated to be HTTP(S).
    fn base(&self) -> Result<&str, LlmError> {
        let base = self.base_url.trim().trim_end_matches('/');
        if !base.starts_with("http://") && !base.starts_with("https://") {
            return Err(LlmError::InvalidConfig(
                "baseUrl must start with http:// or https://".to_string(),
            ));
        }
        Ok(base)
    }

    /// Absolute URL of the streaming completion request for the selected protocol.
    pub fn endpoint(&self) -> Result<String, LlmError> {
        let base = self.base()?;
        match self.protocol {
            LlmProtocol::OpenAiChat => Ok(format!("{base}{}", openai_chat::ENDPOINT_SUFFIX)),
            LlmProtocol::OpenAiResponses => {
                Ok(format!("{base}{}", openai_responses::ENDPOINT_SUFFIX))
            }
            LlmProtocol::AnthropicMessages => {
                Ok(format!("{}{}", versioned_base(base, "/v1"), "/messages"))
            }
            LlmProtocol::GoogleGemini => {
                let model = self.model.trim().trim_start_matches("models/");
                Ok(format!(
                    "{base}/models/{model}:streamGenerateContent?{}",
                    google_gemini::STREAM_QUERY
                ))
            }
        }
    }

    /// Absolute URL of the model-listing request used by `probe` and `workbee doctor`.
    pub fn models_endpoint(&self) -> Result<String, LlmError> {
        let base = self.base()?;
        Ok(match self.protocol {
            LlmProtocol::AnthropicMessages => {
                format!("{}{}", versioned_base(base, "/v1"), "/models")
            }
            LlmProtocol::OpenAiChat | LlmProtocol::OpenAiResponses | LlmProtocol::GoogleGemini => {
                format!("{base}/models")
            }
        })
    }

    /// Authentication headers this protocol requires, without the key when there is none.
    fn auth_headers(&self, key: Option<&str>) -> Vec<(String, String)> {
        let pair = |name: &str, value: String| (name.to_string(), value);
        match self.protocol {
            LlmProtocol::OpenAiChat | LlmProtocol::OpenAiResponses => key
                .map(|key| vec![pair("authorization", format!("Bearer {key}"))])
                .unwrap_or_default(),
            LlmProtocol::AnthropicMessages => {
                let mut headers = vec![pair("anthropic-version", self.anthropic_version.clone())];
                if let Some(beta) = &self.anthropic_beta {
                    headers.push(pair("anthropic-beta", beta.clone()));
                }
                if let Some(key) = key {
                    headers.push(pair("x-api-key", key.to_string()));
                }
                headers
            }
            LlmProtocol::GoogleGemini => key
                .map(|key| vec![pair("x-goog-api-key", key.to_string())])
                .unwrap_or_default(),
        }
    }

    fn backoff(&self, attempt: u32) -> Duration {
        self.retry_backoff
            .saturating_mul(1u32 << attempt.min(6))
            .min(MAX_RETRY_AFTER)
    }

    fn prepare(
        &self,
        messages: &[ChatMessage],
        tools: &[Value],
        tool_choice: Option<ToolChoice>,
        api_key: Option<&str>,
        options: RequestOptions,
    ) -> Result<PreparedRequest, LlmError> {
        let mut prepared = match self.protocol {
            LlmProtocol::OpenAiChat => {
                openai_chat::prepare(self, messages, tools, tool_choice, options)?
            }
            LlmProtocol::OpenAiResponses => {
                openai_responses::prepare(self, messages, tools, tool_choice)?
            }
            LlmProtocol::AnthropicMessages => {
                anthropic_messages::prepare(self, messages, tools, tool_choice, options)?
            }
            LlmProtocol::GoogleGemini => {
                google_gemini::prepare(self, messages, tools, tool_choice)?
            }
        };
        prepared.headers.push((
            CONTENT_TYPE.as_str().to_string(),
            "application/json".to_string(),
        ));
        prepared.headers.extend(self.auth_headers(api_key));
        Ok(prepared)
    }

    fn apply_event(&self, payload: &str, state: &mut Assembler) -> Result<EventOutcome, LlmError> {
        match self.protocol {
            LlmProtocol::OpenAiChat => openai_chat::apply_event(payload, state),
            LlmProtocol::OpenAiResponses => openai_responses::apply_event(payload, state),
            LlmProtocol::AnthropicMessages => anthropic_messages::apply_event(payload, state),
            LlmProtocol::GoogleGemini => google_gemini::apply_event(payload, state),
        }
    }

    fn parse_models(&self, body: &Value) -> Option<Vec<String>> {
        match self.protocol {
            LlmProtocol::OpenAiChat => openai_chat::parse_models(body),
            LlmProtocol::OpenAiResponses => openai_responses::parse_models(body),
            LlmProtocol::AnthropicMessages => anthropic_messages::parse_models(body),
            LlmProtocol::GoogleGemini => google_gemini::parse_models(body),
        }
    }
}

/// Prefixes `base` with `version` unless it already ends with that segment.
///
/// Anthropic endpoints are documented both as `https://api.anthropic.com` and as
/// `https://api.anthropic.com/v1`, so a configured `/v1` is not duplicated.
fn versioned_base(base: &str, version: &str) -> String {
    if base.ends_with(version) {
        base.to_string()
    } else {
        format!("{base}{version}")
    }
}

/// One outbound request built by a protocol module.
#[derive(Debug)]
pub(crate) struct PreparedRequest {
    /// Absolute URL to `POST`.
    pub url: String,
    /// Headers to send, in order; names are lowercase.
    pub headers: Vec<(String, String)>,
    /// JSON request body.
    pub body: Value,
}

/// What one streamed event did to the response under assembly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EventOutcome {
    /// More events follow.
    Continue,
    /// The provider signalled the end of the response.
    Done,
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

/// A token read from `[llm] api_key`, trimmed like every other source.
fn stored_key(key: &workbee_core::PlaintextApiKey) -> Option<String> {
    let trimmed = key.as_str().trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Picks the exported key when the variable holds one, and otherwise the stored key.
///
/// Split out from the provider so the precedence is testable without mutating the process
/// environment, which an edition-2024 test cannot do safely.
fn pick_key(exported: Option<&str>, stored: &workbee_core::PlaintextApiKey) -> Option<String> {
    exported
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| stored_key(stored))
}

impl SourceApiKeyProvider {
    /// Reads the exported variable if it holds a key, and otherwise the stored one.
    fn read_env_then_stored(env: &str, key: &workbee_core::PlaintextApiKey) -> Option<String> {
        pick_key(std::env::var(env).ok().as_deref(), key)
    }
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
                ApiKeySource::EnvThenStored { env, key } => Self::read_env_then_stored(env, key),
            }
        })
    }
}

/// Result of [`LlmClient::probe`]: whether the endpoint answered and knows the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeReport {
    /// Protocol the probe spoke, so a doctor report says what was actually tested.
    pub protocol: LlmProtocol,
    /// Whether an API key was found for the configured source.
    pub key_found: bool,
    /// Model ids listed by the protocol's model endpoint (empty when it does not list models).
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
    /// A streamed chunk was not valid JSON for the negotiated protocol.
    #[error("invalid SSE payload: {0}")]
    InvalidSse(String),
    /// The provider reported an error inside an otherwise successful stream.
    #[error("LLM provider error: {0}")]
    Provider(String),
    /// Cancellation was requested while the stream was open.
    #[error("LLM stream cancelled")]
    Cancelled,
    /// The endpoint finished without any assistant content or tool call.
    #[error("LLM response contained no assistant message")]
    EmptyResponse,
}

/// One decoded inline image attached to the first user turn.
///
/// Bytes are kept in memory only inside the session that will send them. Every transport encodes
/// them at request time; no protocol module ever logs or persists the encoded value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePart {
    /// Accepted MIME type, e.g. `image/png`.
    pub mime: String,
    /// Raw decoded bytes.
    pub bytes: Vec<u8>,
    /// Lowercase SHA-256 hex digest, used only for safe summaries.
    pub sha256: String,
}

impl ImagePart {
    /// Base64 payload used by every provider's inline image block.
    pub fn base64(&self) -> String {
        BASE64_STANDARD.encode(&self.bytes)
    }

    /// RFC 2397 data URL used by the OpenAI-compatible transports.
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime, self.base64())
    }

    /// Returns the summary string written to transcripts, telemetry, and compacted history.
    pub fn summary(&self) -> String {
        workbee_core::image_summary(&self.mime, self.bytes.len(), &self.sha256)
    }
}

/// Chat roles accepted by every supported protocol.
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
        /// Inline images attached to this user turn. Skipped in serde so pure-text messages
        /// serialize byte-for-byte as before and prompt caches stay valid.
        #[serde(skip)]
        images: Vec<ImagePart>,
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

impl ChatMessage {
    /// Returns the text safe to write to transcripts and telemetry.
    ///
    /// Image bytes are replaced by their summary so no encoded payload can leak into a log.
    pub fn safe_text(&self) -> String {
        match self {
            Self::System { content } | Self::Tool { content, .. } => content.clone(),
            Self::User { content, images } => {
                let mut text = content.clone();
                for image in images {
                    text.push('\n');
                    text.push_str(&image.summary());
                }
                text
            }
            Self::Assistant { content, .. } => content.clone().unwrap_or_default(),
        }
    }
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

/// Token usage extracted from the final chunk of a stream.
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

impl LlmUsage {
    /// Keeps the highest value per field, so a protocol may report usage incrementally.
    pub(crate) fn merge(&mut self, other: Self) {
        self.input = self.input.max(other.input);
        self.cache_read = self.cache_read.max(other.cache_read);
        self.cache_write = self.cache_write.max(other.cache_write);
        self.output = self.output.max(other.output);
    }
}

/// Final result of one streamed turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatCompletion {
    /// Concatenated assistant text.
    pub content: String,
    /// Concatenated reasoning/thinking text reported by providers that stream it.
    ///
    /// Empty for endpoints that keep reasoning out of the stream.
    pub reasoning: String,
    /// Tool calls assembled from deltas in arrival order.
    pub tool_calls: Vec<ToolCall>,
    /// Provider finish reason, normalised to the OpenAI spellings (`stop`, `tool_calls`, ...).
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

/// Tool-selection hint sent with a request.
///
/// Only the variant WorkBee needs is modelled: the summary turn keeps the frozen tool schema
/// (so the provider's prompt cache and the message history stay valid) but forbids calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoice {
    /// The model must answer in text; tool calls are not allowed.
    None,
}

/// Optional hints a caller attaches to one request.
///
/// These never touch the frozen prompt prefix: they only tell the transports which message
/// closes a prefix that is already stable, so a transport that places `cache_control`
/// breakpoints can mark it without exceeding the provider's limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestOptions {
    /// Index into `messages` of the message that closes a stable prefix rebuilt by a
    /// compaction (the `[CONTEXT_HANDOFF]` turn). `None` for every request that has no
    /// rebuilt prefix to protect.
    pub stable_anchor: Option<usize>,
}

/// Most `cache_control` breakpoints Anthropic accepts in one request.
pub(crate) const MAX_CACHE_BREAKPOINTS: usize = 4;

/// Placement budget for `cache_control` breakpoints.
///
/// Each transport spends the budget on its frozen prefix first (the system block and the last
/// tool definition) and then places the rolling and anchor breakpoints while it lasts, so one
/// request can never exceed [`MAX_CACHE_BREAKPOINTS`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct BreakpointBudget {
    /// Breakpoints still available.
    left: usize,
}

impl BreakpointBudget {
    /// A budget whose `spent` breakpoints were already used by the frozen prefix.
    pub(crate) fn with_spent(spent: usize) -> Self {
        Self {
            left: MAX_CACHE_BREAKPOINTS.saturating_sub(spent),
        }
    }

    /// Takes one breakpoint, returning `false` once the limit is reached.
    pub(crate) fn take(&mut self) -> bool {
        match self.left.checked_sub(1) {
            Some(left) => {
                self.left = left;
                true
            }
            None => false,
        }
    }
}

/// Callback invoked whenever a byte of the response body arrived, so a caller can keep a
/// liveness watchdog fed without owning the HTTP stream.
pub type ActivityCallback<'a> = dyn Fn() + Send + Sync + 'a;

/// One tool call under assembly, keyed by the provider's own index.
#[derive(Debug, Default)]
pub(crate) struct ToolCallBuilder {
    pub(crate) id: String,
    pub(crate) kind: String,
    pub(crate) name: String,
    pub(crate) arguments: String,
}

/// Accumulates one streamed response without exposing provider-specific event shapes.
#[derive(Debug, Default)]
pub(crate) struct Assembler {
    content: String,
    reasoning: String,
    tool_calls: BTreeMap<usize, ToolCallBuilder>,
    tool_order: Vec<usize>,
    finish_reason: Option<String>,
    usage: LlmUsage,
}

impl Assembler {
    pub(crate) fn push_text(&mut self, text: &str) {
        self.content.push_str(text);
    }

    pub(crate) fn push_reasoning(&mut self, text: &str) {
        self.reasoning.push_str(text);
    }

    /// Returns the builder for `index`, remembering the arrival order of new calls.
    pub(crate) fn tool_call(&mut self, index: usize) -> &mut ToolCallBuilder {
        if !self.tool_order.contains(&index) {
            self.tool_order.push(index);
        }
        self.tool_calls.entry(index).or_default()
    }

    /// Index to use when the protocol numbers calls implicitly (Gemini).
    pub(crate) fn next_tool_index(&mut self) -> usize {
        self.tool_calls
            .keys()
            .next_back()
            .map_or(0, |last| last + 1)
    }

    pub(crate) fn set_finish_reason(&mut self, reason: impl Into<String>) {
        self.finish_reason = Some(reason.into());
    }

    pub(crate) fn merge_usage(&mut self, usage: LlmUsage) {
        self.usage.merge(usage);
    }

    pub(crate) fn finish(self) -> ChatCompletion {
        let Self {
            content,
            reasoning,
            tool_calls,
            tool_order,
            finish_reason,
            usage,
        } = self;
        let tool_calls = tool_order
            .into_iter()
            .filter_map(|index| tool_calls.get(&index).map(|builder| (index, builder)))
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
            content,
            reasoning,
            tool_calls,
            finish_reason,
            usage,
        }
    }
}

/// Normalises a provider stop reason onto the OpenAI spellings the loop logs and records.
pub(crate) fn normalize_stop_reason(raw: &str) -> String {
    match raw {
        "end_turn" | "stop_sequence" | "STOP" | "stop" => "stop".to_string(),
        "tool_use" | "tool_calls" | "function_call" => "tool_calls".to_string(),
        "max_tokens" | "MAX_TOKENS" | "length" => "length".to_string(),
        "refusal" | "SAFETY" | "content_filter" | "content_filtered" => {
            "content_filter".to_string()
        }
        other => other.to_ascii_lowercase(),
    }
}

/// Extracts the `data:` payload of one SSE line, if it carries one.
pub(crate) fn sse_payload(line: &str) -> Option<&str> {
    let line = line.trim();
    if line.is_empty() || line.starts_with(':') {
        return None;
    }
    line.strip_prefix("data:").map(str::trim)
}

/// Rejects non-JSON event payloads with a message that names the protocol.
pub(crate) fn parse_event(payload: &str, protocol: &str) -> Result<Value, LlmError> {
    serde_json::from_str(payload)
        .map_err(|err| LlmError::InvalidSse(format!("invalid {protocol} SSE JSON: {err}")))
}

/// Returns `true` when a slice has no elements, for `skip_serializing_if`.
pub(crate) fn slice_is_empty<T>(slice: &&[T]) -> bool {
    slice.is_empty()
}

/// Builds a pooled HTTP client that every session of one broker process can share.
///
/// A `reqwest::Client` is a handle over one connection pool, so cloning it is cheap and every
/// clone reuses the same keep-alive connections. Building one client per session (or per turn)
/// would discard the pool each time and pay a fresh TCP/TLS handshake for the next request.
///
/// TCP keepalive keeps idle pooled connections alive through NAT timeouts, and the pool idle
/// timeout reaps them before a peer does.
pub(crate) fn pooled_http_client(connect_timeout: Duration) -> Result<reqwest::Client, LlmError> {
    reqwest::Client::builder()
        .tls_backend_rustls()
        .user_agent(USER_AGENT)
        .connect_timeout(connect_timeout)
        .tcp_keepalive(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(8)
        .build()
        .map_err(|err| LlmError::Transport(err.to_string()))
}

/// Outcome of one HTTP attempt, reported to [`AttemptIo::record`].
///
/// A future adaptive-concurrency layer keys its window per endpoint bucket and can
/// shrink it when a rate-limited attempt is reported, without owning the retry loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// The endpoint accepted the request; its body is streamed.
    Success,
    /// The attempt failed with a retryable status or transport error; a retry follows.
    Retryable {
        /// HTTP status of the failed attempt, when it produced one.
        status: Option<u16>,
        /// `Retry-After` the endpoint asked for, already capped.
        retry_after: Option<Duration>,
    },
    /// The attempt failed and the request ends with that error.
    Failed {
        /// HTTP status of the failed attempt, when it produced one.
        status: Option<u16>,
        /// `Retry-After` the endpoint asked for, already capped.
        retry_after: Option<Duration>,
    },
}

/// One I/O slot held for the duration of a single HTTP attempt.
///
/// Dropping it releases the slot. The retry loop drops it before waiting for the
/// next attempt, so a rate-limited endpoint never sleeps while holding concurrency.
pub struct AttemptSlot {
    _guard: Box<dyn Send + Sync>,
}

impl AttemptSlot {
    /// Wraps an owning RAII guard; the slot is released when the guard drops.
    pub fn new(guard: impl Send + Sync + 'static) -> Self {
        Self {
            _guard: Box::new(guard),
        }
    }

    /// A slot that holds no resource, for endpoints without a concurrency limit.
    pub fn unbounded() -> Self {
        Self {
            _guard: Box::new(()),
        }
    }
}

impl fmt::Debug for AttemptSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttemptSlot").finish_non_exhaustive()
    }
}

/// Future returned by [`AttemptIo::acquire`].
pub type AttemptIoFuture<'a> =
    Pin<Box<dyn Future<Output = Result<AttemptSlot, LlmError>> + Send + 'a>>;

/// Supplies one I/O slot per HTTP attempt of a streamed request.
///
/// The retry loop calls [`AttemptIo::acquire`] immediately before every attempt and
/// drops the returned [`AttemptSlot`] before sleeping, so retry waits never hold
/// concurrency. [`AttemptIo::record`] reports each attempt's outcome, keyed by the
/// endpoint bucket it belongs to, so an adaptive limiter can adjust its window without
/// owning the retry loop.
pub trait AttemptIo: fmt::Debug + Send + Sync {
    /// Acquires one slot for an attempt against `key`, giving up when `cancel` fires first.
    fn acquire<'a>(
        &'a self,
        key: &'a aimd::AttemptKey,
        cancel: &'a CancellationToken,
    ) -> AttemptIoFuture<'a>;

    /// Reports the outcome of one finished attempt. The default ignores it.
    fn record(&self, _key: &aimd::AttemptKey, _outcome: AttemptOutcome) {}

    /// Whether this limiter paces rate-limited retries itself (shared cooldown) instead of
    /// leaving them to the per-request exponential backoff.
    fn paces_rate_limits(&self) -> bool {
        false
    }
}

/// [`AttemptIo`] that applies no limit; the default for clients outside the broker.
#[derive(Debug, Default)]
pub struct UnboundedAttemptIo;

impl AttemptIo for UnboundedAttemptIo {
    fn acquire<'a>(
        &'a self,
        _key: &'a aimd::AttemptKey,
        _cancel: &'a CancellationToken,
    ) -> AttemptIoFuture<'a> {
        Box::pin(async { Ok(AttemptSlot::unbounded()) })
    }
}

/// Client that streams completions from one endpoint.
#[derive(Debug, Clone)]
pub struct LlmClient {
    config: LlmClientConfig,
    keys: Arc<dyn ApiKeyProvider>,
    http: reqwest::Client,
    /// I/O slot taken per HTTP attempt; the broker plugs its scheduler in here.
    io: Arc<dyn AttemptIo>,
    /// Bee session whose completion requests carry the Magpie session header.
    session_id: Option<String>,
}

impl LlmClient {
    /// Builds a client whose key comes from `config.api_key` at request time.
    pub fn new(config: LlmClientConfig) -> Result<Self, LlmError> {
        let keys = Arc::new(SourceApiKeyProvider::new(config.api_key.clone()));
        Self::with_api_key_provider(config, keys)
    }

    /// Builds a client with an explicit [`ApiKeyProvider`] and its own HTTP pool.
    pub fn with_api_key_provider(
        config: LlmClientConfig,
        keys: Arc<dyn ApiKeyProvider>,
    ) -> Result<Self, LlmError> {
        let http = pooled_http_client(config.connect_timeout)?;
        Self::with_api_key_provider_and_http(config, keys, http, Arc::new(UnboundedAttemptIo))
    }

    /// Builds a client that reuses an existing pooled HTTP client.
    ///
    /// The broker passes one pool to every session so connections survive across sessions,
    /// and an [`AttemptIo`] so every HTTP attempt runs under the I/O scheduler.
    pub(crate) fn with_api_key_provider_and_http(
        config: LlmClientConfig,
        keys: Arc<dyn ApiKeyProvider>,
        http: reqwest::Client,
        io: Arc<dyn AttemptIo>,
    ) -> Result<Self, LlmError> {
        config.endpoint()?;
        Ok(Self {
            config,
            keys,
            http,
            io,
            session_id: None,
        })
    }

    /// Binds this client to one bee session so every completion request carries the same
    /// `X-Magpie-Session`. The HTTP pool stays shared; the header is added per request.
    pub fn for_session(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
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

    /// Checks the endpoint without spending tokens: reads the key and lists the protocol's models.
    ///
    /// A non-success status is an error, except for a protocol or gateway that does not expose a
    /// model list at all: `404`, `405`, and `501` report the endpoint as reachable with
    /// `model_listed: None` instead of failing a healthy configuration.
    pub async fn probe(&self) -> Result<ProbeReport, LlmError> {
        let key = self.keys.api_key().await;
        if key.is_none() && self.config.require_api_key {
            return Err(LlmError::MissingApiKey(self.config.api_key.describe()));
        }
        let mut request = self.http.get(self.config.models_endpoint()?);
        for (name, value) in self.config.auth_headers(key.as_deref()) {
            request = request.header(name, header_value(&value)?);
        }
        let response = tokio::time::timeout(self.config.stream_idle_timeout, request.send())
            .await
            .map_err(|_| LlmError::IdleTimeout(self.config.stream_idle_timeout))?
            .map_err(|err| LlmError::Transport(transport_message(err)))?;
        let status = response.status();
        if !status.is_success() {
            if matches!(status.as_u16(), 404 | 405 | 501) {
                return Ok(ProbeReport {
                    protocol: self.config.protocol,
                    key_found: key.is_some(),
                    models: Vec::new(),
                    model_listed: None,
                });
            }
            return Err(LlmError::HttpStatus(status.as_u16()));
        }
        let body: Value = response.json().await.unwrap_or(Value::Null);
        let models = self.config.parse_models(&body);
        let listed = models
            .as_ref()
            .map(|models| models.iter().any(|id| id == &self.config.model));
        Ok(ProbeReport {
            protocol: self.config.protocol,
            key_found: key.is_some(),
            models: models.unwrap_or_default(),
            model_listed: listed,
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
        self.stream_chat_with(
            messages,
            tools,
            None,
            cancel,
            None,
            RequestOptions::default(),
        )
        .await
    }

    /// Streams one completion with an explicit tool-selection hint and liveness callback.
    ///
    /// An empty `tools` slice is omitted from the request instead of being sent as an empty array:
    /// several gateways and Anthropic's translation layers reject an empty list, and dropping the
    /// field without a tool hint is the portable way to ask for plain text. `on_activity` fires for
    /// every received body chunk. Every HTTP attempt takes one [`AttemptIo`] slot, released before
    /// any retry wait and kept while a successful response body streams.
    pub async fn stream_chat_with(
        &self,
        messages: &[ChatMessage],
        tools: &[Value],
        tool_choice: Option<ToolChoice>,
        cancel: &CancellationToken,
        on_activity: Option<&ActivityCallback<'_>>,
        options: RequestOptions,
    ) -> Result<ChatCompletion, LlmError> {
        if cancel.is_cancelled() {
            return Err(LlmError::Cancelled);
        }
        let api_key = self.bearer().await?;
        // One bucket per endpoint, key fingerprint, and model: the key itself is hashed and
        // never stored, so separate keys to the same gateway do not share a window.
        let bucket = aimd::AttemptKey::new(
            &self.config.base_url,
            api_key.as_deref(),
            &self.config.model,
        );
        let prepared =
            self.config
                .prepare(messages, tools, tool_choice, api_key.as_deref(), options)?;
        let mut headers = Vec::with_capacity(prepared.headers.len() + 1);
        for (name, value) in &prepared.headers {
            headers.push((
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                    LlmError::InvalidConfig(format!("invalid request header name {name}"))
                })?,
                header_value(value)?,
            ));
        }
        // An explicit header of the same name always wins and is never duplicated. This is
        // built into the per-request list, so every retry and the compaction summary carry it.
        if let Some(session_id) = &self.session_id
            && !headers
                .iter()
                .any(|(name, _)| name.as_str().eq_ignore_ascii_case(MAGPIE_SESSION_HEADER))
        {
            headers.push((
                reqwest::header::HeaderName::from_static(MAGPIE_SESSION_HEADER),
                reqwest::header::HeaderValue::from_str(session_id).map_err(|_| {
                    LlmError::InvalidConfig("session id contains invalid header bytes".to_string())
                })?,
            ));
        }

        let mut attempt = 0u32;
        // One I/O slot per HTTP attempt: it is dropped before any retry wait, so a
        // rate-limited endpoint never holds concurrency while it sleeps. The slot of a
        // successful attempt stays held while its body streams.
        let (response, _slot) = loop {
            let slot = self.io.acquire(&bucket, cancel).await?;
            let mut request = self.http.post(&prepared.url);
            for (name, value) in &headers {
                request = request.header(name, value);
            }
            let sent = tokio::select! {
                _ = cancel.cancelled() => return Err(LlmError::Cancelled),
                sent = tokio::time::timeout(
                    self.config.stream_idle_timeout,
                    request.json(&prepared.body).send(),
                ) => sent,
            };
            let (error, retry_after, status) = match sent {
                Err(_) => (
                    LlmError::IdleTimeout(self.config.stream_idle_timeout),
                    None,
                    None,
                ),
                Ok(Err(err)) => (LlmError::Transport(transport_message(err)), None, None),
                Ok(Ok(response)) if response.status().is_success() => {
                    self.io.record(&bucket, AttemptOutcome::Success);
                    break (response, slot);
                }
                Ok(Ok(response)) => {
                    let status = response.status().as_u16();
                    let retry_after = response
                        .headers()
                        .get(RETRY_AFTER)
                        .and_then(|value| value.to_str().ok())
                        .and_then(|value| value.trim().parse::<u64>().ok())
                        .map(|secs| Duration::from_secs(secs).min(MAX_RETRY_AFTER));
                    if !is_retryable_status(status) {
                        drop(slot);
                        self.io.record(
                            &bucket,
                            AttemptOutcome::Failed {
                                status: Some(status),
                                retry_after,
                            },
                        );
                        return Err(LlmError::HttpStatus(status));
                    }
                    (LlmError::HttpStatus(status), retry_after, Some(status))
                }
            };
            // Release the slot before waiting: the next attempt takes a fresh one.
            drop(slot);
            if attempt >= self.config.max_retries {
                self.io.record(
                    &bucket,
                    AttemptOutcome::Failed {
                        status,
                        retry_after,
                    },
                );
                return Err(error);
            }
            self.io.record(
                &bucket,
                AttemptOutcome::Retryable {
                    status,
                    retry_after,
                },
            );
            // A rate-limited bucket owns the wait: its shared cooldown (Retry-After or the
            // configured default) already spaces the next attempt, so stacking the
            // per-request exponential backoff on top would only delay the swarm further.
            // Other retryable failures keep the single-request backoff.
            let rate_limited = matches!(status, Some(429 | 529)) && self.io.paces_rate_limits();
            let delay = if rate_limited {
                Duration::ZERO
            } else {
                retry_after.unwrap_or_else(|| self.config.backoff(attempt))
            };
            if !rate_limited {
                tracing::warn!(attempt = attempt + 1, ?delay, error = %error, "retrying LLM request");
            }
            attempt += 1;
            tokio::select! {
                _ = cancel.cancelled() => return Err(LlmError::Cancelled),
                () = tokio::time::sleep(delay) => {}
            }
        };

        let mut stream = response.bytes_stream();
        let mut buffer: Vec<u8> = Vec::new();
        let mut state = Assembler::default();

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
                if self.apply_sse_line(&line, &mut state)? {
                    return Ok(state.finish());
                }
            }
        }

        if !buffer.is_empty() {
            let line = String::from_utf8_lossy(&buffer)
                .trim_end_matches('\r')
                .to_string();
            if self.apply_sse_line(&line, &mut state)? {
                return Ok(state.finish());
            }
        }
        Ok(state.finish())
    }

    /// Applies one SSE line; returns `true` when the stream is complete.
    fn apply_sse_line(&self, line: &str, state: &mut Assembler) -> Result<bool, LlmError> {
        let Some(payload) = sse_payload(line) else {
            return Ok(false);
        };
        if payload == "[DONE]" {
            return Ok(true);
        }
        if payload.is_empty() {
            return Ok(false);
        }
        Ok(self.config.apply_event(payload, state)? == EventOutcome::Done)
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

#[cfg(test)]
mod tests;
