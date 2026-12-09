//! `[llm]` and `[broker]` sections of `config.toml`.
//!
//! The LLM endpoint used to live only in `WORKBEE_LLM_*` environment variables read by the broker
//! daemon. Because one daemon serves every client and inherits the environment of whichever
//! client happened to start it, two registrations with different variables silently shared the
//! first one's endpoint. The endpoint is now part of `config.toml`, which every process reads the
//! same way; the variables remain as explicit overrides and are folded in at load time.
//!
//! A key can be named rather than stored: an environment variable (default
//! `WORKBEE_LLM_API_KEY`), a `0600` file, or a command such as a keychain lookup. `[llm] api_key`
//! is the one exception and holds the token itself, because Magpie's agent plugin writes its local
//! gateway key there. That value is masked wherever WorkBee renders it (`Debug`, `doctor`,
//! `config show`, logs) and is only ever sent as a bearer token.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::PolicyProfile;
use crate::error::CoreError;

/// Environment variable overriding `[llm] base_url`.
pub const ENV_WORKBEE_LLM_BASE_URL: &str = "WORKBEE_LLM_BASE_URL";
/// Environment variable overriding `[llm] model`.
pub const ENV_WORKBEE_LLM_MODEL: &str = "WORKBEE_LLM_MODEL";
/// Default environment variable holding the API key.
///
/// It also overrides `[llm] api_key`: a shell that exports a key must never be ignored because a
/// configuration file happens to hold another one.
pub const ENV_WORKBEE_LLM_API_KEY: &str = "WORKBEE_LLM_API_KEY";
/// Model used when `[llm] model` is absent.
pub const DEFAULT_LLM_MODEL: &str = "workbee-local";
/// `anthropic-version` sent when `[llm] anthropic_version` is absent.
pub const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";

/// Wire protocol one endpoint speaks.
///
/// The variants name the request path, the authentication header, and the streaming event format
/// the client must use; they are not interchangeable. `openai_chat` is the default so every
/// configuration written before protocols existed keeps hitting `POST /chat/completions`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LlmProtocol {
    /// OpenAI Chat Completions (`POST {base_url}/chat/completions`), also spoken by the
    /// OpenAI-compatible gateways WorkBee has always supported.
    #[default]
    #[serde(rename = "openai_chat")]
    OpenAiChat,
    /// OpenAI Responses API (`POST {base_url}/responses`).
    #[serde(rename = "openai_responses")]
    OpenAiResponses,
    /// Anthropic Messages API (`POST {base_url}/v1/messages`, `x-api-key`).
    #[serde(rename = "anthropic_messages")]
    AnthropicMessages,
    /// Google Gemini API (`POST {base_url}/models/{model}:streamGenerateContent?alt=sse`).
    #[serde(rename = "google_gemini")]
    GoogleGemini,
}

impl LlmProtocol {
    /// Stable configuration spelling (`openai_chat`, `anthropic_messages`, ...).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChat => "openai_chat",
            Self::OpenAiResponses => "openai_responses",
            Self::AnthropicMessages => "anthropic_messages",
            Self::GoogleGemini => "google_gemini",
        }
    }

    /// Every protocol, in configuration order.
    pub const ALL: [Self; 4] = [
        Self::OpenAiChat,
        Self::OpenAiResponses,
        Self::AnthropicMessages,
        Self::GoogleGemini,
    ];

    /// `true` when the protocol accepts OpenAI's `prompt_cache_key` routing hint.
    pub const fn supports_prompt_cache_key(self) -> bool {
        matches!(self, Self::OpenAiChat | Self::OpenAiResponses)
    }
}

impl std::fmt::Display for LlmProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How the stable `prompt_cache_key` routing hint is produced.
///
/// OpenAI-style endpoints route a request to a backend by this key; a key that is stable per
/// repository prefix keeps a swarm's requests on the backend that already holds the cached prefix.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PromptCacheKeyMode {
    /// Derive a key from the frozen prefix hash and the repository root unless
    /// `[llm].prompt_cache_key` names one explicitly.
    #[default]
    #[serde(rename = "auto")]
    Auto,
    /// Never send a derived key; only an explicit `[llm].prompt_cache_key` is sent.
    #[serde(rename = "off")]
    Off,
}

/// Which explicit prompt-cache breakpoints requests carry.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CacheControlMode {
    /// Never emit `cache_control` breakpoints.
    #[serde(rename = "off")]
    Off,
    /// Protocol defaults: Anthropic Messages marks its stable prefix and rolling turn; the OpenAI
    /// protocols rely on automatic prefix caching plus `prompt_cache_key`.
    #[default]
    #[serde(rename = "auto")]
    Auto,
    /// Emit Anthropic-style `cache_control: {"type": "ephemeral"}` breakpoints for every protocol
    /// that accepts them, including OpenAI-compatible gateways that proxy Anthropic caching.
    #[serde(rename = "anthropic_ephemeral")]
    AnthropicEphemeral,
}

impl CacheControlMode {
    /// `true` when the transport should attach `cache_control` breakpoints.
    pub const fn injects_breakpoints(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Derives the stable `prompt_cache_key` for one frozen prefix and repository root.
///
/// The key changes only when the prompt prefix or the repository changes, so every bee of a swarm
/// working on the same checkout keeps landing on the backend that holds the cached prefix.
pub fn auto_prompt_cache_key(prefix_hash: &str, repo_root: &Path) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(prefix_hash.as_bytes());
    hasher.update(b"\n");
    hasher.update(repo_root.to_string_lossy().as_bytes());
    format!("workbee-{}", hasher.finalize().to_hex())
}

/// Where the bearer token for one endpoint comes from. Never holds the key itself.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApiKeySource {
    /// Read the named environment variable of the broker process on every request.
    Env { name: String },
    /// Read the first line of a file (expected to be `0600`) on every request.
    File { path: PathBuf },
    /// Run a command (no shell) and use the first line of its stdout.
    Command { argv: Vec<String> },
    /// The named environment variable first, then the applied key stored in `config.toml`.
    ///
    /// `[llm] api_key` resolves to this so an exported `WORKBEE_LLM_API_KEY` is still read first
    /// and the applied key only answers when that variable is unset or empty.
    EnvThenStored {
        env: String,
        #[serde(default, skip_serializing)]
        key: PlaintextApiKey,
    },
}

impl ApiKeySource {
    /// Short, secret-free description for diagnostics (`env:NAME`, `file:/p`, `command:prog`,
    /// `config:<masked>`).
    pub fn describe(&self) -> String {
        match self {
            Self::Env { name } => format!("env:{name}"),
            Self::File { path } => format!("file:{}", path.display()),
            Self::Command { argv } => {
                format!("command:{}", argv.first().map(String::as_str).unwrap_or(""))
            }
            Self::EnvThenStored { env, key } => {
                format!("env:{env}|config:{}", key.masked())
            }
        }
    }
}

/// A token stored in `config.toml` in plaintext (`[llm] api_key`).
///
/// Magpie's agent plugin writes the key of its local gateway into `[llm]`, and the user decided
/// that is allowed. Every rendering masks it: [`Debug`] and [`PlaintextApiKey::masked`] show the
/// prefix and the length only, and that masked form is the one logs, `doctor` and `config show`
/// print. Serialization keeps the real value so a configuration round-trips byte for byte; a view
/// that is shown to a human must use [`LlmConfig::redacted`].
#[derive(Default, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PlaintextApiKey(String);

/// Substring every masked key carries, so masking it again is a no-op.
const MASKED_MARKER: &str = "<masked, ";

/// `true` only for the exact shapes [`PlaintextApiKey::masked`] emits.
///
/// A real key may itself contain the marker substring; recognising such a key as already
/// masked would print it verbatim. Both `<masked, N chars>` and `XXXX…<masked, N chars>` count,
/// and nothing outside those shapes does.
fn is_masked_value(value: &str) -> bool {
    let Some((prefix, tail)) = value.split_once(MASKED_MARKER) else {
        return false;
    };
    let prefix_ok =
        prefix.is_empty() || (prefix.chars().count() == 5 && prefix.ends_with('\u{2026}'));
    let Some(count) = tail.strip_suffix(" chars>") else {
        return false;
    };
    prefix_ok && !count.is_empty() && count.chars().all(|c| c.is_ascii_digit())
}

