//! Importing stdio and streamable HTTP MCP servers from Magpie's `managed/mcp.json`.
//!
//! Magpie's Library is the only writer of that file. WorkBee reads it on every configuration
//! load and turns its stdio and HTTP entries into ordinary [`McpServerConfig`] entries with one crucial
//! difference: managed servers serve `scout` and `verifier` only, until an operator explicitly
//! grants tools to `editor` in `[mcp.policy.<name>]`. A local `[mcp.servers.<name>]` always wins
//! over a managed server of the same name.
//!
//! Magpie names such as `mc-asset` are normalized to safe identifiers (`mc_asset`) before they
//! are used as `mcp.<name>.*` namespaces or policy keys. Two managed names that normalize to the
//! same identifier are both skipped; a managed name that normalizes onto a local server is
//! skipped in favour of the local one.
//!
//! Everything here is tolerant by design. A missing file, an empty `mcpServers` table, a broken
//! JSON document, an unsupported transport and an unsafe server name are normal states on a host
//! whose Magpie connection changed; none of them may stop configuration loading. The reasons are
//! collected in [`ManagedMcpReport`] so `doctor` can show them without ever printing an `env` or
//! header value, which may hold a token.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::PolicyProfile;
use crate::config::WorkbeeConfig;
use crate::mcp_config::{McpServerConfig, is_env_name, is_valid_http_header, validate_http_url};

/// File Magpie writes into the managed directory with the servers ticked in its Library.
pub const MANAGED_MCP_FILE: &str = "mcp.json";

/// What the managed MCP import did, for `doctor` and diagnostics.
///
/// Only names and reasons are kept. Literal `env` values never enter this report.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ManagedMcpReport {
    /// Path of the managed file, when a managed directory was resolved.
    pub path: Option<PathBuf>,
    /// Names of the stdio and HTTP servers actually imported, after normalization.
    pub imported: Vec<String>,
    /// Original name and normalized name of every renamed managed server.
    pub renamed: Vec<(String, String)>,
    /// Why a server, a policy or the whole file was skipped.
    pub warnings: Vec<String>,
}

impl ManagedMcpReport {
    /// One-line summary with every warning appended, used by `doctor`.
    pub fn describe(&self) -> String {
        let summary = match self.imported.len() {
            0 => "no imported MCP servers".to_string(),
            1 => "1 imported MCP server".to_string(),
            count => format!("{count} imported MCP servers"),
        };
        let mut detail = format!("mcp.json: {summary}");
        if !self.imported.is_empty() {
            detail.push_str(&format!(" ({})", self.imported.join(", ")));
        }
        if !self.renamed.is_empty() {
            let pairs = self
                .renamed
                .iter()
                .map(|(from, to)| format!("{} → {to}", safe_name(from)))
                .collect::<Vec<_>>()
                .join(", ");
            detail.push_str(&format!("; renamed: {pairs}"));
        }
        for warning in &self.warnings {
            detail.push_str("; ");
            detail.push_str(warning);
        }
        detail
    }

    fn warn(&mut self, name: &str, reason: &str) {
        self.warnings.push(format!(
            "managed MCP server '{}' skipped: {reason}",
            safe_name(name)
        ));
    }
}

