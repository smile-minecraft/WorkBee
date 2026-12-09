//! Downstream MCP servers that the operator allows inside the Code Mode sandbox (`[mcp]`).
//!
//! This table is the only way a worker can reach a downstream MCP server. ACP clients'
//! `mcpServers`, `bee_spawn` arguments, and prompt directives cannot add one: the set of servers
//! is decided by whoever owns the local `config.toml`.
//!
//! ```toml
//! [mcp.servers.docs]
//! command = "/usr/local/bin/docs-mcp"
//! args = ["--stdio"]
//! env = { DOCS_REGION = "eu" }
//! env_passthrough = ["DOCS_TOKEN"]
//! profiles = ["scout", "editor"]
//! editor_allow = ["lookup", "publish"]
//! connect_timeout_secs = 10
//!
//! [mcp.servers.docs.tools]
//! lookup = "read_only"
//! publish = "mutating"
//!
//! [mcp.servers.remote]
//! url = "https://mcp.example.test/mcp"
//! headers = { X-Api-Key = "never-printed" }
//! # Sent as a header with the variable's own name, e.g. `MCP_TOKEN: <value>`.
//! headers_env_passthrough = ["MCP_TOKEN"]
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::PolicyProfile;
use crate::error::CoreError;
use crate::policy::McpToolKind;

/// Upper bound for `connect_timeout_secs`.
pub const MAX_MCP_CONNECT_TIMEOUT_SECS: u64 = 60;

/// Default `connect_timeout_secs` when a server does not set one.
pub const DEFAULT_MCP_CONNECT_TIMEOUT_SECS: u64 = 10;

/// Host environment variables every downstream server receives. Everything else is cleared.
pub const MCP_BASE_ENV: [&str; 3] = ["PATH", "HOME", "TMPDIR"];

/// `[mcp]` table.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpConfig {
    /// Servers keyed by the name exposed to scripts as `mcp.<name>.*`.
    pub servers: BTreeMap<String, McpServerConfig>,
    /// Overrides for servers imported from Magpie's `managed/mcp.json`.
    ///
    /// A policy named `x` only ever changes a server that came from the managed file. A local
    /// `[mcp.servers.x]` wins over the managed server, so `[mcp.policy.x]` has no effect on it.
    #[serde(default)]
    pub policy: BTreeMap<String, McpPolicyConfig>,
}

/// One `[mcp.policy.<name>]` entry: overrides for a managed server of the same name.
///
/// Every field is optional. Omitted fields keep the safe managed defaults (scout and verifier
/// only, no editor tools, no environment passthrough, default connect timeout).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpPolicyConfig {
    /// Profiles that may connect. Omitted keeps the managed default.
    pub profiles: Option<Vec<PolicyProfile>>,
    /// Per-tool classification; omitted keeps MCP annotations.
    pub tools: BTreeMap<String, McpToolKind>,
    /// Tools an `editor` session may call.
    pub editor_allow: Vec<String>,
    /// Whether an `editor` session may call every tool.
    pub editor_allow_all: bool,
    /// Host variables copied into the managed server.
    pub env_passthrough: Vec<String>,
    /// Host variables forwarded as same-named HTTP headers of a managed HTTP server.
    pub headers_env_passthrough: Vec<String>,
    /// Omitted keeps [`DEFAULT_MCP_CONNECT_TIMEOUT_SECS`].
    pub connect_timeout_secs: Option<u64>,
}

/// One `[mcp.servers.<name>]` entry.
///
/// Exactly one transport is configured: a stdio `command`, or an HTTP `url`. Both values are
/// optional at the type level so serde can report a single clear error when a table sets neither
/// or both. [`McpServerConfig::validate`] enforces that invariant after deserialization.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    /// Executable path or command name resolved through `PATH` (stdio transport).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// Literal environment variables set for the server.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Names of broker environment variables copied to the server when they are set.
    #[serde(default)]
    pub env_passthrough: Vec<String>,
    /// Streamable HTTP endpoint (HTTP transport).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Literal HTTP headers sent with every request.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Names of broker environment variables forwarded, when set, as HTTP headers of the same
    /// name. Use `headers` for a fixed header name such as `Authorization`.
    #[serde(default)]
    pub headers_env_passthrough: Vec<String>,
    /// Profiles whose sessions connect to this server. Omitted means every profile.
    #[serde(default)]
    pub profiles: Option<Vec<PolicyProfile>>,
    /// Per-tool classification. Unlisted tools fall back to MCP annotations, then `mutating`.
    #[serde(default)]
    pub tools: BTreeMap<String, McpToolKind>,
    /// Tools an `editor` session may call. Include `"*"` (or set `editor_allow_all = true`) to
    /// allow every tool on this server; otherwise `editor` sees only listed tools.
    #[serde(default)]
    pub editor_allow: Vec<String>,
    /// When `true`, an `editor` session may call every tool exposed by this server.
    #[serde(default)]
    pub editor_allow_all: bool,
    #[serde(default = "default_connect_timeout_secs")]
    pub connect_timeout_secs: u64,
}

