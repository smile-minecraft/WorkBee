//! Downstream MCP client bridge built on `rmcp`.
//!
//! Connects to downstream MCP servers (over stdio child processes or in-process async
//! transports such as `tokio::io::duplex` for tests), discovers tools, classifies them
//! fail-closed into [`McpToolKind`], filters them through [`PolicyEngine`], and dispatches
//! `mcp.<server>.<tool>(args)` calls from the QuickJS sandbox.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::process::Stdio;

use rmcp::model::{CallToolRequestParams, CallToolResult, Tool};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::{IntoTransport, TokioChildProcess};
use rmcp::{ClientHandler, ServiceExt};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::process::Command;
use tokio::sync::Mutex;
use workbee_core::{McpToolKind, PolicyEngine, mask_mcp_secrets};

use crate::error::CodeModeError;
use crate::registry::{ToolEntry, ToolNamespace};

/// Configuration for connecting to a downstream stdio MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerStdioConfig {
    /// Logical server name exposed under `mcp.<name>.*`.
    pub name: String,
    /// Executable path or command name.
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Optional explicit per-tool classification overrides keyed by either
    /// `"<server>.<tool>"` or `"<tool>"`.
    #[serde(default)]
    pub tool_kinds: BTreeMap<String, McpToolKindConfig>,
    /// Working directory for the server process. `None` keeps the caller's directory.
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// Names of caller environment variables copied into the server when set. The server never
    /// inherits anything else: its environment starts empty, then gets these, then `env`.
    #[serde(default)]
    pub inherit_env: Vec<String>,
}

/// Serializable mirror of [`workbee_core::McpToolKind`] for config files and test fixtures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpToolKindConfig {
    ReadOnly,
    Verification,
    Mutating,
}

impl From<McpToolKind> for McpToolKindConfig {
    fn from(value: McpToolKind) -> Self {
        match value {
            McpToolKind::ReadOnly => McpToolKindConfig::ReadOnly,
            McpToolKind::Verification => McpToolKindConfig::Verification,
            McpToolKind::Mutating => McpToolKindConfig::Mutating,
        }
    }
}

impl From<McpToolKindConfig> for McpToolKind {
    fn from(value: McpToolKindConfig) -> Self {
        match value {
            McpToolKindConfig::ReadOnly => McpToolKind::ReadOnly,
            McpToolKindConfig::Verification => McpToolKind::Verification,
            McpToolKindConfig::Mutating => McpToolKind::Mutating,
        }
    }
}

/// Minimal `rmcp` client handler used by [`McpBridge`].
#[derive(Debug, Default, Clone)]
struct WorkbeeMcpClientHandler;

impl ClientHandler for WorkbeeMcpClientHandler {}

/// Discovered downstream MCP tool metadata.
#[derive(Debug, Clone)]
pub struct DiscoveredMcpTool {
    /// Sanitized JS identifier for the server (`mcp.<js_server>.<js_tool>`).
    pub js_server: String,
    /// Sanitized JS identifier for the tool.
    pub js_tool: String,
    /// Original server name from configuration.
    pub raw_server: String,
    /// Original tool name reported by the MCP server.
    pub raw_tool: String,
    /// Fail-closed tool classification.
    pub kind: McpToolKind,
    /// Concise TypeScript-style signature.
    pub ts_signature: String,
    /// Concise description.
    pub summary: String,
}

struct ConnectedServer {
    raw_server: String,
    service: Mutex<Option<RunningService<RoleClient, WorkbeeMcpClientHandler>>>,
    tools: BTreeMap<String, DiscoveredMcpTool>,
    /// Resolved values that must never be echoed back in a call error: literal `env` and
    /// `headers` values, resolved passthrough values, and URL query values.
    secret_values: Vec<String>,
}