impl PlaintextApiKey {
    /// Wraps a key read from configuration.
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }

    /// The key itself, for the transport's authorization header.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `true` when the configuration holds only whitespace, which never authenticates.
    pub fn is_empty(&self) -> bool {
        self.0.trim().is_empty()
    }

    /// Prefix and length only, never enough of the key to use it.
    ///
    /// Keys of twelve characters or fewer get no prefix at all, so a short key is not printed in
    /// full by a diagnostic. An already-masked value is returned unchanged, so redacting a
    /// redacted configuration does not distort what it reports.
    pub fn masked(&self) -> String {
        if is_masked_value(&self.0) {
            return self.0.clone();
        }
        // Surrounding whitespace is formatting, not part of the token, so it is neither shown nor
        // counted: a paste-padded key reports the same length as the same key pasted cleanly.
        let key = self.0.trim();
        let len = key.chars().count();
        if len > 12 {
            let prefix: String = key.chars().take(4).collect();
            format!("{prefix}…<masked, {len} chars>")
        } else {
            format!("<masked, {len} chars>")
        }
    }

    /// A display-only stand-in that renders as [`Self::masked`].
    pub fn masked_key(&self) -> Self {
        Self(self.masked())
    }
}

impl std::fmt::Debug for PlaintextApiKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PlaintextApiKey")
            .field(&self.masked())
            .finish()
    }
}

/// `true` when `url` names a loopback host, so the key never leaves this machine.
///
/// `127.0.0.0/8` (including the Magpie gateway's `127.0.0.1`), `localhost` and `::1` count;
/// anything else — a LAN address, a tunnel, a hosted API — does not.
pub fn is_loopback_base_url(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = match host_port.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => host,
        _ => host_port,
    };
    let host = host.trim_matches(['[', ']']);
    host.eq_ignore_ascii_case("localhost")
        || host == "::1"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|addr| addr.is_loopback())
}

/// Price of one million tokens, used only to estimate cost in reports.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LlmPricing {
    /// USD per million uncached input tokens.
    pub input_per_mtok: f64,
    /// USD per million output tokens.
    pub output_per_mtok: f64,
    /// USD per million cached input tokens; defaults to `input_per_mtok`.
    #[serde(default)]
    pub cache_read_per_mtok: Option<f64>,
    /// USD per million input tokens written into the provider's prompt cache; defaults to
    /// `input_per_mtok`.
    #[serde(default)]
    pub cache_write_per_mtok: Option<f64>,
}

/// Date the built-in price table was last checked against published rates.
pub const BUILTIN_PRICING_AS_OF: &str = "2025-08-01";

/// One row of the built-in, dated model price table.
struct BuiltinPrice {
    model: &'static str,
    input_per_mtok: f64,
    output_per_mtok: f64,
    cache_read_per_mtok: Option<f64>,
    cache_write_per_mtok: Option<f64>,
}

/// Prices of well-known models, in USD per million tokens.
///
/// This table is an approximation that ages: it exists so a broker with no `[llm.pricing]`
/// still knows roughly what a turn costs, and every entry can be overridden by configuration.
/// Unknown models get no price at all, which leaves USD budgets unevaluated for them.
const BUILTIN_PRICES: &[BuiltinPrice] = &[
    BuiltinPrice {
        model: "claude-opus-4-1",
        input_per_mtok: 15.0,
        output_per_mtok: 75.0,
        cache_read_per_mtok: Some(1.5),
        cache_write_per_mtok: Some(18.75),
    },
    BuiltinPrice {
        model: "claude-opus-4",
        input_per_mtok: 15.0,
        output_per_mtok: 75.0,
        cache_read_per_mtok: Some(1.5),
        cache_write_per_mtok: Some(18.75),
    },
    BuiltinPrice {
        model: "claude-sonnet-4-5",
        input_per_mtok: 3.0,
        output_per_mtok: 15.0,
        cache_read_per_mtok: Some(0.3),
        cache_write_per_mtok: Some(3.75),
    },
    BuiltinPrice {
        model: "claude-sonnet-4",
        input_per_mtok: 3.0,
        output_per_mtok: 15.0,
        cache_read_per_mtok: Some(0.3),
        cache_write_per_mtok: Some(3.75),
    },
    BuiltinPrice {
        model: "claude-haiku-4-5",
        input_per_mtok: 1.0,
        output_per_mtok: 5.0,
        cache_read_per_mtok: Some(0.1),
        cache_write_per_mtok: Some(1.25),
    },
    BuiltinPrice {
        model: "gpt-5",
        input_per_mtok: 1.25,
        output_per_mtok: 10.0,
        cache_read_per_mtok: Some(0.125),
        cache_write_per_mtok: None,
    },
    BuiltinPrice {
        model: "gpt-5-mini",
        input_per_mtok: 0.25,
        output_per_mtok: 2.0,
        cache_read_per_mtok: Some(0.025),
        cache_write_per_mtok: None,
    },
    BuiltinPrice {
        model: "gpt-5-nano",
        input_per_mtok: 0.05,
        output_per_mtok: 0.4,
        cache_read_per_mtok: Some(0.005),
        cache_write_per_mtok: None,
    },
    BuiltinPrice {
        model: "gemini-2.5-pro",
        input_per_mtok: 1.25,
        output_per_mtok: 10.0,
        cache_read_per_mtok: Some(0.31),
        cache_write_per_mtok: None,
    },
    BuiltinPrice {
        model: "gemini-2.5-flash",
        input_per_mtok: 0.3,
        output_per_mtok: 2.5,
        cache_read_per_mtok: Some(0.075),
        cache_write_per_mtok: None,
    },
];

/// Built-in, dated price for `model`, or `None` when the table has no entry.
///
/// The model id is matched case-insensitively, first exactly and then after the last `/`, so
/// `anthropic/claude-sonnet-4-5` and `claude-sonnet-4-5` resolve to the same row.
pub fn builtin_pricing(model: &str) -> Option<LlmPricing> {
    let model = model.trim().to_ascii_lowercase();
    let short = model.rsplit('/').next().unwrap_or(&model);
    BUILTIN_PRICES
        .iter()
        .find(|entry| entry.model == model || entry.model == short)
        .map(|entry| LlmPricing {
            input_per_mtok: entry.input_per_mtok,
            output_per_mtok: entry.output_per_mtok,
            cache_read_per_mtok: entry.cache_read_per_mtok,
            cache_write_per_mtok: entry.cache_write_per_mtok,
        })
}

impl LlmPricing {
    /// Estimated USD cost of one usage record.
    ///
    /// `input` is the provider's prompt token count, which already contains the `cache_read` and
    /// `cache_write` tokens, so the three input buckets are billed separately instead of charging
    /// cache traffic at the uncached rate.
    pub fn estimate_usd(&self, input: u64, cache_read: u64, cache_write: u64, output: u64) -> f64 {
        let uncached = input.saturating_sub(cache_read).saturating_sub(cache_write) as f64;
        let cached_rate = self.cache_read_per_mtok.unwrap_or(self.input_per_mtok);
        let write_rate = self.cache_write_per_mtok.unwrap_or(self.input_per_mtok);
        (uncached * self.input_per_mtok
            + cache_read as f64 * cached_rate
            + cache_write as f64 * write_rate
            + output as f64 * self.output_per_mtok)
            / 1_000_000.0
    }
}

/// Endpoint fields a `[llm.profiles.<profile>]` table may replace.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LlmEndpointOverride {
    /// Wire protocol this profile speaks, overriding `[llm] protocol`.
    pub protocol: Option<LlmProtocol>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key_env: Option<String>,
    pub api_key_file: Option<PathBuf>,
    pub api_key_command: Option<Vec<String>>,
    /// The key itself, for this profile only; overrides `[llm] api_key` and every named source.
    pub api_key: Option<PlaintextApiKey>,
    pub pricing: Option<LlmPricing>,
    /// Context window of the model this profile talks to, overriding `[limits].max_context_tokens`
    /// for that profile (for example `300_000` or `1_000_000`).
    pub max_context_tokens: Option<usize>,
}