fn default_connect_timeout_secs() -> u64 {
    DEFAULT_MCP_CONNECT_TIMEOUT_SECS
}

fn mask_value(value: &str) -> String {
    format!("<masked, {} chars>", value.chars().count())
}

fn masked_map(values: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    values
        .iter()
        .map(|(key, value)| (key.clone(), mask_value(value)))
        .collect()
}

/// `Debug` is a diagnostic surface too: env and header values may be tokens written by Magpie,
/// so they are masked here rather than relying on every caller to remember `redacted()`.
impl fmt::Debug for McpServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let printable_url = self.url.as_deref().map(|url| match Url::parse(url) {
            Ok(parsed) if parsed.username().is_empty() && parsed.password().is_none() => url,
            _ => "<unprintable url>",
        });
        f.debug_struct("McpServerConfig")
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env", &masked_map(&self.env))
            .field("env_passthrough", &self.env_passthrough)
            .field("url", &printable_url)
            .field("headers", &masked_map(&self.headers))
            .field("headers_env_passthrough", &self.headers_env_passthrough)
            .field("profiles", &self.profiles)
            .field("tools", &self.tools)
            .field("editor_allow", &self.editor_allow)
            .field("editor_allow_all", &self.editor_allow_all)
            .field("connect_timeout_secs", &self.connect_timeout_secs)
            .finish()
    }
}

impl McpServerConfig {
    /// Builds a stdio server entry with safe defaults.
    pub fn stdio(command: impl Into<String>) -> Self {
        Self {
            command: Some(command.into()),
            url: None,
            ..Self::default()
        }
    }

    /// Builds a streamable HTTP server entry with safe defaults.
    pub fn http(url: impl Into<String>) -> Self {
        Self {
            url: Some(url.into()),
            command: None,
            ..Self::default()
        }
    }

    /// Returns `true` when this entry uses the streamable HTTP transport.
    pub fn is_http(&self) -> bool {
        self.url
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty())
    }

    /// Returns `true` when sessions running as `profile` should connect to this server.
    pub fn serves(&self, profile: PolicyProfile) -> bool {
        self.profiles
            .as_ref()
            .is_none_or(|profiles| profiles.contains(&profile))
    }

    /// Copy of this server with `env` and `headers` values replaced by length-only masks.
    pub fn redacted(&self) -> Self {
        let mut redacted = self.clone();
        for value in redacted.env.values_mut() {
            *value = mask_value(value);
        }
        for value in redacted.headers.values_mut() {
            *value = mask_value(value);
        }
        redacted
    }
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            env_passthrough: Vec::new(),
            url: None,
            headers: BTreeMap::new(),
            headers_env_passthrough: Vec::new(),
            profiles: None,
            tools: BTreeMap::new(),
            editor_allow: Vec::new(),
            editor_allow_all: false,
            connect_timeout_secs: DEFAULT_MCP_CONNECT_TIMEOUT_SECS,
        }
    }
}

impl McpConfig {
    /// Copy of this configuration with downstream `env` and `headers` values replaced by
    /// length-only masks.
    ///
    /// Diagnostics can still show which variable or header is set, but never its literal value,
    /// which may be a token written by Magpie into `managed/mcp.json`.
    pub fn redacted(&self) -> Self {
        let mut redacted = self.clone();
        for server in redacted.servers.values_mut() {
            *server = server.redacted();
        }
        redacted
    }