/// Reads `managed/mcp.json` and merges its stdio and HTTP servers into `config.mcp.servers`.
///
/// The returned report is diagnostic only: even an unreadable or malformed file leaves the rest
/// of the configuration untouched. Validation of the resulting servers is left to
/// [`WorkbeeConfig::validate`], which `load_with_env` calls after this merge.
pub fn import_managed_mcp(
    config: &mut WorkbeeConfig,
    managed_dir: Option<&Path>,
) -> ManagedMcpReport {
    let mut report = ManagedMcpReport::default();
    let mut managed = BTreeMap::new();
    // Track the original name behind each normalized name so a collision can skip both sides.
    let mut seen_names: BTreeMap<String, String> = BTreeMap::new();
    let mut collided: BTreeSet<String> = BTreeSet::new();
    let path = managed_dir.map(|dir| dir.join(MANAGED_MCP_FILE));
    if let Some(path) = &path {
        report.path = Some(path.clone());
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => Some(raw),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => {
                // A directory, a permission error or a broken symlink is a real diagnostic, but
                // the OS error and the path are deliberately omitted from the warning.
                report
                    .warnings
                    .push("managed/mcp.json could not be read; nothing imported".to_string());
                None
            }
        };
        let parsed = raw.and_then(|raw| {
            match serde_json::from_str::<Value>(&raw) {
                Ok(value) => Some(value),
                Err(err) => {
                    // serde's message can quote source text; keep only the position so no env value
                    // can ever reach a log or `doctor` output.
                    report.warnings.push(format!(
                        "managed/mcp.json is not valid JSON (line {}, column {}); nothing imported",
                        err.line(),
                        err.column()
                    ));
                    None
                }
            }
        });
        let entries = match parsed.as_ref() {
            Some(Value::Object(root)) => match root.get("mcpServers") {
                Some(Value::Object(entries)) => Some(entries),
                Some(_) => {
                    report.warnings.push(
                        "managed/mcp.json 'mcpServers' is not an object; nothing imported"
                            .to_string(),
                    );
                    None
                }
                None => None,
            },
            Some(_) => {
                report
                    .warnings
                    .push("managed/mcp.json root is not an object; nothing imported".to_string());
                None
            }
            None => None,
        };
        if let Some(entries) = entries {
            for (name, entry) in entries {
                let Some(normalized) = normalize_managed_name(name) else {
                    report.warn(name, "name cannot be normalized to a valid MCP server name");
                    continue;
                };
                if let Some(first) = seen_names.get(&normalized).cloned() {
                    if collided.insert(normalized.clone()) {
                        managed.remove(&normalized);
                        report.renamed.retain(|(from, _)| from != &first);
                        report.warn(
                            &first,
                            &format!("name collision with '{}'", safe_name(name)),
                        );
                    }
                    report.warn(
                        name,
                        &format!("name collision with '{}'", safe_name(&first)),
                    );
                    continue;
                }
                seen_names.insert(normalized.clone(), name.clone());
                let Some(entry) = entry.as_object() else {
                    report.warn(name, "entry is not an object");
                    continue;
                };
                let kind = entry.get("type").and_then(Value::as_str);
                let has_url = entry
                    .get("url")
                    .and_then(Value::as_str)
                    .is_some_and(|url| !url.trim().is_empty());
                let has_command = entry
                    .get("command")
                    .and_then(Value::as_str)
                    .is_some_and(|command| !command.trim().is_empty());
                let http_kind = kind.is_some_and(|kind| {
                    kind.eq_ignore_ascii_case("http")
                        || kind.eq_ignore_ascii_case("streamable-http")
                });
                if kind.is_some_and(|kind| kind.eq_ignore_ascii_case("sse")) {
                    report.warn(name, "legacy SSE transport, skipped");
                    continue;
                }
                if http_kind && has_command && !has_url {
                    report.warn(
                        name,
                        "type is 'http' but only a stdio command is set, skipped",
                    );
                    continue;
                }
                if is_stdio_transport(entry) && has_url && !has_command {
                    report.warn(name, "type is 'stdio' but only a url is set, skipped");
                    continue;
                }
                if http_kind || has_url {
                    if has_command {
                        report.warn(name, "stdio command and url cannot be combined, skipped");
                        continue;
                    }
                    let Some(url) = entry
                        .get("url")
                        .and_then(Value::as_str)
                        .filter(|url| !url.trim().is_empty())
                    else {
                        report.warn(name, "no HTTP url");
                        continue;
                    };
                    if validate_http_url(url).is_err() {
                        report.warn(name, "invalid or unsafe HTTP URL, skipped");
                        continue;
                    }
                    let Some(headers) =
                        string_map(entry.get("headers"), "headers", name, &mut report)
                    else {
                        continue;
                    };
                    if headers
                        .iter()
                        .any(|(header, value)| !is_valid_http_header(header, value))
                    {
                        report.warn(name, "invalid HTTP header, skipped");
                        continue;
                    }
                    if config.mcp.servers.contains_key(&normalized) {
                        report.warn(name, "config.toml server of the same name wins");
                        continue;
                    }
                    let mut server = McpServerConfig::http(url);
                    server.headers = headers;
                    server.profiles = Some(vec![PolicyProfile::Scout, PolicyProfile::Verifier]);
                    insert_managed(&mut report, &mut managed, name, normalized, server);
                    continue;
                }
                if !is_stdio_transport(entry) {
                    report.warn(name, "unsupported transport type, skipped");
                    continue;
                }
                let Some(command) = entry
                    .get("command")
                    .and_then(Value::as_str)
                    .filter(|command| !command.trim().is_empty())
                else {
                    report.warn(name, "no stdio command");
                    continue;
                };
                let Some(args) = string_array(entry.get("args"), "args", name, &mut report) else {
                    continue;
                };
                let Some(env) = string_map(entry.get("env"), "env", name, &mut report) else {
                    continue;
                };
                if env.keys().any(|key| !is_env_name(key)) {
                    report.warn(name, "invalid environment variable name");
                    continue;
                }
                if config.mcp.servers.contains_key(&normalized) {
                    report.warn(name, "config.toml server of the same name wins");
                    continue;
                }
                insert_managed(
                    &mut report,
                    &mut managed,
                    name,
                    normalized,
                    McpServerConfig {
                        args,
                        env,
                        profiles: Some(vec![PolicyProfile::Scout, PolicyProfile::Verifier]),
                        ..McpServerConfig::stdio(command)
                    },
                );
            }
        }
    }
    apply_policies(config, &mut managed, &mut report);
    for (name, server) in managed {
        config.mcp.servers.insert(name.clone(), server);
        report.imported.push(name);
    }
    report.imported.sort();
    report.renamed.sort();
    report
}

