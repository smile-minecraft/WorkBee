//! `[llm]` and `[broker]` sections of `config.toml`.
//!
//! The LLM endpoint used to live only in `WORKBEE_LLM_*` environment variables read by the broker
//! daemon. Because one daemon serves every client and inherits the environment of whichever
//! client happened to start it, two registrations with different variables silently shared the
//! first one's endpoint. The endpoint is now part of `config.toml`, which every process reads the
//! same way; the variables remain as explicit overrides and are folded in at load time.
//!
//! The API key itself is never stored in the configuration. `[llm]` names where to read it from:
//! an environment variable (default `WORKBEE_LLM_API_KEY`), a `0600` file, or a command such as a
//! keychain lookup.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::PolicyProfile;
use crate::error::CoreError;

/// Environment variable overriding `[llm] base_url`.
pub const ENV_WORKBEE_LLM_BASE_URL: &str = "WORKBEE_LLM_BASE_URL";
/// Environment variable overriding `[llm] model`.
pub const ENV_WORKBEE_LLM_MODEL: &str = "WORKBEE_LLM_MODEL";
/// Default environment variable holding the API key.
pub const ENV_WORKBEE_LLM_API_KEY: &str = "WORKBEE_LLM_API_KEY";
/// Model used when `[llm] model` is absent.
pub const DEFAULT_LLM_MODEL: &str = "workbee-local";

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
}

impl ApiKeySource {
    /// Short, secret-free description for diagnostics (`env:NAME`, `file:/p`, `command:prog`).
    pub fn describe(&self) -> String {
        match self {
            Self::Env { name } => format!("env:{name}"),
            Self::File { path } => format!("file:{}", path.display()),
            Self::Command { argv } => {
                format!("command:{}", argv.first().map(String::as_str).unwrap_or(""))
            }
        }
    }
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
}

impl LlmPricing {
    /// Estimated USD cost of one usage record.
    pub fn estimate_usd(&self, input: u64, cache_read: u64, output: u64) -> f64 {
        let uncached = input.saturating_sub(cache_read) as f64;
        let cached_rate = self.cache_read_per_mtok.unwrap_or(self.input_per_mtok);
        (uncached * self.input_per_mtok
            + cache_read as f64 * cached_rate
            + output as f64 * self.output_per_mtok)
            / 1_000_000.0
    }
}

/// Endpoint fields a `[llm.profiles.<profile>]` table may replace.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LlmEndpointOverride {
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key_env: Option<String>,
    pub api_key_file: Option<PathBuf>,
    pub api_key_command: Option<Vec<String>>,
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

/// `[llm]`: the OpenAI-compatible endpoint the Agent Loop talks to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LlmConfig {
    /// Base URL without `/chat/completions`. Absent means no runner: sessions report
    /// `runner_unavailable` instead of pretending to run.
    pub base_url: Option<String>,
    /// Model sent with every request unless a session or profile overrides it.
    pub model: String,
    /// Environment variable holding the key (default `WORKBEE_LLM_API_KEY`).
    pub api_key_env: Option<String>,
    /// File whose first line is the key. Mutually exclusive with the other key sources.
    pub api_key_file: Option<PathBuf>,
    /// Command (argv, no shell) whose first stdout line is the key.
    pub api_key_command: Option<Vec<String>>,
    /// Fail a request instead of sending it unauthenticated when no key is found.
    pub require_api_key: bool,
    /// Optional `max_tokens` sent with every request.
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
    /// Per-profile endpoint routing.
    pub profiles: LlmProfiles,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            base_url: None,
            model: DEFAULT_LLM_MODEL.to_string(),
            api_key_env: None,
            api_key_file: None,
            api_key_command: None,
            require_api_key: false,
            max_tokens: None,
            connect_timeout_secs: 10,
            stream_idle_timeout_secs: 120,
            max_retries: 2,
            retry_backoff_ms: 500,
            pricing: None,
            profiles: LlmProfiles::default(),
        }
    }
}

/// Fully resolved endpoint for one profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedLlmEndpoint {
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
        let api_key = over
            .and_then(|o| key_source(&o.api_key_env, &o.api_key_file, &o.api_key_command, home))
            .or_else(|| {
                key_source(
                    &self.api_key_env,
                    &self.api_key_file,
                    &self.api_key_command,
                    home,
                )
            })
            .unwrap_or_else(|| ApiKeySource::Env {
                name: ENV_WORKBEE_LLM_API_KEY.to_string(),
            });
        Some(ResolvedLlmEndpoint {
            base_url,
            model,
            api_key,
            require_api_key: self.require_api_key,
            max_tokens: self.max_tokens,
            connect_timeout_secs: self.connect_timeout_secs.max(1),
            stream_idle_timeout_secs: self.stream_idle_timeout_secs.max(1),
            max_retries: self.max_retries,
            retry_backoff_ms: self.retry_backoff_ms,
            pricing: over.and_then(|o| o.pricing).or(self.pricing),
        })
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
        };
        let usd = pricing.estimate_usd(1_000_000, 500_000, 250_000);
        assert!((usd - (1.0 + 0.25 + 2.0)).abs() < 1e-9, "{usd}");
    }
}