    /// Servers that a session running as `profile` connects to, in name order.
    pub fn servers_for(
        &self,
        profile: PolicyProfile,
    ) -> impl Iterator<Item = (&String, &McpServerConfig)> {
        self.servers
            .iter()
            .filter(move |(_, server)| server.serves(profile))
    }

    /// `"<server>.<tool>"` (or `"<server>.*"`) names an `editor` session may call, for
    /// `PolicyConfig::mcp_allowlist`.
    pub fn editor_allowlist(&self) -> BTreeSet<String> {
        let mut allowed = BTreeSet::new();
        for (name, server) in self.servers_for(PolicyProfile::Editor) {
            if server.editor_allow_all || server.editor_allow.iter().any(|t| t.trim() == "*") {
                allowed.insert(format!("{name}.*"));
            } else {
                for tool in &server.editor_allow {
                    allowed.insert(format!("{name}.{tool}"));
                }
            }
        }
        allowed
    }

    pub(crate) fn validate(&self) -> Result<(), CoreError> {
        for (name, server) in &self.servers {
            if !is_valid_server_name(name) {
                return Err(invalid(format!(
                    "[mcp.servers.{name}] name must match [A-Za-z_][A-Za-z0-9_]{{0,63}}"
                )));
            }
            server.validate(name)?;
        }
        self.validate_policy()
    }

    /// Policy rules are checked before managed import so an operator's explicit profile list is
    /// reported against `[mcp.policy.<name>]`, not against the derived server.
    pub(crate) fn validate_policy(&self) -> Result<(), CoreError> {
        for (name, policy) in &self.policy {
            if !is_valid_server_name(name) {
                return Err(invalid(format!(
                    "[mcp.policy.{name}] name must match [A-Za-z_][A-Za-z0-9_]{{0,63}}"
                )));
            }
            policy.validate(name)?;
        }
        Ok(())
    }
}

impl McpPolicyConfig {
    fn validate(&self, name: &str) -> Result<(), CoreError> {
        let at = |field: &str| format!("[mcp.policy.{name}].{field}");
        if let Some(timeout) = self.connect_timeout_secs
            && (timeout == 0 || timeout > MAX_MCP_CONNECT_TIMEOUT_SECS)
        {
            return Err(invalid(format!(
                "{} must be between 1 and {MAX_MCP_CONNECT_TIMEOUT_SECS}",
                at("connect_timeout_secs")
            )));
        }
        if self.profiles.as_ref().is_some_and(Vec::is_empty) {
            return Err(invalid(format!(
                "{} must list at least one profile",
                at("profiles")
            )));
        }
        if self
            .profiles
            .as_ref()
            .is_some_and(|profiles| !profiles.contains(&PolicyProfile::Editor))
            && (!self.editor_allow.is_empty() || self.editor_allow_all)
        {
            return Err(invalid(format!(
                "{} is set but `{}` excludes editor",
                at("editor_allow"),
                at("profiles")
            )));
        }
        for key in self
            .env_passthrough
            .iter()
            .chain(&self.headers_env_passthrough)
        {
            if !is_env_name(key) {
                return Err(invalid(format!(
                    "{} has invalid variable name '{key}'",
                    at("env_passthrough")
                )));
            }
        }
        for tool in self.tools.keys().chain(&self.editor_allow) {
            if tool.trim().is_empty() || tool.chars().any(char::is_control) {
                return Err(invalid(format!("{} has an invalid tool name", at("tools"))));
            }
        }
        Ok(())
    }
}