/// Escapes an untrusted managed name before it reaches a diagnostic string.
fn safe_name(name: &str) -> String {
    name.chars().flat_map(char::escape_default).collect()
}

/// Turns a Magpie Library name into the identifier used by `mcp.<name>.*` and policies.
///
/// Only the managed import goes through this: local `[mcp.servers]` names keep their stricter
/// rule. A name that cannot become a valid identifier is reported and skipped.
fn normalize_managed_name(name: &str) -> Option<String> {
    let mut normalized: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if normalized.is_empty() {
        return None;
    }
    if normalized.as_bytes()[0].is_ascii_digit() {
        normalized.insert(0, '_');
    }
    (normalized.len() <= 64).then_some(normalized)
}

fn insert_managed(
    report: &mut ManagedMcpReport,
    managed: &mut BTreeMap<String, McpServerConfig>,
    original: &str,
    normalized: String,
    server: McpServerConfig,
) {
    if normalized != original {
        report
            .renamed
            .push((original.to_string(), normalized.clone()));
    }
    managed.insert(normalized, server);
}

/// Applies `[mcp.policy.<name>]` only to servers that came from the managed file.
///
/// This runs even when the managed file was absent or broken, so a stale policy is still
/// reported by `doctor` instead of silently doing nothing.
fn apply_policies(
    config: &mut WorkbeeConfig,
    managed: &mut BTreeMap<String, McpServerConfig>,
    report: &mut ManagedMcpReport,
) {
    for (name, policy) in &config.mcp.policy {
        let Some(server) = managed.get_mut(name) else {
            report.warnings.push(format!(
                "[mcp.policy.{name}] has no managed server; policy ignored"
            ));
            continue;
        };
        if let Some(profiles) = &policy.profiles {
            server.profiles = Some(profiles.clone());
        }
        if !policy.tools.is_empty() {
            server.tools = policy.tools.clone();
        }
        server.editor_allow = policy.editor_allow.clone();
        server.editor_allow_all = policy.editor_allow_all;
        server.env_passthrough = policy.env_passthrough.clone();
        server.headers_env_passthrough = policy.headers_env_passthrough.clone();
        if let Some(timeout) = policy.connect_timeout_secs {
            server.connect_timeout_secs = timeout;
        }
        // Only a policy that left `profiles` at the managed default opts editor in. An explicit
        // list excluding editor is final; validation rejects the contradictory grant before this
        // point, and this guard keeps hand-built configurations fail-closed too.
        if policy.profiles.is_none()
            && (!server.editor_allow.is_empty() || server.editor_allow_all)
            && !server.serves(PolicyProfile::Editor)
        {
            let mut profiles = server
                .profiles
                .clone()
                .unwrap_or_else(|| PolicyProfile::ALL.to_vec());
            profiles.push(PolicyProfile::Editor);
            server.profiles = Some(profiles);
        }
    }
}

/// Magpie omits `type` for stdio servers; only a missing, `null` or `"stdio"` value is stdio.
fn is_stdio_transport(entry: &Map<String, Value>) -> bool {
    match entry.get("type") {
        None | Some(Value::Null) => true,
        Some(Value::String(kind)) => kind.eq_ignore_ascii_case("stdio"),
        Some(_) => false,
    }
}

/// Missing means empty; a well-formed array of strings is copied verbatim.
fn string_array(
    value: Option<&Value>,
    field: &str,
    name: &str,
    report: &mut ManagedMcpReport,
) -> Option<Vec<String>> {
    match value {
        None | Some(Value::Null) => Some(Vec::new()),
        Some(Value::Array(items)) if items.iter().all(Value::is_string) => Some(
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
        ),
        Some(_) => {
            report.warn(name, &format!("{field} must be an array of strings"));
            None
        }
    }
}