impl fmt::Debug for ConnectedServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectedServer")
            .field("raw_server", &self.raw_server)
            .field("tools", &self.tools.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// Manages downstream MCP client connections and exposes profile-filtered tools to QuickJS.
#[derive(Debug, Default)]
pub struct McpBridge {
    servers: BTreeMap<String, ConnectedServer>,
}

impl McpBridge {
    /// Creates an empty bridge with no downstream MCP servers.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Connects to a downstream MCP server over stdio using `rmcp`'s [`TokioChildProcess`].
    ///
    /// The child starts from an empty environment (plus `inherit_env` and `env`) so it never
    /// sees the caller's credentials, its stderr is discarded, and it is killed when the bridge
    /// shuts down or is dropped.
    pub async fn connect_stdio(
        &mut self,
        config: McpServerStdioConfig,
    ) -> Result<(), CodeModeError> {
        let mut secret_values: Vec<String> = config.env.values().cloned().collect();
        for key in &config.inherit_env {
            if let Ok(value) = std::env::var(key) {
                secret_values.push(value);
            }
        }
        let mut cmd = Command::new(&config.command);
        cmd.args(&config.args).env_clear();
        for key in &config.inherit_env {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        for (k, v) in &config.env {
            cmd.env(k, v);
        }
        if let Some(cwd) = &config.cwd {
            cmd.current_dir(cwd);
        }
        let transport = TokioChildProcess::builder(cmd)
            .stderr(Stdio::null())
            .spawn()
            .map(|(transport, _stderr)| transport)
            .map_err(|err| {
                CodeModeError::Mcp(format!(
                    "failed to spawn MCP server '{}': {err}",
                    config.name
                ))
            })?;
        let overrides: BTreeMap<String, McpToolKind> = config
            .tool_kinds
            .into_iter()
            .map(|(k, v)| (k, v.into()))
            .collect();
        self.connect_transport_with_secrets(config.name, transport, overrides, secret_values)
            .await
    }

    /// Connects to a downstream MCP server over any `rmcp` transport (including in-process
    /// `tokio::io::duplex` streams in tests) and discovers its tools.
    pub async fn connect_transport<T, E, A>(
        &mut self,
        server_name: impl Into<String>,
        transport: T,
        tool_kind_overrides: BTreeMap<String, McpToolKind>,
    ) -> Result<(), CodeModeError>
    where
        T: IntoTransport<RoleClient, E, A>,
        E: std::error::Error + Send + Sync + 'static,
    {
        self.connect_transport_with_secrets(server_name, transport, tool_kind_overrides, Vec::new())
            .await
    }

    /// Breaks [Self::connect_transport] into the part that remembers secret values, so a caller
    /// (the broker) can hand the bridge the resolved `env`, header, passthrough, and URL query
    /// values that a later `call_tool` error must never echo back.
    pub async fn connect_transport_with_secrets<T, E, A>(
        &mut self,
        server_name: impl Into<String>,
        transport: T,
        tool_kind_overrides: BTreeMap<String, McpToolKind>,
        secret_values: Vec<String>,
    ) -> Result<(), CodeModeError>
    where
        T: IntoTransport<RoleClient, E, A>,
        E: std::error::Error + Send + Sync + 'static,
    {
        let raw_server = server_name.into();
        let js_server = sanitize_js_ident(&raw_server);
        // The server name is the first segment of every `"<server>.<tool>"` allowlist entry, so it
        // must already be a plain identifier: anything that sanitizes differently or contains a
        // `.` could make two different tools share one allowlist name.
        if js_server.is_empty() || js_server != raw_server {
            return Err(CodeModeError::Mcp(format!(
                "invalid MCP server name '{raw_server}': use [A-Za-z_][A-Za-z0-9_]*"
            )));
        }
        if self.servers.contains_key(&js_server) {
            return Err(CodeModeError::Mcp(format!(
                "MCP server '{raw_server}' is already connected"
            )));
        }

        let service = WorkbeeMcpClientHandler
            .serve(transport)
            .await
            .map_err(|err| {
                CodeModeError::Mcp(format!(
                    "failed to initialize MCP client for '{raw_server}': {err}"
                ))
            })?;

        let raw_tools = service.list_all_tools().await.map_err(|err| {
            CodeModeError::Mcp(format!(
                "failed to list tools from MCP server '{raw_server}': {err}"
            ))
        })?;

        let mut tools = BTreeMap::new();
        let mut ambiguous = std::collections::BTreeSet::new();
        for tool in raw_tools {
            let raw_tool = tool.name.to_string();
            let js_tool = sanitize_js_ident(&raw_tool);
            if js_tool.is_empty() || ambiguous.contains(&js_tool) {
                continue;
            }
            // Two upstream tools that sanitize to one JS name would be indistinguishable from the
            // sandbox, so neither is exposed rather than letting list order pick one.
            if tools.remove(&js_tool).is_some() {
                ambiguous.insert(js_tool);
                continue;
            }
            let kind = classify_mcp_tool(&raw_server, &tool, &tool_kind_overrides);
            let ts_signature = format_mcp_ts_signature(&js_server, &js_tool, &tool.input_schema);
            let summary = tool
                .description
                .as_deref()
                .unwrap_or("Downstream MCP tool")
                .trim()
                .to_string();

            tools.insert(
                js_tool.clone(),
                DiscoveredMcpTool {
                    js_server: js_server.clone(),
                    js_tool,
                    raw_server: raw_server.clone(),
                    raw_tool,
                    kind,
                    ts_signature,
                    summary,
                },
            );
        }

        self.servers.insert(
            js_server,
            ConnectedServer {
                raw_server,
                service: Mutex::new(Some(service)),
                tools,
                secret_values,
            },
        );
        Ok(())
    }

    /// Builds [`ToolEntry`] records for every discovered MCP tool, marking `allowed`
    /// strictly according to [`PolicyEngine::check_mcp_tool`].
    pub fn tool_entries(&self, policy: &PolicyEngine) -> Vec<ToolEntry> {
        let mut entries = Vec::new();
        for server in self.servers.values() {
            for tool in server.tools.values() {
                let allowed = is_mcp_tool_allowed(policy, tool);
                entries.push(ToolEntry {
                    namespace: ToolNamespace::Mcp,
                    qualified_name: format!("mcp.{}.{}", tool.js_server, tool.js_tool),
                    ts_signature: tool.ts_signature.clone(),
                    summary: tool.summary.clone(),
                    allowed,
                    mcp_server: Some(tool.js_server.clone()),
                    mcp_tool: Some(tool.js_tool.clone()),
                    mcp_raw_tool: Some(tool.raw_tool.clone()),
                    mcp_kind: Some(tool.kind),
                });
            }
        }
        entries
    }

    /// Invokes a downstream MCP tool after re-verifying permissions via [`PolicyEngine`]
    /// (second line of defense, fail-closed).
    pub async fn call_tool(
        &self,
        policy: &PolicyEngine,
        js_server: &str,
        js_tool: &str,
        args: Value,
    ) -> Result<Value, CodeModeError> {
        let qualified = format!("mcp.{js_server}.{js_tool}");
        let server = self
            .servers
            .get(js_server)
            .ok_or_else(|| CodeModeError::PolicyDenied {
                tool: qualified.clone(),
                reason: format!("MCP server '{js_server}' is not connected"),
            })?;
        let tool = server
            .tools
            .get(js_tool)
            .ok_or_else(|| CodeModeError::PolicyDenied {
                tool: qualified.clone(),
                reason: format!("MCP tool '{js_tool}' is not registered on '{js_server}'"),
            })?;

        if !is_mcp_tool_allowed(policy, tool) {
            return Err(CodeModeError::PolicyDenied {
                tool: qualified,
                reason: format!(
                    "MCP tool '{}.{}' (kind={:?}) is not permitted in {} mode",
                    tool.raw_server,
                    tool.raw_tool,
                    tool.kind,
                    if policy.is_read_only() {
                        "read-only"
                    } else {
                        "read-write"
                    }
                ),
            });
        }

        let arguments: Option<Map<String, Value>> = match args {
            Value::Null => None,
            Value::Object(map) => Some(map),
            other => {
                return Err(CodeModeError::HostToolError {
                    tool: qualified,
                    message: format!("MCP tool arguments must be a JSON object, got {other}"),
                });
            }
        };

        let mut params = CallToolRequestParams::new(tool.raw_tool.clone());
        if let Some(obj) = arguments {
            params = params.with_arguments(obj);
        }

        let guard = server.service.lock().await;
        let service = guard
            .as_ref()
            .ok_or_else(|| CodeModeError::Mcp(format!("MCP server '{js_server}' is shut down")))?;

        let secrets = server.secret_values.clone();
        let result = service.call_tool(params).await.map_err(|err| {
            CodeModeError::Mcp(mask_mcp_secrets(
                &format!(
                    "MCP call '{}.{}' failed: {err}",
                    tool.raw_server, tool.raw_tool
                ),
                &secrets,
            ))
        })?;

        call_tool_result_to_json(&qualified, result, &secrets)
    }

    /// Gracefully shuts down all connected downstream MCP clients.
    pub async fn shutdown(&self) {
        for server in self.servers.values() {
            let mut guard = server.service.lock().await;
            if let Some(service) = guard.take() {
                let _ = service.cancel().await;
            }
        }
    }
}

/// Fail-closed classification of a downstream MCP tool:
/// 1. Explicit config override (`"<server>.<tool>"` or `"<tool>"`) wins.
/// 2. MCP `ToolAnnotations` with `readOnlyHint == true` and `destructiveHint != true` -> `ReadOnly`.
/// 3. Anything else (missing annotations or ambiguous hints) defaults to `Mutating` (fail-closed).
pub fn classify_mcp_tool(
    raw_server: &str,
    tool: &Tool,
    overrides: &BTreeMap<String, McpToolKind>,
) -> McpToolKind {
    let qualified = format!("{raw_server}.{}", tool.name);
    if let Some(&kind) = overrides.get(&qualified) {
        return kind;
    }
    if let Some(&kind) = overrides.get(tool.name.as_ref()) {
        return kind;
    }
    if let Some(annotations) = &tool.annotations
        && annotations.read_only_hint == Some(true)
        && annotations.destructive_hint != Some(true)
    {
        return McpToolKind::ReadOnly;
    }
    McpToolKind::Mutating
}

/// Evaluates [`PolicyEngine::check_mcp_tool`] against the exact upstream name.
///
/// `editor` matches `mcp_allowlist` only on `"<server>.<raw_tool>"`. The bare tool name and the
/// sanitized JS name are deliberately not accepted: a tool named `"docs.publish"` on another
/// server, or a `"read-note"` that sanitizes to an allowed `read_note`, must not borrow an entry
/// meant for a different tool.
fn is_mcp_tool_allowed(policy: &PolicyEngine, tool: &DiscoveredMcpTool) -> bool {
    let qualified = format!("{}.{}", tool.raw_server, tool.raw_tool);
    policy.check_mcp_tool(&qualified, tool.kind).is_ok()
}

fn call_tool_result_to_json(
    qualified: &str,
    result: CallToolResult,
    secrets: &[String],
) -> Result<Value, CodeModeError> {
    if result.is_error == Some(true) {
        let text = extract_text_summary(&result);
        return Err(CodeModeError::HostToolError {
            tool: qualified.to_string(),
            message: if text.is_empty() {
                "MCP tool returned isError=true".to_string()
            } else {
                mask_mcp_secrets(&text, secrets)
            },
        });
    }

    if let Some(structured) = result.structured_content {
        return Ok(structured);
    }

    let text = extract_text_summary(&result);
    if !text.is_empty() {
        if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
            return Ok(parsed);
        }
        return Ok(Value::String(text));
    }

    serde_json::to_value(&result.content).map_err(|err| CodeModeError::Mcp(err.to_string()))
}

fn extract_text_summary(result: &CallToolResult) -> String {
    let mut parts = Vec::new();
    for block in &result.content {
        if let Some(text) = block.as_text() {
            parts.push(text.text.as_str());
        }
    }
    parts.join("\n")
}

/// Sanitizes an MCP server or tool name into a valid ASCII JavaScript identifier.
pub fn sanitize_js_ident(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for (idx, ch) in raw.chars().enumerate() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            if idx == 0 && ch.is_ascii_digit() {
                out.push('_');
            }
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out
}

/// Concise TypeScript-style signature for one downstream MCP tool.
///
/// The input schema is expanded just far enough that a model can call the tool without
/// guessing: string `enum` values become a literal union (`"cargo" | "bun"`) and numeric
/// `minimum` / `maximum` bounds ride along as a trailing comment
/// (`number /* min 1, max 200 */`), since TypeScript has no range type. Properties are emitted
/// in sorted name order and every value is copied from the schema verbatim, so the same tool
/// always renders the same bytes and the prompt prefix fingerprint cannot drift.
fn format_mcp_ts_signature(
    js_server: &str,
    js_tool: &str,
    input_schema: &Map<String, Value>,
) -> String {
    let mut fields = Vec::new();
    let required: Vec<&str> = input_schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    if let Some(props) = input_schema.get("properties").and_then(Value::as_object) {
        let mut sorted: BTreeMap<&str, &Value> = BTreeMap::new();
        for (k, v) in props {
            sorted.insert(k.as_str(), v);
        }
        for (prop_name, schema) in sorted {
            let opt = if required.contains(&prop_name) {
                ""
            } else {
                "?"
            };
            fields.push(format!(
                "{prop_name}{opt}: {}",
                format_mcp_property_type(schema)
            ));
        }
    }

    if fields.is_empty() {
        format!("mcp.{js_server}.{js_tool}(args?: Record<string, any>): Promise<any>")
    } else {
        format!(
            "mcp.{js_server}.{js_tool}(args: {{ {} }}): Promise<any>",
            fields.join(", ")
        )
    }
}

/// TypeScript type for one `input_schema` property.
///
/// A string `enum` renders as a literal union of its JSON-quoted values so the model sees the
/// accepted names instead of a bare `string`. Any other `enum` (empty, or carrying non-string
/// values) keeps the plain base type, so the union never emits invalid TypeScript. Numeric
/// bounds only annotate the numeric base types they belong to.
fn format_mcp_property_type(schema: &Value) -> String {
    let literals: Option<Vec<String>> = schema
        .get("enum")
        .and_then(Value::as_array)
        .filter(|values| !values.is_empty())
        .and_then(|values| {
            values
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .map(|text| Value::String(text.to_string()).to_string())
                })
                .collect()
        });
    if let Some(literals) = literals {
        return literals.join(" | ");
    }

    let base = match schema.get("type").and_then(Value::as_str) {
        Some("string") => "string",
        Some("number") | Some("integer") => "number",
        Some("boolean") => "boolean",
        Some("array") => "any[]",
        Some("object") => "Record<string, any>",
        _ => "any",
    };

    match (base, numeric_bounds_annotation(schema)) {
        ("number", Some(bounds)) => format!("number /* {bounds} */"),
        _ => base.to_string(),
    }
}