/// Per-profile endpoint routing (`[llm.profiles]`).
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LlmProfiles {
    pub scout: Option<LlmEndpointOverride>,
    pub verifier: Option<LlmEndpointOverride>,
    pub editor: Option<LlmEndpointOverride>,
}

impl LlmProfiles {
    fn get(&self, profile: PolicyProfile) -> Option<&LlmEndpointOverride> {
        match profile {
            PolicyProfile::Scout => self.scout.as_ref(),
            PolicyProfile::Verifier => self.verifier.as_ref(),
            PolicyProfile::Editor => self.editor.as_ref(),
        }
    }

    /// Context window declared for `profile`, when its endpoint override names one.
    pub fn max_context_tokens(&self, profile: PolicyProfile) -> Option<usize> {
        self.get(profile)
            .and_then(|over| over.max_context_tokens)
            .filter(|tokens| *tokens > 0)
    }

    fn iter(&self) -> impl Iterator<Item = (PolicyProfile, &LlmEndpointOverride)> {
        [
            (PolicyProfile::Scout, self.scout.as_ref()),
            (PolicyProfile::Verifier, self.verifier.as_ref()),
            (PolicyProfile::Editor, self.editor.as_ref()),
        ]
        .into_iter()
        .filter_map(|(profile, value)| value.map(|value| (profile, value)))
    }
}

/// `[llm]`: the endpoint the Agent Loop talks to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LlmConfig {
    /// Wire protocol every profile speaks unless its own override names another.
    pub protocol: LlmProtocol,
    /// Base URL without the protocol-specific path. Absent means no runner: sessions report
    /// `runner_unavailable` instead of pretending to run.
    pub base_url: Option<String>,
    /// Model sent with every request unless a session or profile overrides it.
    pub model: String,
    /// Environment variable holding the key (default `WORKBEE_LLM_API_KEY`).
    pub api_key_env: Option<String>,
    /// File whose first line is the key. Mutually exclusive with the other named sources.
    pub api_key_file: Option<PathBuf>,
    /// Command (argv, no shell) whose first stdout line is the key.
    pub api_key_command: Option<Vec<String>>,
    /// The key itself, in plaintext. Magpie's agent plugin writes its local gateway key here.
    ///
    /// `WORKBEE_LLM_API_KEY` still wins over it, because an exported key must never be ignored
    /// because a file happens to hold another one. `api_key` may coexist with a named source
    /// (`api_key_file` cannot be removed by Magpie); the key here is used and `doctor` warns.
    pub api_key: Option<PlaintextApiKey>,
    /// Fail a request instead of sending it unauthenticated when no key is found.
    pub require_api_key: bool,
    /// Optional output-token ceiling sent with every request.
    pub max_tokens: Option<u32>,
    /// TCP/TLS connect timeout per request.
    pub connect_timeout_secs: u64,
    /// Longest silence tolerated between two streamed chunks (or before the response headers).
    pub stream_idle_timeout_secs: u64,
    /// Retries for transport errors, HTTP 408/409/429 and 5xx before any byte was streamed.
    pub max_retries: u32,
    /// Base delay of the exponential backoff between retries.
    pub retry_backoff_ms: u64,
    /// Optional prices used for cost estimates in `workbee usage` and `workbee status`.
    pub pricing: Option<LlmPricing>,
    /// Whether a model missing from `[llm.pricing]` falls back to the built-in dated table
    /// ([`builtin_pricing`]). Defaults to `true`; set it to `false` to require explicit prices.
    #[serde(default = "default_builtin_pricing")]
    pub builtin_pricing: bool,
    /// `reasoning_effort` hint for OpenAI Chat (`reasoning_effort`) and Responses
    /// (`reasoning.effort`): `none`, `minimal`, `low`, `medium`, or `high`.
    pub reasoning_effort: Option<String>,
    /// Extended-thinking budget in tokens for Anthropic Messages (`thinking.budget_tokens`) and
    /// Google Gemini (`thinkingConfig.thinkingBudget`).
    pub thinking_budget_tokens: Option<u32>,
    /// `anthropic-version` header value; defaults to [`DEFAULT_ANTHROPIC_VERSION`].
    pub anthropic_version: Option<String>,
    /// `anthropic-beta` header value, for example `prompt-caching-2024-07-31`.
    pub anthropic_beta: Option<String>,
    /// Stable routing hint sent as `prompt_cache_key` so cached prefixes stay on one backend.
    pub prompt_cache_key: Option<String>,
    /// `prompt_cache_retention` (`in_memory` or `24h`) for OpenAI-style requests.
    pub prompt_cache_retention: Option<String>,
    /// Whether a stable `prompt_cache_key` is derived from the frozen prefix automatically.
    pub prompt_cache_key_mode: PromptCacheKeyMode,
    /// Which explicit `cache_control` breakpoints requests carry.
    pub cache_control_mode: CacheControlMode,
    /// Per-profile endpoint routing.
    pub profiles: LlmProfiles,
}

fn default_builtin_pricing() -> bool {
    true
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            protocol: LlmProtocol::default(),
            base_url: None,
            model: DEFAULT_LLM_MODEL.to_string(),
            api_key_env: None,
            api_key_file: None,
            api_key_command: None,
            api_key: None,
            require_api_key: false,
            max_tokens: None,
            connect_timeout_secs: 10,
            stream_idle_timeout_secs: 120,
            max_retries: 2,
            retry_backoff_ms: 500,
            pricing: None,
            builtin_pricing: true,
            reasoning_effort: None,
            thinking_budget_tokens: None,
            anthropic_version: None,
            anthropic_beta: None,
            prompt_cache_key: None,
            prompt_cache_retention: None,
            prompt_cache_key_mode: PromptCacheKeyMode::default(),
            cache_control_mode: CacheControlMode::default(),
            profiles: LlmProfiles::default(),
        }
    }
}

/// Fully resolved endpoint for one profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedLlmEndpoint {
    pub protocol: LlmProtocol,
    pub base_url: String,
    pub model: String,
    pub api_key: ApiKeySource,
    pub require_api_key: bool,
    pub max_tokens: Option<u32>,
    pub connect_timeout_secs: u64,
    pub stream_idle_timeout_secs: u64,
    pub max_retries: u32,
    pub retry_backoff_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<LlmPricing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budget_tokens: Option<u32>,
    #[serde(default)]
    pub anthropic_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_beta: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_retention: Option<String>,
    #[serde(default)]
    pub prompt_cache_key_mode: PromptCacheKeyMode,
    #[serde(default)]
    pub cache_control_mode: CacheControlMode,
}

impl LlmConfig {
    /// `true` when at least one profile has an endpoint, so the broker can run sessions.
    pub fn is_enabled(&self) -> bool {
        let set = |url: Option<&str>| url.is_some_and(|url| !url.trim().is_empty());
        set(self.base_url.as_deref())
            || self
                .profiles
                .iter()
                .any(|(_, over)| set(over.base_url.as_deref()))
    }

    /// Context window declared for `profile`, when its endpoint override names one.
    pub fn max_context_tokens_for(&self, profile: PolicyProfile) -> Option<usize> {
        self.profiles.max_context_tokens(profile)
    }

    /// Protocol `profile` speaks: its own override, else `[llm] protocol`.
    pub fn protocol_for(&self, profile: PolicyProfile) -> LlmProtocol {
        self.profiles
            .get(profile)
            .and_then(|over| over.protocol)
            .unwrap_or(self.protocol)
    }