fn string_map(
    value: Option<&Value>,
    field: &str,
    name: &str,
    report: &mut ManagedMcpReport,
) -> Option<BTreeMap<String, String>> {
    match value {
        None | Some(Value::Null) => Some(BTreeMap::new()),
        Some(Value::Object(items)) if items.values().all(Value::is_string) => Some(
            items
                .iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|value| (key.clone(), value.to_string()))
                })
                .collect(),
        ),
        Some(_) => {
            report.warn(name, &format!("{field} must be an object of strings"));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::json;
    use tempfile::tempdir;

    use super::*;
    use crate::config::EnvOverrides;
    use crate::mcp_config::DEFAULT_MCP_CONNECT_TIMEOUT_SECS;
    use crate::policy::McpToolKind;

    fn write_managed(dir: &Path, body: Value) {
        std::fs::create_dir_all(dir).expect("mkdir");
        std::fs::write(dir.join(MANAGED_MCP_FILE), body.to_string()).expect("write");
    }

    fn load_config(config_path: &Path, managed_dir: &Path) -> crate::LoadedConfig {
        crate::WorkbeeConfig::load_with_env(&EnvOverrides {
            workbee_config: Some(config_path.to_path_buf()),
            workbee_managed_dir: Some(managed_dir.to_path_buf()),
            home_dir: Some(config_path.parent().expect("tmp").to_path_buf()),
            ..EnvOverrides::default()
        })
        .expect("load")
    }

    #[test]
    fn a_managed_stdio_server_defaults_to_scout_and_verifier_only() {
        let tmp = tempdir().expect("tmp");
        let config_path = tmp.path().join("config.toml");
        let managed = tmp.path().join("managed");
        write_managed(
            &managed,
            json!({"mcpServers": {"context7": {"type": "stdio", "command": "/bin/mcp", "args": ["--stdio"], "env": {"TOKEN": "do-not-print"}}}}),
        );
        let loaded = load_config(&config_path, &managed);
        let server = &loaded.config.mcp.servers["context7"];
        assert_eq!(server.command.as_deref(), Some("/bin/mcp"));
        assert_eq!(server.args, vec!["--stdio"]);
        assert_eq!(server.env["TOKEN"], "do-not-print");
        assert!(server.serves(PolicyProfile::Scout));
        assert!(server.serves(PolicyProfile::Verifier));
        assert!(!server.serves(PolicyProfile::Editor));
        assert!(server.tools.is_empty(), "MCP annotations decide tool kinds");
        assert_eq!(
            server.connect_timeout_secs,
            DEFAULT_MCP_CONNECT_TIMEOUT_SECS
        );
        assert!(!loaded.config.mcp.editor_allowlist().contains("context7.*"));
        assert_eq!(loaded.mcp_import.imported, vec!["context7"]);
        assert!(loaded.mcp_import.describe().contains("context7"));
        assert!(!loaded.mcp_import.describe().contains("do-not-print"));
    }

    #[test]
    fn a_hyphenated_managed_name_is_imported_under_a_safe_identifier() {
        let tmp = tempdir().expect("tmp");
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[mcp.policy.mc_asset]\neditor_allow_all = true\n",
        )
        .expect("write config");
        let managed = tmp.path().join("managed");
        write_managed(
            &managed,
            json!({"mcpServers": {
                "mc-asset": {"command": "/bin/mc-asset"},
                "open-computer-use": {"type": "http", "url": "https://mcp.example.test/mcp"}
            }}),
        );
        let loaded = load_config(&config_path, &managed);
        let server = &loaded.config.mcp.servers["mc_asset"];
        assert_eq!(server.command.as_deref(), Some("/bin/mc-asset"));
        assert!(server.serves(PolicyProfile::Scout));
        assert!(server.serves(PolicyProfile::Verifier));
        assert!(
            server.serves(PolicyProfile::Editor),
            "[mcp.policy.mc_asset] applies to the normalized name"
        );
        let http = &loaded.config.mcp.servers["open_computer_use"];
        assert!(http.is_http());
        assert!(http.serves(PolicyProfile::Scout));
        assert!(!http.serves(PolicyProfile::Editor));
        assert_eq!(
            loaded.mcp_import.imported,
            vec!["mc_asset", "open_computer_use"]
        );
        assert_eq!(
            loaded.mcp_import.renamed,
            vec![
                ("mc-asset".to_string(), "mc_asset".to_string()),
                (
                    "open-computer-use".to_string(),
                    "open_computer_use".to_string()
                )
            ]
        );
        assert!(loaded.mcp_import.describe().contains("mc-asset → mc_asset"));
        assert!(
            loaded.mcp_import.warnings.is_empty(),
            "{:?}",
            loaded.mcp_import
        );
    }

    #[test]
    fn managed_names_are_normalized_into_safe_identifiers() {
        let tmp = tempdir().expect("tmp");
        let config_path = tmp.path().join("config.toml");
        let managed = tmp.path().join("managed");
        let mut servers = serde_json::Map::new();
        servers.insert("9lives".to_string(), json!({"command": "/bin/mcp"}));
        servers.insert("mc.asset".to_string(), json!({"command": "/bin/mcp"}));
        servers.insert("bad name".to_string(), json!({"command": "/bin/mcp"}));
        servers.insert("x".repeat(65), json!({"command": "/bin/mcp"}));
        write_managed(&managed, json!({"mcpServers": servers}));
        let loaded = load_config(&config_path, &managed);
        assert_eq!(
            loaded.mcp_import.imported,
            vec!["_9lives", "bad_name", "mc_asset"]
        );
        let warnings = loaded.mcp_import.warnings.join("\n");
        assert!(warnings.contains("cannot be normalized"), "{warnings}");
    }

    #[test]
    fn normalized_name_collisions_skip_every_conflicting_managed_server() {
        let tmp = tempdir().expect("tmp");
        let config_path = tmp.path().join("config.toml");
        let managed = tmp.path().join("managed");
        write_managed(
            &managed,
            json!({"mcpServers": {
                "a-b": {"command": "/bin/first"},
                "a_b": {"command": "/bin/second"}
            }}),
        );
        let loaded = load_config(&config_path, &managed);
        assert!(
            loaded.mcp_import.imported.is_empty(),
            "{:?}",
            loaded.mcp_import
        );
        assert!(!loaded.config.mcp.servers.contains_key("a_b"));
        let warnings = loaded.mcp_import.warnings.join("\n");
        // Each side names the other, never itself.
        assert!(
            warnings.contains("managed MCP server 'a-b' skipped: name collision with 'a_b'"),
            "{warnings}"
        );
        assert!(
            warnings.contains("managed MCP server 'a_b' skipped: name collision with 'a-b'"),
            "{warnings}"
        );
    }

    #[test]
    fn a_local_server_wins_over_a_normalized_managed_name() {
        let tmp = tempdir().expect("tmp");
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[mcp.servers.foo_bar]\ncommand = \"/local/mcp\"\n",
        )
        .expect("write config");
        let managed = tmp.path().join("managed");
        write_managed(
            &managed,
            json!({"mcpServers": {"foo-bar": {"command": "/managed/mcp"}}}),
        );
        let loaded = load_config(&config_path, &managed);
        assert_eq!(
            loaded.config.mcp.servers["foo_bar"].command.as_deref(),
            Some("/local/mcp")
        );
        assert!(loaded.mcp_import.imported.is_empty());
        let warnings = loaded.mcp_import.warnings.join("\n");
        assert!(warnings.contains("'foo-bar'"), "{warnings}");
        assert!(
            warnings.contains("config.toml server of the same name wins"),
            "{warnings}"
        );
    }

    #[test]
    fn a_managed_http_server_defaults_to_scout_and_verifier_only() {
        let tmp = tempdir().expect("tmp");
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[mcp.policy.remote]\nheaders_env_passthrough = [\"MCP_TOKEN\"]\n",
        )
        .expect("write config");
        let managed = tmp.path().join("managed");
        write_managed(
            &managed,
            json!({"mcpServers": {"remote": {
                "type": "http",
                "url": "https://mcp.context7.com/mcp",
                "headers": {"X-Token": "header-must-not-leak"}
            }}}),
        );
        let loaded = load_config(&config_path, &managed);
        let server = &loaded.config.mcp.servers["remote"];
        assert!(server.is_http());
        assert_eq!(server.url.as_deref(), Some("https://mcp.context7.com/mcp"));
        assert_eq!(server.headers["X-Token"], "header-must-not-leak");
        assert_eq!(server.headers_env_passthrough, vec!["MCP_TOKEN"]);
        assert!(server.serves(PolicyProfile::Scout));
        assert!(server.serves(PolicyProfile::Verifier));
        assert!(!server.serves(PolicyProfile::Editor));
        assert!(loaded.config.mcp.editor_allowlist().is_empty());
        assert_eq!(loaded.mcp_import.imported, vec!["remote"]);
        assert!(
            !loaded
                .mcp_import
                .describe()
                .contains("header-must-not-leak")
        );
        let debug = format!("{:?}", loaded.config.mcp);
        assert!(!debug.contains("header-must-not-leak"), "{debug}");
    }

    #[test]
    fn a_policy_grants_exactly_the_named_editor_tools() {
        let tmp = tempdir().expect("tmp");
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[mcp.policy.x]\neditor_allow = [\"t\"]\nenv_passthrough = [\"API_TOKEN\"]\nconnect_timeout_secs = 20\n\
             [mcp.policy.x.tools]\nt = \"read_only\"\n",
        )
        .expect("write config");
        let managed = tmp.path().join("managed");
        write_managed(
            &managed,
            json!({"mcpServers": {"x": {"command": "/bin/mcp"}}}),
        );
        let loaded = load_config(&config_path, &managed);
        let server = &loaded.config.mcp.servers["x"];
        assert!(server.serves(PolicyProfile::Editor));
        assert_eq!(
            server.profiles,
            Some(vec![
                PolicyProfile::Scout,
                PolicyProfile::Verifier,
                PolicyProfile::Editor
            ])
        );
        assert_eq!(server.tools["t"], McpToolKind::ReadOnly);
        assert_eq!(server.env_passthrough, vec!["API_TOKEN"]);
        assert_eq!(server.connect_timeout_secs, 20);
        assert_eq!(
            loaded.config.mcp.editor_allowlist(),
            std::collections::BTreeSet::from(["x.t".to_string()])
        );
        assert!(
            loaded.mcp_import.warnings.is_empty(),
            "{:?}",
            loaded.mcp_import
        );
    }

    #[test]
    fn local_servers_win_and_unsupported_entries_are_skipped_with_warnings() {
        let tmp = tempdir().expect("tmp");
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[mcp.servers.local]\ncommand = \"/local/mcp\"\n",
        )
        .expect("write config");
        let managed = tmp.path().join("managed");
        write_managed(
            &managed,
            json!({"mcpServers": {
                "local": {"command": "/managed/mcp"},
                "remote": {"type": "http", "url": "https://mcp.example.test/mcp"},
                "by_url": {"command": "/bin/mcp", "url": "https://mcp.example.test/mcp"},
                "streaming": {"type": "streamable-http"},
                "bad-name": {"command": "/bin/mcp"},
                "": {"command": "/bin/mcp"},
                "ok": {"command": "/bin/mcp"}
            }}),
        );
        let loaded = load_config(&config_path, &managed);
        assert_eq!(
            loaded.config.mcp.servers["local"].command.as_deref(),
            Some("/local/mcp")
        );
        assert_eq!(loaded.mcp_import.imported, vec!["bad_name", "ok", "remote"]);
        let remote = &loaded.config.mcp.servers["remote"];
        assert_eq!(remote.url.as_deref(), Some("https://mcp.example.test/mcp"));
        assert!(remote.serves(PolicyProfile::Scout));
        assert!(!remote.serves(PolicyProfile::Editor));
        let warnings = loaded.mcp_import.warnings.join("\n");
        assert!(
            warnings.contains("config.toml server of the same name wins"),
            "{warnings}"
        );
        assert!(
            warnings.contains("stdio command and url cannot be combined, skipped"),
            "{warnings}"
        );
        assert!(warnings.contains("no HTTP url"), "{warnings}");
        assert!(warnings.contains("cannot be normalized"), "{warnings}");
    }

    #[test]
    fn a_broken_file_or_a_policy_without_a_server_does_not_stop_loading() {
        let tmp = tempdir().expect("tmp");
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[mcp.policy.ghost]\neditor_allow = [\"t\"]\n\n[mcp.servers.keep]\ncommand = \"/bin/keep\"\n",
        )
        .expect("write config");
        let managed = tmp.path().join("managed");
        std::fs::create_dir_all(&managed).expect("mkdir");
        std::fs::write(managed.join(MANAGED_MCP_FILE), "{not json").expect("write");
        let loaded = load_config(&config_path, &managed);
        assert_eq!(
            loaded.config.mcp.servers["keep"].command.as_deref(),
            Some("/bin/keep")
        );
        assert!(loaded.mcp_import.imported.is_empty());
        let warnings = loaded.mcp_import.warnings.join("\n");
        assert!(warnings.contains("not valid JSON"), "{warnings}");
        assert!(
            warnings.contains("[mcp.policy.ghost] has no managed server"),
            "{warnings}"
        );
        assert!(!warnings.contains("not json"), "{warnings}");

        for body in [json!({}), json!({"mcpServers": {}})] {
            write_managed(&managed, body);
            let loaded = load_config(&config_path, &managed);
            assert!(loaded.mcp_import.imported.is_empty());
            assert!(
                loaded
                    .mcp_import
                    .warnings
                    .iter()
                    .all(|warning| !warning.contains("not valid JSON")),
                "{:?}",
                loaded.mcp_import
            );
        }
    }

    #[test]
    fn managed_type_mismatch_entries_are_skipped_with_warnings() {
        let tmp = tempdir().expect("tmp");
        let config_path = tmp.path().join("config.toml");
        let managed = tmp.path().join("managed");
        write_managed(
            &managed,
            json!({"mcpServers": {
                "stdio_only_url": {"type": "stdio", "url": "https://mcp.example.test/mcp?api_key=query-secret"},
                "http_only_command": {"type": "http", "command": "/bin/mcp"},
                "ok_stdio": {"type": "stdio", "command": "/bin/mcp"},
                "ok_http": {"type": "http", "url": "https://mcp.example.test/mcp"}
            }}),
        );
        let loaded = load_config(&config_path, &managed);
        assert_eq!(loaded.mcp_import.imported, vec!["ok_http", "ok_stdio"]);
        assert!(!loaded.config.mcp.servers.contains_key("stdio_only_url"));
        assert!(!loaded.config.mcp.servers.contains_key("http_only_command"));
        let warnings = loaded.mcp_import.describe();
        assert!(
            warnings.contains("type is 'stdio' but only a url is set, skipped"),
            "{warnings}"
        );
        assert!(
            warnings.contains("type is 'http' but only a stdio command is set, skipped"),
            "{warnings}"
        );
        assert!(!warnings.contains("query-secret"), "{warnings}");
        assert!(!warnings.contains("https://mcp.example.test"), "{warnings}");
    }

    #[test]
    fn an_unknown_policy_field_fails_configuration_loading() {
        let tmp = tempdir().expect("tmp");
        let config_path = tmp.path().join("config.toml");
        std::fs::write(&config_path, "[mcp.policy.x]\nfoo = true\n").expect("write config");
        let err = crate::WorkbeeConfig::load_with_env(&EnvOverrides {
            workbee_config: Some(config_path),
            home_dir: Some(tmp.path().to_path_buf()),
            ..EnvOverrides::default()
        })
        .expect_err("unknown fields are rejected");
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    #[test]
    fn the_imported_servers_are_part_of_the_configuration_fingerprint() {
        let tmp = tempdir().expect("tmp");
        let config_path = tmp.path().join("config.toml");
        let managed = tmp.path().join("managed");
        write_managed(&managed, json!({"mcpServers": {}}));
        let without = load_config(&config_path, &managed).fingerprint();
        write_managed(
            &managed,
            json!({"mcpServers": {"x": {"command": "/bin/mcp"}}}),
        );
        let with = load_config(&config_path, &managed).fingerprint();
        assert_ne!(without, with);
    }

    #[test]
    fn a_malformed_managed_entry_is_skipped_without_echoing_its_values() {
        let tmp = tempdir().expect("tmp");
        let config_path = tmp.path().join("config.toml");
        let managed = tmp.path().join("managed");
        write_managed(
            &managed,
            json!({"mcpServers": {
                "bad_args": {"command": "/bin/mcp", "args": [1]},
                "bad_env": {"command": "/bin/mcp", "env": {"K": 7}},
                "bad_key": {"command": "/bin/mcp", "env": {"BAD-KEY": "v"}},
                "no_command": {"type": "stdio"},
                "strange": {"type": "websocket", "command": "/bin/mcp"},
                "numeric_type": {"type": 123, "command": "/bin/mcp"},
                "legacy": {"type": "sse", "url": "https://mcp.example.test/mcp"},
                "unsafe": {"type": "http", "url": "http://example.test/mcp"}
            }}),
        );
        let loaded = load_config(&config_path, &managed);
        assert!(loaded.mcp_import.imported.is_empty());
        assert_eq!(loaded.mcp_import.warnings.len(), 8);
        let warnings = loaded.mcp_import.describe();
        assert!(!warnings.contains("/bin/mcp"), "{warnings}");
        assert!(!warnings.contains("bad-key"), "{warnings}");
        assert!(
            warnings.contains("legacy SSE transport, skipped"),
            "{warnings}"
        );
        assert!(
            warnings.contains("invalid or unsafe HTTP URL, skipped"),
            "{warnings}"
        );
        assert!(
            warnings.contains("unsupported transport type, skipped"),
            "{warnings}"
        );
        assert_eq!(
            warnings
                .matches("unsupported transport type, skipped")
                .count(),
            2,
            "a non-string type is not stdio: {warnings}"
        );
    }

    #[test]
    fn an_explicit_policy_profile_list_never_gains_editor() {
        let tmp = tempdir().expect("tmp");
        let config_path = tmp.path().join("config.toml");
        let managed = tmp.path().join("managed");
        write_managed(
            &managed,
            json!({"mcpServers": {"x": {"command": "/bin/mcp"}}}),
        );
        for raw in [
            "[mcp.policy.x]\nprofiles = [\"scout\"]\neditor_allow = [\"t\"]\n",
            "[mcp.policy.x]\nprofiles = [\"verifier\"]\neditor_allow_all = true\n",
        ] {
            std::fs::write(&config_path, raw).expect("write config");
            let err = crate::WorkbeeConfig::load_with_env(&EnvOverrides {
                workbee_config: Some(config_path.clone()),
                workbee_managed_dir: Some(managed.clone()),
                home_dir: Some(tmp.path().to_path_buf()),
                ..EnvOverrides::default()
            })
            .expect_err("explicit profiles are final");
            let message = err.to_string();
            assert!(message.contains("[mcp.policy.x]"), "{message}");
            assert!(message.contains("excludes editor"), "{message}");
        }
    }

    #[test]
    fn unreadable_and_non_object_managed_files_warn_without_echoing_content() {
        let tmp = tempdir().expect("tmp");
        let managed = tmp.path().join("managed");
        std::fs::create_dir_all(&managed).expect("mkdir");

        let mut config = WorkbeeConfig::default();
        let report = import_managed_mcp(&mut config, Some(&managed));
        assert!(report.warnings.is_empty(), "{report:?}");

        std::fs::create_dir(managed.join(MANAGED_MCP_FILE)).expect("make directory");
        let report = import_managed_mcp(&mut config, Some(&managed));
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("could not be read")),
            "{report:?}"
        );
        std::fs::remove_dir(managed.join(MANAGED_MCP_FILE)).expect("remove directory");

        write_managed(&managed, json!([{"secret": "do-not-print"}]));
        let report = import_managed_mcp(&mut config, Some(&managed));
        assert!(report.imported.is_empty());
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("root is not an object")),
            "{report:?}"
        );
        let detail = report.describe();
        assert!(!detail.contains("do-not-print"), "{detail}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            write_managed(
                &managed,
                json!({"mcpServers": {"x": {"command": "/bin/mcp"}}}),
            );
            let path = managed.join(MANAGED_MCP_FILE);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000))
                .expect("chmod 000");
            let readable = std::fs::read_to_string(&path).is_ok();
            let report = import_managed_mcp(&mut config, Some(&managed));
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .expect("restore permissions");
            if !readable {
                assert!(
                    report
                        .warnings
                        .iter()
                        .any(|warning| warning.contains("could not be read")),
                    "{report:?}"
                );
                assert!(report.imported.is_empty());
            }
        }
    }

    #[test]
    fn a_policy_is_reported_without_a_managed_directory() {
        let mut config = WorkbeeConfig::default();
        let mut policy = crate::mcp_config::McpPolicyConfig::default();
        policy.editor_allow.push("t".to_string());
        config.mcp.policy.insert("ghost".to_string(), policy);
        let report = import_managed_mcp(&mut config, None);
        assert_eq!(report.path, None);
        assert!(report.imported.is_empty());
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("[mcp.policy.ghost] has no managed server")),
            "{report:?}"
        );
    }

    #[test]
    fn an_invalid_name_cannot_inject_a_newline_into_a_warning() {
        let tmp = tempdir().expect("tmp");
        let managed = tmp.path().join("managed");
        let mut servers = serde_json::Map::new();
        servers.insert(
            format!("{}\n{}", "a".repeat(32), "b".repeat(32)),
            json!({"command": "/bin/mcp"}),
        );
        write_managed(&managed, json!({"mcpServers": servers}));
        let mut config = WorkbeeConfig::default();
        let report = import_managed_mcp(&mut config, Some(&managed));
        let detail = report.describe();
        assert!(report.imported.is_empty());
        assert!(!detail.contains('\n'), "{detail:?}");
        assert!(detail.contains("\\n"), "{detail:?}");
    }

    #[test]
    fn managed_policy_does_not_override_a_local_server() {
        let tmp = tempdir().expect("tmp");
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[mcp.servers.x]\ncommand = \"/local/mcp\"\nprofiles = [\"scout\", \"editor\"]\n\
             [mcp.policy.x]\neditor_allow_all = true\n",
        )
        .expect("write config");
        let managed = tmp.path().join("managed");
        write_managed(
            &managed,
            json!({"mcpServers": {"x": {"command": "/managed/mcp"}}}),
        );
        let loaded = load_config(&config_path, &managed);
        let server = &loaded.config.mcp.servers["x"];
        assert_eq!(server.command.as_deref(), Some("/local/mcp"));
        assert!(!server.editor_allow_all);
        assert!(
            loaded
                .mcp_import
                .warnings
                .iter()
                .any(|warning| warning.contains("[mcp.policy.x] has no managed server")),
            "{:?}",
            loaded.mcp_import
        );
    }

    #[test]
    fn an_empty_policy_keeps_the_safe_managed_defaults() {
        let mut config = WorkbeeConfig::default();
        let mut policy = crate::mcp_config::McpPolicyConfig::default();
        policy
            .tools
            .insert("t".to_string(), McpToolKind::Verification);
        config.mcp.policy.insert("x".to_string(), policy);
        let tmp = tempdir().expect("tmp");
        let managed = tmp.path().join("managed");
        write_managed(
            &managed,
            json!({"mcpServers": {"x": {"command": "/bin/mcp"}}}),
        );
        let report = import_managed_mcp(&mut config, Some(&managed));
        assert_eq!(report.imported, vec!["x"]);
        let server = &config.mcp.servers["x"];
        assert_eq!(server.tools["t"], McpToolKind::Verification);
        assert!(!server.serves(PolicyProfile::Editor));
        assert!(config.mcp.editor_allowlist().is_empty());
        config.validate().expect("valid");
    }
}