impl McpServerConfig {
    fn validate(&self, name: &str) -> Result<(), CoreError> {
        let at = |field: &str| format!("[mcp.servers.{name}].{field}");
        let has_command = self
            .command
            .as_deref()
            .is_some_and(|command| !command.trim().is_empty());
        let has_url = self.is_http();
        match (has_command, has_url) {
            (true, true) => {
                return Err(invalid(format!(
                    "{} must set either `command` or `url`, not both",
                    at("transport")
                )));
            }
            (false, false) => {
                return Err(invalid(format!(
                    "{} must set either `command` or `url`",
                    at("transport")
                )));
            }
            _ => {}
        }
        if self.connect_timeout_secs == 0
            || self.connect_timeout_secs > MAX_MCP_CONNECT_TIMEOUT_SECS
        {
            return Err(invalid(format!(
                "{} must be between 1 and {MAX_MCP_CONNECT_TIMEOUT_SECS}",
                at("connect_timeout_secs")
            )));
        }
        if self.profiles.as_ref().is_some_and(Vec::is_empty) {
            return Err(invalid(format!(
                "{} must list at least one profile; remove the server to disable it",
                at("profiles")
            )));
        }
        if has_command {
            for key in self.env.keys().chain(&self.env_passthrough) {
                if !is_env_name(key) {
                    return Err(invalid(format!(
                        "{} has invalid variable name '{key}'",
                        at("env")
                    )));
                }
            }
        } else {
            let url = self.url.as_deref().expect("validated transport");
            validate_http_url(url).map_err(|reason| invalid(format!("{} {reason}", at("url"))))?;
            for (header, value) in &self.headers {
                if !is_valid_http_header(header, value) {
                    return Err(invalid(format!(
                        "{} has an invalid header name or value",
                        at("headers")
                    )));
                }
            }
            for key in &self.headers_env_passthrough {
                if !is_env_name(key) {
                    return Err(invalid(format!(
                        "{} has invalid variable name '{key}'",
                        at("headers_env_passthrough")
                    )));
                }
            }
        }
        for tool in self.tools.keys().chain(&self.editor_allow) {
            if tool.trim().is_empty() || tool.chars().any(char::is_control) {
                return Err(invalid(format!("{} has an invalid tool name", at("tools"))));
            }
        }
        if (!self.editor_allow.is_empty() || self.editor_allow_all)
            && !self.serves(PolicyProfile::Editor)
        {
            return Err(invalid(format!(
                "{} is set but `profiles` excludes editor",
                at("editor_allow")
            )));
        }
        Ok(())
    }
}

fn invalid(message: String) -> CoreError {
    CoreError::Config(message)
}

/// Whether `name` is safe to expose as the `mcp.<name>.*` script namespace.
pub fn is_valid_server_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && name.len() <= 64
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub(crate) fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Rejects anything that would make an MCP endpoint unsafe to contact.
///
/// The reason strings are deliberately generic: a malformed URL may contain a token in its
/// userinfo and must never be echoed into a configuration error or a log line.
pub(crate) fn validate_http_url(url: &str) -> Result<(), &'static str> {
    let parsed = Url::parse(url).map_err(|_| "must be a valid absolute http(s) URL")?;
    match parsed.scheme() {
        "http" | "https" => {}
        _ => return Err("must use http or https"),
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("must not contain credentials");
    }
    let host = parsed.host().ok_or("must have a host")?;
    let loopback = match host {
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
        url::Host::Domain(domain) => {
            domain.eq_ignore_ascii_case("localhost")
                || domain.to_ascii_lowercase().ends_with(".localhost")
        }
    };
    if parsed.scheme() == "http" && !loopback {
        return Err("must use https for non-loopback hosts");
    }
    Ok(())
}