    /// Resolves the endpoint `profile` uses, or `None` when no base URL is configured anywhere.
    pub fn resolve(
        &self,
        profile: PolicyProfile,
        home: Option<&Path>,
    ) -> Option<ResolvedLlmEndpoint> {
        let over = self.profiles.get(profile);
        let base_url = over
            .and_then(|o| o.base_url.clone())
            .or_else(|| self.base_url.clone())
            .map(|url| url.trim().to_string())
            .filter(|url| !url.is_empty())?;
        let model = over
            .and_then(|o| o.model.clone())
            .unwrap_or_else(|| self.model.clone());
        let api_key = self.resolve_api_key(over, home);
        let pricing = over.and_then(|o| o.pricing).or(self.pricing).or_else(|| {
            self.builtin_pricing
                .then(|| builtin_pricing(&model))
                .flatten()
        });
        Some(ResolvedLlmEndpoint {
            protocol: self.protocol_for(profile),
            base_url,
            model,
            api_key,
            require_api_key: self.require_api_key,
            max_tokens: self.max_tokens,
            connect_timeout_secs: self.connect_timeout_secs.max(1),
            stream_idle_timeout_secs: self.stream_idle_timeout_secs.max(1),
            max_retries: self.max_retries,
            retry_backoff_ms: self.retry_backoff_ms,
            pricing,
            reasoning_effort: self.reasoning_effort.clone(),
            thinking_budget_tokens: self.thinking_budget_tokens,
            anthropic_version: self
                .anthropic_version
                .clone()
                .unwrap_or_else(|| DEFAULT_ANTHROPIC_VERSION.to_string()),
            anthropic_beta: self.anthropic_beta.clone(),
            prompt_cache_key: self.prompt_cache_key.clone(),
            prompt_cache_retention: self.prompt_cache_retention.clone(),
            prompt_cache_key_mode: self.prompt_cache_key_mode,
            cache_control_mode: self.cache_control_mode,
        })
    }

    /// Selects where one profile's key comes from.
    ///
    /// Priority: the exported `WORKBEE_LLM_API_KEY` always wins over a stored key, then the
    /// profile's own setting wins over `[llm]`. Inside one layer a plaintext `api_key` wins over
    /// the named sources (`api_key_command`, `api_key_file`, `api_key_env`), because holding the
    /// key is stronger than naming a place to look for one. An empty `api_key` is treated as
    /// unset, so it falls through to the next layer rather than shadowing it.
    fn resolve_api_key(
        &self,
        over: Option<&LlmEndpointOverride>,
        home: Option<&Path>,
    ) -> ApiKeySource {
        if let Some(over) = over {
            if let Some(key) = over.api_key.as_ref().filter(|key| !key.is_empty()) {
                return Self::stored_key_source(key);
            }
            if let Some(source) = key_source(
                &over.api_key_env,
                &over.api_key_file,
                &over.api_key_command,
                home,
            ) {
                return source;
            }
        }
        if let Some(key) = self.api_key.as_ref().filter(|key| !key.is_empty()) {
            return Self::stored_key_source(key);
        }
        key_source(
            &self.api_key_env,
            &self.api_key_file,
            &self.api_key_command,
            home,
        )
        .unwrap_or_else(|| ApiKeySource::Env {
            name: ENV_WORKBEE_LLM_API_KEY.to_string(),
        })
    }

    fn stored_key_source(key: &PlaintextApiKey) -> ApiKeySource {
        ApiKeySource::EnvThenStored {
            env: ENV_WORKBEE_LLM_API_KEY.to_string(),
            key: key.clone(),
        }
    }

    /// Advisories about `[llm] api_key` that are not load-time errors.
    ///
    /// A stored key that coexists with a named source is legal — Magpie cannot delete a key file
    /// the user already had — but the stored key wins, so the ignored source is reported. A key
    /// sent to a non-loopback endpoint leaves this machine in an `Authorization` header, which the
    /// operator should confirm rather than discover.
    pub fn api_key_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        let global_named =
            key_source_name(&self.api_key_env, &self.api_key_file, &self.api_key_command);

        // Each resolution context sees the global layer and, when present, its own profile layer.
        // Checking both lets a warning name the field that actually lost, even when that field is
        // in `[llm]` and the winner is in a profile.
        self.warn_for_layer(
            "[llm]",
            self.base_url.as_deref(),
            self.api_key.as_ref(),
            global_named.clone(),
            &self.effective_key_source("[llm]", None),
            &mut warnings,
        );
        for (profile, over) in self.profiles.iter() {
            let section = format!("[llm.profiles.{}]", profile_name(profile));
            let effective = self.effective_key_source(&section, Some(over));
            self.warn_for_layer(
                "[llm]",
                self.base_url.as_deref(),
                self.api_key.as_ref(),
                global_named.clone(),
                &effective,
                &mut warnings,
            );
            self.warn_for_layer(
                &section,
                over.base_url.as_deref().or(self.base_url.as_deref()),
                over.api_key.as_ref(),
                key_source_name(&over.api_key_env, &over.api_key_file, &over.api_key_command),
                &effective,
                &mut warnings,
            );
        }
        warnings.sort();
        warnings.dedup();
        warnings
    }

    /// Effective key source for warnings, labelled with the section that actually supplies it.
    ///
    /// The order must stay identical to [`Self::resolve_api_key`]; the second item names the
    /// section of a stored key, if that is what won. Diagnostics must never credit a global field
    /// to a profile or the other way around.
    fn effective_key_source(
        &self,
        section: &str,
        over: Option<&LlmEndpointOverride>,
    ) -> (String, Option<String>) {
        if let Some(over) = over {
            if over.api_key.as_ref().is_some_and(|key| !key.is_empty()) {
                return (format!("{section} api_key"), Some(section.to_string()));
            }
            if let Some(named) =
                key_source_name(&over.api_key_env, &over.api_key_file, &over.api_key_command)
            {
                return (format!("{section} {named}"), None);
            }
        }
        if self.api_key.as_ref().is_some_and(|key| !key.is_empty()) {
            return ("[llm] api_key".to_string(), Some("[llm]".to_string()));
        }
        if let Some(named) =
            key_source_name(&self.api_key_env, &self.api_key_file, &self.api_key_command)
        {
            return (format!("[llm] {named}"), None);
        }
        ("the default key variable".to_string(), None)
    }

    /// Adds advisories for one layer's fields under one resolution context.
    fn warn_for_layer(
        &self,
        section: &str,
        base_url: Option<&str>,
        plaintext: Option<&PlaintextApiKey>,
        named: Option<String>,
        effective: &(String, Option<String>),
        warnings: &mut Vec<String>,
    ) {
        let (effective_label, stored_section) = effective;
        if plaintext.is_some_and(|key| key.is_empty()) {
            warnings.push(format!(
                "{section} api_key is empty, so it is ignored and {effective_label} is used instead"
            ));
        }
        if let Some(named) = named {
            let own = format!("{section} {named}");
            if &own != effective_label {
                if stored_section.as_deref() == Some(section) {
                    warnings.push(format!(
                        "{section} api_key is set together with {named}, which is ignored because \
                         the stored key wins; remove {own} from config.toml to silence this"
                    ));
                } else {
                    warnings.push(format!(
                        "{own} is ignored because {effective_label} is used instead; remove {own} \
                         from config.toml to silence this"
                    ));
                }
            }
        }
        if stored_section.as_deref() == Some(section)
            && let Some(url) = base_url
            && !is_loopback_base_url(url)
        {
            warnings.push(format!(
                "{section} api_key is stored in config.toml and base_url {url} is not loopback, \
                 so the key leaves this machine in every request; prefer api_key_env or \
                 api_key_command for a remote endpoint"
            ));
        }
    }

    /// A copy safe to print: every `api_key` is replaced by its masked form.
    ///
    /// `config show`, `doctor` and the logs use this so a diagnostic never reprints a token. The
    /// real value stays in the configuration that `workbee init` writes and that the transport
    /// sends.
    pub fn redacted(&self) -> Self {
        let mut redacted = self.clone();
        redacted.api_key = redacted.api_key.take().map(|key| key.masked_key());
        for over in [
            redacted.profiles.scout.as_mut(),
            redacted.profiles.verifier.as_mut(),
            redacted.profiles.editor.as_mut(),
        ]
        .into_iter()
        .flatten()
        {
            over.api_key = over.api_key.take().map(|key| key.masked_key());
        }
        redacted
    }

    /// Rejects ambiguous or malformed settings at load time.
    pub fn validate(&self) -> Result<(), CoreError> {
        check_endpoint(
            "[llm]",
            self.base_url.as_deref(),
            &self.api_key_env,
            &self.api_key_file,
            &self.api_key_command,
        )?;
        if self.model.trim().is_empty() {
            return Err(CoreError::Config(
                "[llm].model must not be empty".to_string(),
            ));
        }
        if self.max_retries > 10 {
            return Err(CoreError::Config(
                "[llm].max_retries must be at most 10".to_string(),
            ));
        }
        check_protocol_options(self)?;
        for (profile, over) in self.profiles.iter() {
            let section = format!("[llm.profiles.{}]", profile_name(profile));
            check_endpoint(
                &section,
                over.base_url.as_deref(),
                &over.api_key_env,
                &over.api_key_file,
                &over.api_key_command,
            )?;
            if over.model.as_deref().is_some_and(|m| m.trim().is_empty()) {
                return Err(CoreError::Config(format!(
                    "{section}.model must not be empty"
                )));
            }
            if over.max_context_tokens == Some(0) {
                return Err(CoreError::Config(format!(
                    "{section}.max_context_tokens must be greater than 0"
                )));
            }
        }
        for pricing in std::iter::once(self.pricing.as_ref())
            .chain(self.profiles.iter().map(|(_, o)| o.pricing.as_ref()))
            .flatten()
        {
            let rates = [
                pricing.input_per_mtok,
                pricing.output_per_mtok,
                pricing.cache_read_per_mtok.unwrap_or(0.0),
                pricing.cache_write_per_mtok.unwrap_or(0.0),
            ];
            if rates.iter().any(|rate| !rate.is_finite() || *rate < 0.0) {
                return Err(CoreError::Config(
                    "[llm].pricing rates must be finite and non-negative".to_string(),
                ));
            }
        }
        Ok(())
    }
}