/// Renders numeric `minimum` / `maximum` bounds as `min 1, max 200`, keeping only the bounds
/// the schema actually declares. Returns `None` when neither bound is a number.
fn numeric_bounds_annotation(schema: &Value) -> Option<String> {
    let bound = |key: &str| match schema.get(key) {
        Some(Value::Number(number)) => Some(number.to_string()),
        _ => None,
    };
    match (bound("minimum"), bound("maximum")) {
        (Some(min), Some(max)) => Some(format!("min {min}, max {max}")),
        (Some(min), None) => Some(format!("min {min}")),
        (None, Some(max)) => Some(format!("max {max}")),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("schema is a JSON object")
    }

    #[test]
    fn mcp_signature_expands_string_enums_into_literal_unions() {
        let input = schema(json!({
            "type": "object",
            "properties": {
                "preset": { "type": "string", "enum": ["cargo", "cargo test", "bun run"] },
                "mode": { "type": "string", "enum": ["fast", "slow"] },
                "mixed": { "type": "string", "enum": ["ok", 7] },
                "empty": { "type": "string", "enum": [] },
                "query": { "type": "string" }
            },
            "required": ["query"]
        }));

        let signature = format_mcp_ts_signature("demo", "run", &input);
        assert_eq!(
            signature,
            "mcp.demo.run(args: { empty?: string, mixed?: string, mode?: \"fast\" | \"slow\", preset?: \"cargo\" | \"cargo test\" | \"bun run\", query: string }): Promise<any>"
        );
    }

    #[test]
    fn mcp_signature_annotates_numeric_minimum_and_maximum_bounds() {
        let input = schema(json!({
            "type": "object",
            "properties": {
                "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                "offset": { "type": "number", "minimum": 0 },
                "ratio": { "type": "number", "maximum": 1.5 },
                "unbounded": { "type": "number" },
                "label": { "type": "string", "minimum": 1 }
            }
        }));

        let signature = format_mcp_ts_signature("demo", "page", &input);
        assert_eq!(
            signature,
            "mcp.demo.page(args: { label?: string, limit?: number /* min 1, max 200 */, offset?: number /* min 0 */, ratio?: number /* max 1.5 */, unbounded?: number }): Promise<any>"
        );
    }

    #[test]
    fn mcp_signature_sorts_fields_and_renders_the_same_bytes_every_call() {
        let forward: Value = serde_json::from_str(
            r#"{"type":"object","properties":{"zeta":{"type":"string","enum":["b","a"]},"alpha":{"type":"number","minimum":0,"maximum":9},"middle":{"type":"boolean"}},"required":["middle"]}"#,
        )
        .expect("forward schema");
        let reordered: Value = serde_json::from_str(
            r#"{"required":["middle"],"properties":{"middle":{"type":"boolean"},"alpha":{"maximum":9,"type":"number","minimum":0},"zeta":{"enum":["b","a"],"type":"string"}},"type":"object"}"#,
        )
        .expect("reordered schema");

        let first = format_mcp_ts_signature("demo", "stable", &schema(forward));
        assert_eq!(
            first,
            "mcp.demo.stable(args: { alpha?: number /* min 0, max 9 */, middle: boolean, zeta?: \"b\" | \"a\" }): Promise<any>"
        );
        // Same schema with a different JSON key order: identical bytes, so the prompt prefix
        // fingerprint cannot drift between sessions.
        for _ in 0..3 {
            assert_eq!(
                format_mcp_ts_signature("demo", "stable", &schema(reordered.clone())),
                first
            );
        }
    }

    #[test]
    fn mcp_signature_without_properties_falls_back_to_free_form_args() {
        assert_eq!(
            format_mcp_ts_signature("demo", "ping", &schema(json!({ "type": "object" }))),
            "mcp.demo.ping(args?: Record<string, any>): Promise<any>"
        );
        assert_eq!(
            format_mcp_ts_signature(
                "demo",
                "ping",
                &schema(json!({ "type": "object", "properties": {} }))
            ),
            "mcp.demo.ping(args?: Record<string, any>): Promise<any>"
        );
    }
}