/// HTTP token and field-value rules, strict enough that a value cannot inject another header.
pub fn is_valid_http_header(name: &str, value: &str) -> bool {
    let mut chars = name.chars();
    let valid_name = chars.next().is_some()
        && chars.all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(
                    c,
                    '!' | '#'
                        | '$'
                        | '%'
                        | '&'
                        | '\''
                        | '*'
                        | '+'
                        | '-'
                        | '.'
                        | '^'
                        | '_'
                        | '`'
                        | '|'
                        | '~'
                )
        });
    valid_name && !value.is_empty() && value.chars().all(|c| c.is_ascii() && !c.is_control())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> Result<McpConfig, CoreError> {
        let config: McpConfig =
            toml::from_str(raw).map_err(|err| CoreError::Config(err.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    #[test]
    fn parses_a_full_server_entry() {
        let config = parse(
            r#"
            [servers.docs]
            command = "docs-mcp"
            args = ["--stdio"]
            env = { DOCS_REGION = "eu" }
            env_passthrough = ["DOCS_TOKEN"]
            profiles = ["scout", "editor"]
            editor_allow = ["publish"]
            [servers.docs.tools]
            lookup = "read_only"
            publish = "mutating"
            check = "verification"
            "#,
        )
        .expect("valid");
        let docs = &config.servers["docs"];
        assert_eq!(docs.connect_timeout_secs, DEFAULT_MCP_CONNECT_TIMEOUT_SECS);
        assert_eq!(docs.tools["lookup"], McpToolKind::ReadOnly);
        assert_eq!(docs.tools["check"], McpToolKind::Verification);
        assert!(docs.serves(PolicyProfile::Scout));
        assert!(!docs.serves(PolicyProfile::Verifier));
        assert_eq!(
            config.editor_allowlist(),
            BTreeSet::from(["docs.publish".to_string()])
        );
    }

    #[test]
    fn omitted_profiles_serve_every_profile() {
        let config = parse("[servers.a]\ncommand = \"x\"").expect("valid");
        for profile in PolicyProfile::ALL {
            assert_eq!(config.servers_for(profile).count(), 1);
        }
        assert!(config.editor_allowlist().is_empty());
    }

    #[test]
    fn rejects_invalid_entries() {
        let cases = [
            ("[servers.\"bad-name\"]\ncommand = \"x\"", "name must match"),
            ("[servers.a]\ncommand = \"  \"", "command"),
            (
                "[servers.a]\ncommand = \"x\"\nconnect_timeout_secs = 0",
                "connect_timeout",
            ),
            (
                "[servers.a]\ncommand = \"x\"\nconnect_timeout_secs = 61",
                "connect_timeout",
            ),
            ("[servers.a]\ncommand = \"x\"\nprofiles = []", "profiles"),
            (
                "[servers.a]\ncommand = \"x\"\nenv_passthrough = [\"A-B\"]",
                "variable name",
            ),
            (
                "[servers.a]\ncommand = \"x\"\nenv = { \"1X\" = \"v\" }",
                "variable name",
            ),
            (
                "[servers.a]\ncommand = \"x\"\nprofiles = [\"scout\"]\neditor_allow = [\"t\"]",
                "excludes editor",
            ),
            (
                "[servers.a]\ncommand = \"x\"\n[servers.a.tools]\nt = \"admin\"",
                "unknown variant",
            ),
            (
                "[servers.a]\ncommand = \"x\"\nurl = \"https://example.test/mcp\"",
                "not both",
            ),
            ("[servers.a]\nurl = \"\"", "must set either"),
            (
                "[servers.a]\nurl = \"http://example.test/mcp\"",
                "must use https",
            ),
            (
                "[servers.a]\nurl = \"https://user:abc123@example.test/mcp\"",
                "must not contain credentials",
            ),
            (
                "[servers.a]\nurl = \"ftp://example.test/mcp\"",
                "must use http or https",
            ),
            (
                "[servers.a]\nurl = \"https://example.test/mcp\"\nheaders = { BAD = \"a\\nb\" }",
                "invalid header",
            ),
            (
                "[servers.a]\nurl = \"https://example.test/mcp\"\nheaders_env_passthrough = [\"BAD-KEY\"]",
                "variable name",
            ),
        ];
        for (raw, needle) in cases {
            let err = parse(raw).expect_err(raw).to_string();
            assert!(err.contains(needle), "{raw}: {err}");
        }
    }

    #[test]
    fn parses_a_streamable_http_server_entry() {
        let config = parse(
            r#"
            [servers.docs]
            url = "https://mcp.example.test/mcp"
            headers = { X-Api-Key = "literal-token" }
            headers_env_passthrough = ["MCP_BEARER"]
            profiles = ["scout", "verifier"]
            "#,
        )
        .expect("valid http server");
        let docs = &config.servers["docs"];
        assert!(docs.is_http());
        assert_eq!(docs.command, None);
        assert_eq!(docs.url.as_deref(), Some("https://mcp.example.test/mcp"));
        assert_eq!(docs.headers["X-Api-Key"], "literal-token");
        assert_eq!(docs.headers_env_passthrough, vec!["MCP_BEARER"]);
        assert!(docs.serves(PolicyProfile::Scout));
        assert!(!docs.serves(PolicyProfile::Editor));
    }

    #[test]
    fn loopback_http_urls_are_allowed() {
        for url in [
            "http://localhost:3000/mcp",
            "http://127.0.0.1:3000/mcp",
            "http://[::1]:3000/mcp",
            "http://dev.localhost/mcp",
        ] {
            parse(&format!("[servers.a]\nurl = \"{url}\""))
                .unwrap_or_else(|err| panic!("{url} must be accepted: {err}"));
        }
    }

    #[test]
    fn policy_tables_parse_with_unknown_fields_rejected() {
        let config = parse(
            "[policy.x]\neditor_allow = [\"t\"]\nenv_passthrough = [\"TOKEN\"]\n\
             connect_timeout_secs = 12\n[policy.x.tools]\nt = \"read_only\"\n",
        )
        .expect("valid policy");
        assert_eq!(config.policy["x"].editor_allow, vec!["t"]);
        assert_eq!(config.policy["x"].connect_timeout_secs, Some(12));
        assert_eq!(config.policy["x"].tools["t"], McpToolKind::ReadOnly);

        let err = parse("[policy.x]\nunknown = true\n").expect_err("deny unknown fields");
        assert!(err.to_string().contains("unknown field"), "{err}");
        let err = parse("[policy.x]\nconnect_timeout_secs = 0\n").expect_err("timeout");
        assert!(err.to_string().contains("connect_timeout"), "{err}");
        let err = parse("[policy.x]\nenv_passthrough = [\"BAD-KEY\"]\n").expect_err("env");
        assert!(err.to_string().contains("variable name"), "{err}");
        let err =
            parse("[policy.x]\nheaders_env_passthrough = [\"BAD-KEY\"]\n").expect_err("header env");
        assert!(err.to_string().contains("variable name"), "{err}");
    }

    #[test]
    fn allows_arbitrary_number_of_mcp_servers_and_wildcard_editor_allow() {
        let raw: String = (0..25)
            .map(|i| format!("[servers.s{i}]\ncommand = \"x\"\neditor_allow = [\"*\"]\n"))
            .collect();
        let config = parse(&raw).expect("no hard cap on MCP server count");
        assert_eq!(config.servers.len(), 25);
        assert!(config.editor_allowlist().contains("s0.*"));
        assert!(config.editor_allowlist().contains("s24.*"));
    }

    #[test]
    fn a_policy_excluding_editor_cannot_grant_editor_tools() {
        for raw in [
            "[policy.x]\nprofiles = [\"scout\"]\neditor_allow = [\"t\"]\n",
            "[policy.x]\nprofiles = [\"verifier\"]\neditor_allow_all = true\n",
        ] {
            let err = parse(raw)
                .expect_err("explicit profiles must be honoured")
                .to_string();
            assert!(err.contains("[mcp.policy.x]"), "{raw}: {err}");
            assert!(err.contains("excludes editor"), "{raw}: {err}");
        }
        parse("[policy.x]\neditor_allow = [\"t\"]\n").expect("managed default may add editor");
    }

    #[test]
    fn mcp_redaction_keeps_env_names_and_masks_values() {
        let config =
            parse("[servers.local]\ncommand = \"x\"\nenv = { TOKEN = \"do-not-print\" }\n")
                .expect("valid server");
        let redacted = config.redacted();
        assert_eq!(redacted.servers["local"].env["TOKEN"], "<masked, 12 chars>");
        assert_eq!(config.servers["local"].env["TOKEN"], "do-not-print");
        assert_eq!(redacted.servers["local"].command.as_deref(), Some("x"));
        let json = serde_json::to_string(&redacted).expect("serialize redacted config");
        assert!(!json.contains("do-not-print"), "{json}");
    }

    #[test]
    fn header_values_are_masked_in_debug_and_redacted_views() {
        let secret = "header-must-not-leak";
        let config = parse(&format!(
            "[servers.remote]\nurl = \"https://mcp.example.test/mcp\"\nheaders = {{ X-Token = \"{secret}\" }}"
        ))
        .expect("valid http server");
        let debugged = format!("{:?}", config);
        assert!(!debugged.contains(secret), "{debugged}");
        assert!(debugged.contains("<masked, 20 chars>"), "{debugged}");

        let redacted = config.redacted();
        assert_eq!(
            redacted.servers["remote"].headers["X-Token"],
            format!("<masked, {} chars>", secret.chars().count())
        );
        assert_eq!(config.servers["remote"].headers["X-Token"], secret);
        for rendered in [
            serde_json::to_string(&redacted).expect("json"),
            toml::to_string_pretty(&redacted).expect("toml"),
        ] {
            assert!(!rendered.contains(secret), "{rendered}");
        }
    }
}