/// Lowest Anthropic extended-thinking budget the Messages API accepts.
const MIN_ANTHROPIC_THINKING_BUDGET: u32 = 1024;

/// Every protocol some profile of this configuration speaks.
fn protocols_in_use(config: &LlmConfig) -> Vec<LlmProtocol> {
    let mut protocols = vec![config.protocol];
    for (_, over) in config.profiles.iter() {
        let protocol = over.protocol.unwrap_or(config.protocol);
        if !protocols.contains(&protocol) {
            protocols.push(protocol);
        }
    }
    protocols
}

/// Rejects malformed protocol options and options no configured protocol can honour.
///
/// The protocol options live on `[llm]` while protocols are chosen per profile, so an option is
/// accepted as long as at least one endpoint in use supports it; a typo or an option that every
/// configured protocol would ignore is a load-time error instead of a silent no-op.
fn check_protocol_options(config: &LlmConfig) -> Result<(), CoreError> {
    let protocols = protocols_in_use(config);
    let uses = |predicate: fn(LlmProtocol) -> bool| protocols.iter().copied().any(predicate);

    if let Some(effort) = config.reasoning_effort.as_deref() {
        if !matches!(
            effort.trim(),
            "none" | "minimal" | "low" | "medium" | "high"
        ) {
            return Err(CoreError::Config(
                "[llm].reasoning_effort must be one of none, minimal, low, medium, high"
                    .to_string(),
            ));
        }
        if !uses(|protocol| {
            matches!(
                protocol,
                LlmProtocol::OpenAiChat | LlmProtocol::OpenAiResponses
            )
        }) {
            return Err(CoreError::Config(
                "[llm].reasoning_effort only applies to openai_chat and openai_responses; \
                 use thinking_budget_tokens for anthropic_messages or google_gemini"
                    .to_string(),
            ));
        }
    }
    if config
        .anthropic_version
        .as_deref()
        .is_some_and(|version| version.trim().is_empty())
    {
        return Err(CoreError::Config(
            "[llm].anthropic_version must not be empty".to_string(),
        ));
    }
    if config
        .anthropic_beta
        .as_deref()
        .is_some_and(|beta| beta.trim().is_empty())
    {
        return Err(CoreError::Config(
            "[llm].anthropic_beta must not be empty".to_string(),
        ));
    }
    if config
        .prompt_cache_key
        .as_deref()
        .is_some_and(|key| key.trim().is_empty())
    {
        return Err(CoreError::Config(
            "[llm].prompt_cache_key must not be empty".to_string(),
        ));
    }
    if let Some(retention) = config.prompt_cache_retention.as_deref() {
        if !matches!(retention.trim(), "in_memory" | "24h") {
            return Err(CoreError::Config(
                "[llm].prompt_cache_retention must be \"in_memory\" or \"24h\"".to_string(),
            ));
        }
        if !uses(LlmProtocol::supports_prompt_cache_key) {
            return Err(CoreError::Config(
                "[llm].prompt_cache_retention only applies to openai_chat and openai_responses"
                    .to_string(),
            ));
        }
    }
    if config.cache_control_mode == CacheControlMode::AnthropicEphemeral
        && !uses(|protocol| {
            matches!(
                protocol,
                LlmProtocol::AnthropicMessages | LlmProtocol::OpenAiChat
            )
        })
    {
        return Err(CoreError::Config(
            "[llm].cache_control_mode = \"anthropic_ephemeral\" needs an anthropic_messages or \
             openai_chat endpoint; openai_responses and google_gemini manage caching natively"
                .to_string(),
        ));
    }
    if let Some(budget) = config.thinking_budget_tokens {
        if budget == 0 {
            return Err(CoreError::Config(
                "[llm].thinking_budget_tokens must be greater than 0".to_string(),
            ));
        }
        if !uses(|protocol| {
            matches!(
                protocol,
                LlmProtocol::AnthropicMessages | LlmProtocol::GoogleGemini
            )
        }) {
            return Err(CoreError::Config(
                "[llm].thinking_budget_tokens only applies to anthropic_messages and \
                 google_gemini; use reasoning_effort for the OpenAI protocols"
                    .to_string(),
            ));
        }
        if uses(|protocol| protocol == LlmProtocol::AnthropicMessages)
            && budget < MIN_ANTHROPIC_THINKING_BUDGET
        {
            return Err(CoreError::Config(format!(
                "[llm].thinking_budget_tokens must be at least \
                 {MIN_ANTHROPIC_THINKING_BUDGET} for anthropic_messages"
            )));
        }
    }
    Ok(())
}

fn profile_name(profile: PolicyProfile) -> &'static str {
    match profile {
        PolicyProfile::Scout => "scout",
        PolicyProfile::Verifier => "verifier",
        PolicyProfile::Editor => "editor",
    }
}

fn key_source(
    env: &Option<String>,
    file: &Option<PathBuf>,
    command: &Option<Vec<String>>,
    home: Option<&Path>,
) -> Option<ApiKeySource> {
    if let Some(argv) = command {
        return Some(ApiKeySource::Command { argv: argv.clone() });
    }
    if let Some(path) = file {
        return Some(ApiKeySource::File {
            path: crate::expand_tilde(path, home),
        });
    }
    env.as_ref()
        .map(|name| ApiKeySource::Env { name: name.clone() })
}

/// Names the configured key source without expanding it, for a warning about being ignored.
fn key_source_name(
    env: &Option<String>,
    file: &Option<PathBuf>,
    command: &Option<Vec<String>>,
) -> Option<String> {
    if command.is_some() {
        return Some("api_key_command".to_string());
    }
    if file.is_some() {
        return Some("api_key_file".to_string());
    }
    env.as_ref().map(|_| "api_key_env".to_string())
}

fn check_endpoint(
    section: &str,
    base_url: Option<&str>,
    env: &Option<String>,
    file: &Option<PathBuf>,
    command: &Option<Vec<String>>,
) -> Result<(), CoreError> {
    if let Some(url) = base_url {
        let url = url.trim();
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err(CoreError::Config(format!(
                "{section}.base_url must start with http:// or https://"
            )));
        }
    }
    let sources = [env.is_some(), file.is_some(), command.is_some()]
        .into_iter()
        .filter(|set| *set)
        .count();
    if sources > 1 {
        return Err(CoreError::Config(format!(
            "{section}: set only one of api_key_env, api_key_file, api_key_command"
        )));
    }
    if env.as_deref().is_some_and(|name| name.trim().is_empty()) {
        return Err(CoreError::Config(format!(
            "{section}.api_key_env must not be empty"
        )));
    }
    if command.as_ref().is_some_and(|argv| argv.is_empty()) {
        return Err(CoreError::Config(format!(
            "{section}.api_key_command must name a program"
        )));
    }
    Ok(())
}

/// `[broker]`: daemon lifecycle and logging.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BrokerSettings {
    /// Seconds without sessions or clients before the daemon exits; `0` keeps it alive.
    pub idle_timeout_secs: u64,
    /// `tracing` filter for `<data_dir>/logs/broker.log` (overridden by `RUST_LOG`).
    pub log_level: String,
    /// Size at which `broker.log` rotates to `broker.log.1`.
    pub log_max_mb: u64,
}

impl Default for BrokerSettings {
    fn default() -> Self {
        Self {
            idle_timeout_secs: 300,
            log_level: "info".to_string(),
            log_max_mb: 5,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> Result<LlmConfig, toml::de::Error> {
        toml::from_str(raw)
    }

    #[test]
    fn an_empty_section_leaves_the_runner_disabled() {
        let config = LlmConfig::default();
        assert!(!config.is_enabled());
        assert!(config.resolve(PolicyProfile::Scout, None).is_none());
    }

    #[test]
    fn profiles_override_model_endpoint_and_key_source() {
        let config = parse(
            r#"
base_url = "http://127.0.0.1:4000/v1"
model = "fast"
api_key_env = "MAIN_KEY"
[profiles.editor]
model = "strong"
api_key_file = "~/.config/workbee/editor.key"
"#,
        )
        .expect("parse");
        config.validate().expect("valid");
        let home = Path::new("/home/bee");
        let scout = config
            .resolve(PolicyProfile::Scout, Some(home))
            .expect("scout");
        assert_eq!(scout.model, "fast");
        assert_eq!(
            scout.api_key,
            ApiKeySource::Env {
                name: "MAIN_KEY".to_string()
            }
        );
        let editor = config
            .resolve(PolicyProfile::Editor, Some(home))
            .expect("editor");
        assert_eq!(editor.model, "strong");
        assert_eq!(editor.base_url, "http://127.0.0.1:4000/v1");
        assert_eq!(
            editor.api_key,
            ApiKeySource::File {
                path: PathBuf::from("/home/bee/.config/workbee/editor.key")
            }
        );
    }

    #[test]
    fn ambiguous_or_malformed_settings_are_rejected() {
        let two_keys =
            parse("base_url = \"http://x\"\napi_key_env = \"A\"\napi_key_file = \"/k\"\n")
                .expect("parse");
        assert!(two_keys.validate().is_err());
        let bad_url = parse("base_url = \"localhost:4000\"\n").expect("parse");
        assert!(bad_url.validate().is_err());
        assert!(
            parse("base_ulr = \"http://x\"\n").is_err(),
            "typos must not be ignored"
        );
        assert!(parse("[profiles.admin]\nmodel = \"x\"\n").is_err());
    }

    #[test]
    fn pricing_estimates_cached_and_uncached_input_separately() {
        let pricing = LlmPricing {
            input_per_mtok: 2.0,
            output_per_mtok: 8.0,
            cache_read_per_mtok: Some(0.5),
            cache_write_per_mtok: Some(3.0),
        };
        // 1M prompt tokens = 500K uncached + 250K cache reads + 250K cache writes.
        let usd = pricing.estimate_usd(1_000_000, 250_000, 250_000, 250_000);
        assert!((usd - (1.0 + 0.125 + 0.75 + 2.0)).abs() < 1e-9, "{usd}");
    }

    #[test]
    fn missing_cache_write_price_falls_back_to_the_uncached_rate() {
        let pricing = LlmPricing {
            input_per_mtok: 2.0,
            output_per_mtok: 8.0,
            cache_read_per_mtok: Some(0.5),
            cache_write_per_mtok: None,
        };
        let usd = pricing.estimate_usd(1_000_000, 0, 500_000, 0);
        assert!((usd - 2.0).abs() < 1e-9, "{usd}");
    }

    #[test]
    fn the_default_protocol_is_openai_chat_and_needs_no_configuration() {
        let config = parse("base_url = \"http://127.0.0.1:4000/v1\"\n").expect("parse");
        config.validate().expect("valid");
        assert_eq!(config.protocol, LlmProtocol::OpenAiChat);
        assert_eq!(
            config
                .resolve(PolicyProfile::Editor, None)
                .expect("endpoint")
                .protocol,
            LlmProtocol::OpenAiChat
        );
        assert_eq!(
            serde_json::to_value(LlmProtocol::AnthropicMessages).expect("json"),
            serde_json::json!("anthropic_messages")
        );
    }

    #[test]
    fn each_profile_can_override_the_protocol_independently() {
        let config = parse(
            r#"
base_url = "https://api.example.test"
model = "shared"
protocol = "openai_chat"
[profiles.editor]
protocol = "anthropic_messages"
model = "claude-sonnet-4"
[profiles.scout]
protocol = "google_gemini"
[profiles.verifier]
protocol = "openai_responses"
"#,
        )
        .expect("parse");
        config.validate().expect("valid");
        assert_eq!(
            config.protocol_for(PolicyProfile::Editor),
            LlmProtocol::AnthropicMessages
        );
        assert_eq!(
            config.protocol_for(PolicyProfile::Scout),
            LlmProtocol::GoogleGemini
        );
        assert_eq!(
            config.protocol_for(PolicyProfile::Verifier),
            LlmProtocol::OpenAiResponses
        );
        let editor = config.resolve(PolicyProfile::Editor, None).expect("editor");
        assert_eq!(editor.protocol, LlmProtocol::AnthropicMessages);
        assert_eq!(editor.model, "claude-sonnet-4");
        assert_eq!(editor.anthropic_version, DEFAULT_ANTHROPIC_VERSION);
        assert_eq!(
            config
                .resolve(PolicyProfile::Scout, None)
                .expect("scout")
                .model,
            "shared"
        );
    }

    #[test]
    fn protocol_options_are_carried_into_the_resolved_endpoint() {
        let config = parse(
            r#"
base_url = "https://api.anthropic.com"
model = "claude-sonnet-4"
protocol = "anthropic_messages"
thinking_budget_tokens = 4096
anthropic_version = "2023-06-01"
anthropic_beta = "prompt-caching-2024-07-31"
prompt_cache_key = "workbee-prefix-v1"
prompt_cache_retention = "24h"
max_tokens = 8192
"#,
        )
        .expect("parse");
        // `prompt_cache_retention` is rejected for Anthropic, which has no such field.
        let err = config.validate().expect_err("retention is OpenAI-only");
        assert!(err.to_string().contains("prompt_cache_retention"), "{err}");

        let mut openai = parse(
            r#"
base_url = "https://api.openai.com/v1"
model = "gpt-5"
protocol = "openai_responses"
reasoning_effort = "high"
prompt_cache_key = "workbee-prefix-v1"
prompt_cache_retention = "24h"
"#,
        )
        .expect("parse");
        openai.validate().expect("valid");
        let resolved = openai
            .resolve(PolicyProfile::Scout, None)
            .expect("endpoint");
        assert_eq!(resolved.protocol, LlmProtocol::OpenAiResponses);
        assert_eq!(resolved.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(
            resolved.prompt_cache_key.as_deref(),
            Some("workbee-prefix-v1")
        );
        assert_eq!(resolved.prompt_cache_retention.as_deref(), Some("24h"));

        openai.reasoning_effort = Some("extreme".to_string());
        assert!(openai.validate().is_err(), "unknown effort is rejected");
        openai.reasoning_effort = Some("high".to_string());
        openai.protocol = LlmProtocol::AnthropicMessages;
        let err = openai.validate().expect_err("effort is OpenAI-only");
        assert!(err.to_string().contains("reasoning_effort"), "{err}");
    }

    #[test]
    fn an_option_one_configured_protocol_uses_is_accepted_in_a_mixed_setup() {
        let config = parse(
            r#"
base_url = "https://api.openai.com/v1"
model = "gpt-5"
protocol = "anthropic_messages"
prompt_cache_retention = "24h"
thinking_budget_tokens = 4096
[profiles.scout]
protocol = "openai_responses"
"#,
        )
        .expect("parse");
        config
            .validate()
            .expect("the responses profile keeps the OpenAI-only option alive");
        assert_eq!(
            config.protocol_for(PolicyProfile::Scout),
            LlmProtocol::OpenAiResponses
        );
        assert_eq!(
            config.protocol_for(PolicyProfile::Editor),
            LlmProtocol::AnthropicMessages
        );
    }

    #[test]
    fn anthropic_thinking_budgets_below_the_provider_minimum_are_rejected() {
        let config = parse(
            r#"
base_url = "https://api.anthropic.com"
model = "claude-sonnet-4"
protocol = "anthropic_messages"
thinking_budget_tokens = 512
"#,
        )
        .expect("parse");
        let err = config.validate().expect_err("512 is below the minimum");
        assert!(err.to_string().contains("1024"), "{err}");

        let gemini = parse(
            r#"
base_url = "https://generativelanguage.googleapis.com/v1beta"
model = "gemini-2.5-pro"
protocol = "google_gemini"
thinking_budget_tokens = 512
"#,
        )
        .expect("parse");
        gemini.validate().expect("Gemini has no 1024 floor");
    }

    #[test]
    fn prompt_cache_modes_default_to_auto_and_resolve_into_the_endpoint() {
        let config =
            parse("base_url = \"https://api.openai.com/v1\"\nmodel = \"gpt-5\"\n").expect("parse");
        config.validate().expect("valid");
        assert_eq!(config.prompt_cache_key_mode, PromptCacheKeyMode::Auto);
        assert_eq!(config.cache_control_mode, CacheControlMode::Auto);
        assert!(config.cache_control_mode.injects_breakpoints());

        let resolved = config
            .resolve(PolicyProfile::Editor, None)
            .expect("endpoint");
        assert_eq!(resolved.prompt_cache_key_mode, PromptCacheKeyMode::Auto);
        assert_eq!(resolved.cache_control_mode, CacheControlMode::Auto);
    }

    #[test]
    fn explicit_prompt_cache_modes_are_parsed_and_validated() {
        let config = parse(
            r#"
base_url = "https://api.openai.com/v1"
model = "gpt-5"
prompt_cache_key_mode = "off"
cache_control_mode = "off"
"#,
        )
        .expect("parse");
        config.validate().expect("valid");
        assert_eq!(config.prompt_cache_key_mode, PromptCacheKeyMode::Off);
        assert_eq!(config.cache_control_mode, CacheControlMode::Off);
        assert!(!config.cache_control_mode.injects_breakpoints());

        let anthropic = parse(
            r#"
base_url = "https://api.anthropic.com"
model = "claude-sonnet-4"
protocol = "anthropic_messages"
cache_control_mode = "anthropic_ephemeral"
"#,
        )
        .expect("parse");
        anthropic
            .validate()
            .expect("anthropic takes the breakpoints");

        let gemini = parse(
            r#"
base_url = "https://generativelanguage.googleapis.com/v1beta"
model = "gemini-2.5-pro"
protocol = "google_gemini"
cache_control_mode = "anthropic_ephemeral"
"#,
        )
        .expect("parse");
        let err = gemini
            .validate()
            .expect_err("Gemini cannot carry the blocks");
        assert!(err.to_string().contains("cache_control_mode"), "{err}");

        assert!(parse("cache_control_mode = \"ephemeral\"\n").is_err());
        assert!(parse("prompt_cache_key_mode = \"always\"\n").is_err());
    }

    #[test]
    fn auto_prompt_cache_key_is_stable_per_prefix_and_repo_root() {
        let key = auto_prompt_cache_key("blake3:aaaa", Path::new("/work/repo-a"));
        assert!(key.starts_with("workbee-"), "{key}");
        assert_eq!(
            key,
            auto_prompt_cache_key("blake3:aaaa", Path::new("/work/repo-a"))
        );
        assert_ne!(
            key,
            auto_prompt_cache_key("blake3:bbbb", Path::new("/work/repo-a"))
        );
        assert_ne!(
            key,
            auto_prompt_cache_key("blake3:aaaa", Path::new("/work/repo-b"))
        );
    }

    #[test]
    fn unknown_protocol_names_are_rejected_at_load_time() {
        assert!(parse("protocol = \"openai_legacy\"\n").is_err());
        assert!(parse("[profiles.editor]\nprotocol = \"grpc\"\n").is_err());
    }
    /// A key that is only ever assembled in the test, so no fixture holds a literal token.
    fn stored_key() -> String {
        ["gw", "-test-", "0123456789", "abcdef"].concat()
    }

    fn other_stored_key() -> String {
        ["gw", "-other-", "fedcba98", "76543210"].concat()
    }

    fn masked(key: &str) -> String {
        let prefix: String = key.chars().take(4).collect();
        format!("{prefix}\u{2026}<masked, {} chars>", key.chars().count())
    }

    fn llm_with_key(key: &str, base_url: &str) -> LlmConfig {
        toml::from_str(&format!(
            "base_url = \"{base_url}\"\nmodel = \"group/workbee\"\napi_key = \"{key}\"\n"
        ))
        .expect("parse")
    }

    #[test]
    fn a_stored_key_is_used_and_an_exported_key_still_wins() {
        let key = stored_key();
        let config = llm_with_key(&key, "http://127.0.0.1:3425/v1");
        config
            .validate()
            .expect("a stored key is a valid configuration");
        let endpoint = config
            .resolve(PolicyProfile::Scout, None)
            .expect("endpoint");
        assert_eq!(
            endpoint.api_key,
            ApiKeySource::EnvThenStored {
                env: "WORKBEE_LLM_API_KEY".to_string(),
                key: PlaintextApiKey::new(key.clone()),
            },
            "the exported variable is read first, the stored key answers when it is unset"
        );
        assert_eq!(
            endpoint.api_key.describe(),
            format!("env:WORKBEE_LLM_API_KEY|config:{}", masked(&key))
        );
        assert!(
            config.api_key_warnings().is_empty(),
            "a loopback gateway is fine"
        );
    }

    #[test]
    fn a_stored_key_beats_a_named_source_without_failing_the_load() {
        let key = stored_key();
        let config = parse(&format!(
            "base_url = \"http://127.0.0.1:3425/v1\"\napi_key = \"{key}\"\n\
             api_key_file = \"/home/bee/.config/workbee/magpie.key\"\n"
        ))
        .expect("parse");
        config
            .validate()
            .expect("Magpie cannot delete an existing key file, so this must load");
        let endpoint = config
            .resolve(PolicyProfile::Scout, Some(Path::new("/home/bee")))
            .expect("endpoint");
        assert_eq!(
            endpoint.api_key,
            ApiKeySource::EnvThenStored {
                env: "WORKBEE_LLM_API_KEY".to_string(),
                key: PlaintextApiKey::new(key.clone()),
            },
            "the stored key wins; the named source is ignored"
        );
        let warnings = config.api_key_warnings();
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("api_key_file")
                    && warning.contains("stored key wins")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().all(|warning| !warning.contains(&key)),
            "a warning must never reprint the key: {warnings:?}"
        );
    }

    #[test]
    fn without_a_stored_key_every_source_resolves_as_before() {
        let env = parse("base_url = \"http://127.0.0.1:4000/v1\"\n").expect("parse");
        assert_eq!(
            env.resolve(PolicyProfile::Scout, None)
                .expect("endpoint")
                .api_key,
            ApiKeySource::Env {
                name: "WORKBEE_LLM_API_KEY".to_string()
            }
        );
        let named = parse("base_url = \"http://127.0.0.1:4000/v1\"\napi_key_env = \"MAIN_KEY\"\n")
            .expect("parse");
        assert_eq!(
            named
                .resolve(PolicyProfile::Scout, None)
                .expect("endpoint")
                .api_key,
            ApiKeySource::Env {
                name: "MAIN_KEY".to_string()
            }
        );
        assert!(named.api_key_warnings().is_empty(), "nothing to warn about");
    }

    #[test]
    fn an_empty_stored_key_is_ignored_and_reported() {
        let config = parse(
            "base_url = \"http://127.0.0.1:4000/v1\"\napi_key = \"   \"\napi_key_env = \"MAIN_KEY\"\n",
        )
        .expect("parse");
        config.validate().expect("valid");
        assert_eq!(
            config
                .resolve(PolicyProfile::Scout, None)
                .expect("endpoint")
                .api_key,
            ApiKeySource::Env {
                name: "MAIN_KEY".to_string()
            },
            "whitespace never authenticates, so the named source is used"
        );
        let warnings = config.api_key_warnings();
        assert!(
            warnings.iter().any(|warning| warning.contains("empty")),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_stored_key_sent_to_a_remote_endpoint_is_reported() {
        let key = stored_key();
        let remote = llm_with_key(&key, "https://api.example.test/v1");
        let warnings = remote.api_key_warnings();
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("not loopback")),
            "{warnings:?}"
        );
        assert!(warnings.iter().all(|warning| !warning.contains(&key)));

        let local = llm_with_key(&key, "http://127.0.0.1:3425/v1");
        assert!(
            local.api_key_warnings().is_empty(),
            "a local gateway keeps the key on this machine: {:?}",
            local.api_key_warnings()
        );
    }

    #[test]
    fn profiles_may_carry_their_own_stored_key() {
        let (main, editor_key) = (stored_key(), other_stored_key());
        let config = parse(&format!(
            "base_url = \"http://127.0.0.1:3425/v1\"\napi_key = \"{main}\"\n\
             [profiles.editor]\napi_key = \"{editor_key}\"\n"
        ))
        .expect("parse");
        config.validate().expect("valid");
        assert_eq!(
            config
                .resolve(PolicyProfile::Editor, None)
                .expect("endpoint")
                .api_key,
            ApiKeySource::EnvThenStored {
                env: "WORKBEE_LLM_API_KEY".to_string(),
                key: PlaintextApiKey::new(editor_key.clone()),
            }
        );
        assert_eq!(
            config
                .resolve(PolicyProfile::Scout, None)
                .expect("endpoint")
                .api_key
                .describe(),
            format!("env:WORKBEE_LLM_API_KEY|config:{}", masked(&main))
        );
    }

    #[test]
    fn no_rendering_of_the_configuration_carries_the_key() {
        let (main, editor_key) = (stored_key(), other_stored_key());
        let config = parse(&format!(
            "base_url = \"http://127.0.0.1:3425/v1\"\napi_key = \"{main}\"\n\
             [profiles.editor]\napi_key = \"{editor_key}\"\n"
        ))
        .expect("parse");
        assert!(!format!("{config:?}").contains(&main), "Debug must mask it");
        assert!(!format!("{config:?}").contains(&editor_key));
        let redacted = format!("{:?}", config.redacted());
        assert!(!redacted.contains(&main), "{redacted}");
        assert!(!redacted.contains(&editor_key), "{redacted}");
        assert!(
            redacted.contains("<masked, "),
            "the masked form must still say how long the key is: {redacted}"
        );
        for warning in config.api_key_warnings() {
            assert!(!warning.contains(&main), "{warning}");
        }
        assert!(
            !config
                .resolve(PolicyProfile::Scout, None)
                .expect("endpoint")
                .api_key
                .describe()
                .contains(&main)
        );
        // Redacting twice changes nothing, so a view that is already safe may be redacted again.
        assert_eq!(
            config.redacted().redacted().api_key,
            config.redacted().api_key
        );
    }

    #[test]
    fn the_stored_key_is_never_serialized_by_an_endpoint() {
        let key = stored_key();
        let config = llm_with_key(&key, "http://127.0.0.1:3425/v1");
        let endpoint = config
            .resolve(PolicyProfile::Scout, None)
            .expect("endpoint");
        let json = serde_json::to_string(&endpoint).expect("json");
        assert!(!json.contains(&key), "{json}");
    }

    #[test]
    fn only_loopback_hosts_are_recognized_as_local() {
        assert!(is_loopback_base_url("http://127.0.0.1:3425/v1"));
        assert!(is_loopback_base_url("http://127.1.2.3/v1"));
        assert!(is_loopback_base_url("http://localhost:4000"));
        assert!(is_loopback_base_url("http://[::1]:4000/v1"));
        assert!(is_loopback_base_url("https://user@LOCALHOST/v1"));
        assert!(!is_loopback_base_url("https://api.example.test/v1"));
        assert!(!is_loopback_base_url("http://192.168.1.10:3425/v1"));
        assert!(!is_loopback_base_url("not a url"));
    }

    #[test]
    fn a_profile_named_source_keeps_its_layer_when_a_global_key_exists() {
        let key = stored_key();
        let config = parse(&format!(
            "base_url = \"http://127.0.0.1:3425/v1\"\napi_key = \"{key}\"\n\
             [profiles.editor]\napi_key_env = \"EDITOR_ONLY_KEY\"\n"
        ))
        .expect("parse");
        config.validate().expect("valid");
        assert_eq!(
            config
                .resolve(PolicyProfile::Editor, None)
                .expect("endpoint")
                .api_key,
            ApiKeySource::Env {
                name: "EDITOR_ONLY_KEY".to_string()
            },
            "the profile's own named source outranks the global stored key"
        );
        assert_eq!(
            config
                .resolve(PolicyProfile::Scout, None)
                .expect("endpoint")
                .api_key,
            ApiKeySource::EnvThenStored {
                env: "WORKBEE_LLM_API_KEY".to_string(),
                key: PlaintextApiKey::new(key),
            },
            "profiles without an override still use the global key"
        );
        assert!(
            config.api_key_warnings().is_empty(),
            "no warning may claim the global key is a profile field: {:?}",
            config.api_key_warnings()
        );
    }

    #[test]
    fn an_empty_profile_key_falls_through_to_the_global_key() {
        let key = stored_key();
        let config = parse(&format!(
            "base_url = \"http://127.0.0.1:3425/v1\"\napi_key = \"{key}\"\n\
             [profiles.editor]\napi_key = \"\"\n"
        ))
        .expect("parse");
        config.validate().expect("valid");
        assert_eq!(
            config
                .resolve(PolicyProfile::Editor, None)
                .expect("endpoint")
                .api_key,
            ApiKeySource::EnvThenStored {
                env: "WORKBEE_LLM_API_KEY".to_string(),
                key: PlaintextApiKey::new(key.clone()),
            },
            "an empty profile key is unset and the global key is used"
        );
        let warnings = config.api_key_warnings();
        assert!(
            warnings.iter().any(|warning| {
                warning.contains("[llm.profiles.editor] api_key")
                    && warning.contains("empty")
                    && warning.contains("ignored")
                    && warning.contains("[llm] api_key")
            }),
            "the warning must name both sections: {warnings:?}"
        );
        assert!(warnings.iter().all(|warning| !warning.contains(&key)));
    }

    #[test]
    fn an_ignored_source_is_reported_at_its_own_section() {
        let key = stored_key();
        let config = parse(&format!(
            "base_url = \"http://127.0.0.1:3425/v1\"\napi_key_env = \"GLOBAL_KEY\"\n\
             [profiles.editor]\napi_key = \"{key}\"\n"
        ))
        .expect("parse");
        config.validate().expect("valid");
        let warnings = config.api_key_warnings();
        assert!(
            warnings.iter().any(|warning| {
                warning.contains("[llm] api_key_env")
                    && warning.contains("ignored")
                    && warning.contains("[llm.profiles.editor] api_key")
            }),
            "the global field must be named as such: {warnings:?}"
        );
        assert!(warnings.iter().all(|warning| !warning.contains(&key)));
    }

    #[test]
    fn a_key_containing_the_mask_marker_is_still_masked() {
        let secret = "abc<masked, 5 chars>SECRETTAIL";
        let key = PlaintextApiKey::new(secret);
        let rendered = key.masked();
        assert!(!rendered.contains("SECRETTAIL"), "{rendered}");
        assert_ne!(rendered, secret);
        assert_eq!(rendered, masked(secret));
        assert_eq!(
            key.masked_key().masked(),
            rendered,
            "masking stays idempotent"
        );

        let marker_tail = PlaintextApiKey::new("prefix-tail<masked, 3 chars>");
        assert!(!marker_tail.masked().contains("prefix-tail"));
    }

    #[test]
    fn a_masked_key_keeps_only_a_prefix_and_the_length() {
        let long = PlaintextApiKey::new(stored_key());
        assert_eq!(long.masked(), masked(&stored_key()));
        let short = PlaintextApiKey::new("shortkey");
        assert_eq!(short.masked(), "<masked, 8 chars>");
        assert_eq!(short.masked_key().masked(), short.masked());
        assert_eq!(
            long.masked_key().masked(),
            long.masked(),
            "masking is idempotent"
        );
        assert!(format!("{long:?}").contains("masked"), "Debug masks");
        assert!(!format!("{long:?}").contains("0123456789abcdef"));
    }
}
