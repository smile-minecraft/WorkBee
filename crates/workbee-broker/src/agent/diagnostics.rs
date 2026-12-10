//! Stateless structured diagnostics for `tools.diagnostics`: detect a runner from
//! workspace markers, run the matching allowlisted preset through the OS sandbox,
//! and parse compiler/linter output into one machine-readable array. No LSP daemon
//! is started; every execution still passes the preset allowlist and sandbox gates.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use workbee_codemode::{CodeModeError, DiagnosticsRequest, HostFuture};
use workbee_core::{PresetsConfig, SpillOutcome};
use workbee_sandbox::{DEFAULT_MAX_OUTPUT_BYTES, PresetRequest};

use super::host_tools::BrokerHostTools;

/// Default diagnostics kept per call when `maxDiagnostics` is omitted.
pub(crate) const DEFAULT_MAX_DIAGNOSTICS: usize = 100;
/// Hard ceiling for `maxDiagnostics`.
pub(crate) const MAX_DIAGNOSTICS: usize = 500;
/// Raw-output threshold above which the full stream is spilled for `tools.readSpill`.
const RAW_SPILL_THRESHOLD_BYTES: usize = 64 * 1024;

/// One normalized diagnostic entry returned to the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiagnosticItem {
    pub(crate) path: String,
    pub(crate) line: u64,
    pub(crate) column: Option<u64>,
    pub(crate) severity: String,
    pub(crate) code: Option<String>,
    pub(crate) message: String,
}

impl DiagnosticItem {
    pub(crate) fn to_json(&self) -> Value {
        let mut item = json!({
            "path": self.path,
            "line": self.line,
            "severity": self.severity,
            "message": self.message,
        });
        if let Some(column) = self.column {
            item["column"] = json!(column);
        }
        if let Some(code) = &self.code {
            item["code"] = json!(code);
        }
        item
    }
}

/// Runner table: marker files -> (runner name, underlying preset, fixed argv).
/// Table order is the auto-detection priority when no runner is named: the
/// existing cargo/tsc/ruff/mypy/go entries keep their historical precedence,
/// followed by eslint, biome, gradle, mvn and swift.
#[derive(Debug)]
struct RunnerSpec {
    name: &'static str,
    preset: &'static str,
    markers: &'static [&'static str],
    args: &'static [&'static str],
}

const RUNNERS: &[RunnerSpec] = &[
    RunnerSpec {
        name: "cargo",
        preset: "cargo",
        markers: &["Cargo.toml"],
        args: &["check", "--message-format=json", "--all-targets"],
    },
    RunnerSpec {
        name: "tsc",
        preset: "tsc",
        markers: &["tsconfig.json"],
        args: &["--noEmit", "--pretty", "false"],
    },
    RunnerSpec {
        name: "ruff",
        preset: "ruff",
        markers: &["pyproject.toml"],
        args: &["check", "--output-format=json"],
    },
    RunnerSpec {
        name: "mypy",
        preset: "mypy",
        markers: &["pyproject.toml"],
        args: &["--show-column-numbers", "--no-error-summary"],
    },
    RunnerSpec {
        name: "go",
        preset: "go",
        markers: &["go.mod"],
        args: &["vet", "./..."],
    },
    RunnerSpec {
        name: "eslint",
        preset: "eslint",
        markers: &[
            "eslint.config.js",
            "eslint.config.mjs",
            "eslint.config.cjs",
            "eslint.config.ts",
            "eslint.config.mts",
            "eslint.config.cts",
            ".eslintrc",
            ".eslintrc.js",
            ".eslintrc.cjs",
            ".eslintrc.json",
            ".eslintrc.yml",
            ".eslintrc.yaml",
        ],
        args: &["--format", "json"],
    },
    RunnerSpec {
        name: "biome",
        preset: "biome",
        markers: &["biome.json", "biome.jsonc"],
        args: &["check", "--reporter=json"],
    },
    // Gradle prefers the wrapper preset; the installed-gradle spec below is
    // the fallback. Both specs share the 'gradle' runner name and argv, and
    // either preset must be allowlisted before anything runs. The 'classes'
    // lifecycle task aggregates compileJava/compileKotlin (and resource
    // processing) in one invocation and, unlike naming both compile tasks,
    // also works in pure-Java or pure-Kotlin projects where one task is absent.
    RunnerSpec {
        name: "gradle",
        preset: "./gradlew",
        markers: &["gradlew"],
        args: &["classes"],
    },
    RunnerSpec {
        name: "gradle",
        preset: "gradle",
        markers: &[
            "gradlew",
            "build.gradle",
            "build.gradle.kts",
            "settings.gradle",
            "settings.gradle.kts",
        ],
        args: &["classes"],
    },
    RunnerSpec {
        name: "mvn",
        preset: "mvn",
        markers: &["pom.xml"],
        args: &["-B", "-q", "test-compile"],
    },
    RunnerSpec {
        name: "swift",
        preset: "swift",
        markers: &["Package.swift"],
        args: &["build"],
    },
];

fn spec_for(name: &str) -> Option<&'static RunnerSpec> {
    RUNNERS.iter().find(|spec| spec.name == name.trim())
}

fn spec_marked(workspace: &Path, spec: &RunnerSpec) -> bool {
    spec.markers
        .iter()
        .any(|marker| workspace.join(marker).exists())
}

fn supported_runner_names() -> String {
    let mut names: Vec<&str> = Vec::new();
    for spec in RUNNERS {
        if !names.contains(&spec.name) {
            names.push(spec.name);
        }
    }
    names.join(", ")
}

fn preset_args(spec: &RunnerSpec) -> Vec<String> {
    spec.args.iter().map(|arg| arg.to_string()).collect()
}

/// Pick the diagnostics runner: an explicit name wins; otherwise the first workspace
/// marker whose preset the active allowlist permits. Fails closed with a clear error.
fn resolve_runner(
    workspace: &Path,
    requested: Option<&str>,
    policy: &workbee_core::PolicyEngine,
) -> Result<&'static RunnerSpec, CodeModeError> {
    if let Some(name) = requested.map(str::trim) {
        let spec = spec_for(name).ok_or_else(|| CodeModeError::HostToolError {
            tool: "tools.diagnostics".to_string(),
            message: format!(
                "unsupported diagnostics runner '{name}'; supported: {}",
                supported_runner_names()
            ),
        })?;
        // A name can map to several specs (gradle: wrapper, then installed). Prefer the
        // first one that is both allowlisted and usable here; a wrapper preset only counts
        // when the wrapper file exists. Otherwise fall through to the first spec so the
        // policy error below names a concrete preset.
        let spec = RUNNERS
            .iter()
            .filter(|candidate| candidate.name == spec.name)
            .find(|candidate| {
                policy.preset_allowlist().is_allowed(candidate.preset)
                    && (!candidate.preset.starts_with("./")
                        || workspace.join(&candidate.preset[2..]).exists())
            })
            .unwrap_or(spec);
        policy
            .check_run_preset(spec.preset)
            .map_err(|err| CodeModeError::HostToolError {
                tool: "tools.diagnostics".to_string(),
                message: err.to_string(),
            })?;
        return Ok(spec);
    }
    for spec in RUNNERS {
        if spec_marked(workspace, spec) && policy.preset_allowlist().is_allowed(spec.preset) {
            return Ok(spec);
        }
    }
    Err(CodeModeError::HostToolError {
        tool: "tools.diagnostics".to_string(),
        message: format!(
            "no diagnostics runner available: no Cargo.toml/tsconfig.json/pyproject.toml/go.mod/eslint.config.*/.eslintrc*/biome.json/biome.jsonc/gradlew/build.gradle*/settings.gradle*/pom.xml/Package.swift marker with an allowlisted preset (allowed presets: {})",
            policy.preset_allowlist().describe()
        ),
    })
}

/// Lexically resolve `.`/`..` without requiring the target to exist.
fn lexical_abs(base: &Path, raw: &str) -> PathBuf {
    let candidate = {
        let path = Path::new(raw);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            base.join(path)
        }
    };
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    for component in candidate.components() {
        match component {
            std::path::Component::Prefix(prefix) => parts.push(prefix.as_os_str().to_os_string()),
            std::path::Component::RootDir => parts.push(std::ffi::OsString::from("/")),
            std::path::Component::ParentDir => {
                let _ = parts.pop();
            }
            std::path::Component::CurDir => {}
            std::path::Component::Normal(seg) => parts.push(seg.to_os_string()),
        }
    }
    let mut resolved = PathBuf::new();
    for part in parts {
        resolved.push(part);
    }
    resolved
}

/// Normalize one raw diagnostic path to a workspace-relative string.
/// Returns `None` for sensitive or out-of-workspace paths (counted as filtered).
fn normalize_path(
    workspace: &Path,
    raw: &str,
    policy: &workbee_core::PolicyEngine,
) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let resolved = lexical_abs(workspace, trimmed);
    let canonical_workspace =
        std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let relative = resolved
        .strip_prefix(&canonical_workspace)
        .ok()
        .or_else(|| resolved.strip_prefix(workspace).ok())?;
    let sensitive = policy.is_sensitive(&resolved)
        || policy.is_sensitive(relative)
        || workbee_core::is_sensitive_path(&resolved)
        || workbee_core::is_sensitive_path(relative)
        || policy
            .sensitive_policy()
            .is_blocked_in_root(&canonical_workspace, &resolved);
    if sensitive {
        return None;
    }
    Some(relative.to_string_lossy().replace('\\', "/"))
}

fn severity_rank(severity: &str) -> u8 {
    match severity {
        "error" => 0,
        "warning" => 1,
        _ => 2,
    }
}

fn sort_diagnostics(items: &mut [DiagnosticItem]) {
    items.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then(a.line.cmp(&b.line))
            .then(a.column.cmp(&b.column))
            .then(severity_rank(&a.severity).cmp(&severity_rank(&b.severity)))
            .then(a.message.cmp(&b.message))
    });
}

/// Parse Cargo `--message-format=json` stdout.
fn parse_cargo(stdout: &str) -> Vec<DiagnosticItem> {
    let mut items = Vec::new();
    for line in stdout.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if value.get("reason").and_then(Value::as_str) != Some("compiler-message") {
            continue;
        }
        let Some(message) = value.get("message") else {
            continue;
        };
        let severity = match message.get("level").and_then(Value::as_str) {
            Some("error") | Some("error: internal compiler error") => "error",
            Some("warning") => "warning",
            Some("note") | Some("help") => "note",
            _ => continue,
        };
        let text = message.get("message").and_then(Value::as_str).unwrap_or("");
        let code = message
            .get("code")
            .and_then(|code| code.get("code"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let spans = message
            .get("spans")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut emitted = false;
        for span in &spans {
            let Some(file_name) = span.get("file_name").and_then(Value::as_str) else {
                continue;
            };
            items.push(DiagnosticItem {
                path: file_name.to_string(),
                line: span.get("line_start").and_then(Value::as_u64).unwrap_or(1),
                column: span.get("column_start").and_then(Value::as_u64),
                severity: severity.to_string(),
                code: code.clone(),
                message: text.to_string(),
            });
            emitted = true;
        }
        if !emitted {
            items.push(DiagnosticItem {
                path: String::new(),
                line: 1,
                column: None,
                severity: severity.to_string(),
                code,
                message: text.to_string(),
            });
        }
    }
    items
}

/// Parse `tsc --pretty false` output (`path(line,col): error TSxxxx: message`).
fn parse_tsc(stdout: &str, stderr: &str) -> Vec<DiagnosticItem> {
    let mut items = Vec::new();
    for line in stdout.lines().chain(stderr.lines()) {
        let Some(open) = line.rfind('(') else {
            continue;
        };
        let Some(close) = line[open..].find(')') else {
            continue;
        };
        let inside = &line[open + 1..open + close];
        let mut split = inside.rsplitn(2, ',');
        let (Some(col_raw), Some(line_raw)) = (split.next(), split.next()) else {
            continue;
        };
        let (Ok(line_no), Ok(col_no)) = (
            line_raw.trim().parse::<u64>(),
            col_raw.trim().parse::<u64>(),
        ) else {
            continue;
        };
        let rest = line[open + close + 1..].trim_start_matches([' ', ':']);
        let (severity, code, message) = if let Some(after) = rest.strip_prefix("error") {
            let after = after.trim_start_matches([' ', ':']);
            let mut parts = after.splitn(2, ':');
            let code_part = parts.next().unwrap_or("").trim();
            let msg = parts.next().unwrap_or("").trim();
            (
                "error",
                Some(code_part.to_string()).filter(|text| !text.is_empty()),
                msg.to_string(),
            )
        } else if let Some(after) = rest.strip_prefix("warning") {
            let after = after.trim_start_matches([' ', ':']);
            ("warning", None, after.trim().to_string())
        } else {
            continue;
        };
        items.push(DiagnosticItem {
            path: line[..open].trim().to_string(),
            line: line_no,
            column: Some(col_no),
            severity: severity.to_string(),
            code,
            message,
        });
    }
    items
}

/// Parse Ruff `--output-format=json` output.
fn parse_ruff(stdout: &str) -> Vec<DiagnosticItem> {
    let Ok(Value::Array(entries)) = serde_json::from_str::<Value>(stdout.trim()) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in &entries {
        let Some(path) = entry.get("filename").and_then(Value::as_str) else {
            continue;
        };
        items.push(DiagnosticItem {
            path: path.to_string(),
            line: entry
                .get("location")
                .and_then(|loc| loc.get("row"))
                .and_then(Value::as_u64)
                .unwrap_or(1),
            column: entry
                .get("location")
                .and_then(|loc| loc.get("column"))
                .and_then(Value::as_u64),
            severity: "warning".to_string(),
            code: entry
                .get("code")
                .and_then(Value::as_str)
                .map(str::to_string),
            message: entry
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        });
    }
    items
}

/// Parse Mypy text output (`path:line:col: error: message [code]`).
fn parse_mypy(stdout: &str, stderr: &str) -> Vec<DiagnosticItem> {
    let mut items = Vec::new();
    for line in stdout.lines().chain(stderr.lines()) {
        let Some((path_part, rest)) = split_diagnostic_location(line) else {
            continue;
        };
        let Some((severity_word, message_part)) = rest.split_once(": ") else {
            continue;
        };
        let severity = match severity_word.trim() {
            "error" => "error",
            "warning" => "warning",
            "note" => "note",
            _ => continue,
        };
        let (mut message, mut code) = (message_part.trim().to_string(), None);
        if message.ends_with(']')
            && let Some(start) = message.rfind(" [")
        {
            code = Some(message[start + 2..message.len() - 1].to_string());
            message.truncate(start);
        }
        let (path_text, column, line_no) = path_part;
        items.push(DiagnosticItem {
            path: path_text,
            line: line_no,
            column,
            severity: severity.to_string(),
            code,
            message,
        });
    }
    items
}

type ParsedLocation = (String, Option<u64>, u64);

/// Split `path:line[:col]: rest` at the numeric location; the path itself may contain `:`.
fn split_diagnostic_location(line: &str) -> Option<(ParsedLocation, &str)> {
    let trimmed = line.trim();
    let bytes = trimmed.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b':'
            && let rest = &trimmed[idx + 1..]
            && rest.starts_with(' ')
            && let Some(parsed) = parse_path_line(&trimmed[..idx])
        {
            return Some((parsed, rest.trim_start()));
        }
        idx += 1;
    }
    None
}

fn parse_path_line(text: &str) -> Option<ParsedLocation> {
    let text = text.trim();
    let segments: Vec<&str> = text.rsplit(':').collect();
    let last = segments.first()?;
    let column_candidate: Option<u64> = if segments.len() >= 3 {
        last.trim().parse().ok()
    } else {
        None
    };
    if let Some(column) = column_candidate {
        let line_text = segments.get(1)?;
        let line_no: u64 = line_text.trim().parse().ok()?;
        let prefix = &text[..text.len() - last.len() - 1 - line_text.len() - 1];
        return Some((prefix.trim().to_string(), Some(column), line_no));
    }
    let line_no: u64 = last.trim().parse().ok()?;
    let prefix = &text[..text.len() - last.len() - 1];
    Some((prefix.trim().to_string(), None, line_no))
}

/// Parse `go vet` output (`path:line[:col]: message`).
fn parse_go(stdout: &str, stderr: &str) -> Vec<DiagnosticItem> {
    let mut items = Vec::new();
    for line in stdout.lines().chain(stderr.lines()) {
        let Some(((path, column, line_no), message)) = split_diagnostic_location(line) else {
            continue;
        };
        items.push(DiagnosticItem {
            path,
            line: line_no,
            column,
            severity: "error".to_string(),
            code: None,
            message: message.trim().to_string(),
        });
    }
    items
}

/// Parse ESLint `--format json` stdout (array of per-file results).
fn parse_eslint(stdout: &str) -> Vec<DiagnosticItem> {
    let Ok(Value::Array(files)) = serde_json::from_str::<Value>(stdout.trim()) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for file in &files {
        let Some(path) = file.get("filePath").and_then(Value::as_str) else {
            continue;
        };
        let Some(messages) = file.get("messages").and_then(Value::as_array) else {
            continue;
        };
        for message in messages {
            let severity = match message.get("severity").and_then(Value::as_u64) {
                Some(2) => "error",
                Some(1) => "warning",
                _ => "warning",
            };
            items.push(DiagnosticItem {
                path: path.to_string(),
                line: message.get("line").and_then(Value::as_u64).unwrap_or(1),
                column: message.get("column").and_then(Value::as_u64),
                severity: severity.to_string(),
                code: message
                    .get("ruleId")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                message: message
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            });
        }
    }
    items
}

/// Parse Biome `check --reporter=json` stdout.
///
/// Biome 2.x emits a root object with a 'diagnostics' array whose entries carry
/// 'category' (the rule code), 'severity' (lowercase error/warning/info),
/// 'message' (plain string), and 'location' with a workspace-relative 'path'
/// string plus 1-based 'start' {line, column}. The reporter is marked
/// experimental, so older shapes are also accepted: 'description' or rich
/// 'message' parts, and 'location.path' as an object with 'file'. Unknown
/// fields are ignored. Without a start position the line defaults to 1 and the
/// column is omitted; diagnostics without a file location become pathless
/// items so build-level failures stay visible.
fn parse_biome(stdout: &str) -> Vec<DiagnosticItem> {
    let Ok(root) = serde_json::from_str::<Value>(stdout.trim()) else {
        return Vec::new();
    };
    let Some(diagnostics) = root.get("diagnostics").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in diagnostics {
        let severity = match entry.get("severity").and_then(Value::as_str) {
            Some("error") | Some("Error") | Some("fatal") | Some("Fatal") => "error",
            Some("warning") | Some("Warning") => "warning",
            Some("info") | Some("Info") | Some("information") | Some("Information")
            | Some("hint") | Some("Hint") => "note",
            _ => continue,
        };
        let message = entry
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                entry
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .or_else(|| entry.get("message").and_then(biome_message_text))
            .unwrap_or_default();
        let code = entry
            .get("category")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .map(str::to_string);
        let location = entry.get("location");
        let path = location
            .and_then(|loc| loc.get("path"))
            .and_then(|p| p.as_str().or_else(|| p.get("file").and_then(Value::as_str)))
            .unwrap_or("")
            .to_string();
        let start = location.and_then(|loc| loc.get("start"));
        let line = start
            .and_then(|s| s.get("line"))
            .and_then(Value::as_u64)
            .unwrap_or(1);
        let column = start.and_then(|s| s.get("column")).and_then(Value::as_u64);
        items.push(DiagnosticItem {
            path,
            line,
            column,
            severity: severity.to_string(),
            code,
            message,
        });
    }
    items
}

/// Extract plain text from a Biome diagnostic 'message' value, which is
/// either a string or rich markup: an array of parts with 'content' strings.
fn biome_message_text(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        return Some(text.to_string());
    }
    let parts = value.as_array()?;
    let mut text = String::new();
    for part in parts {
        if let Some(chunk) = part.get("content").and_then(Value::as_str) {
            text.push_str(chunk);
        }
    }
    Some(text)
}

/// Parse one Gradle compiler line (javac or kotlinc).
///
/// javac:   '/path/File.java:12: error: message' (also ': warning:')
/// kotlinc: 'e: file:///path/File.kt:12:34 message' or
///          'e: /path/File.kt: (12, 34): message' ('w:' = warning).
fn parse_gradle_line(line: &str) -> Option<DiagnosticItem> {
    let trimmed = line.trim();
    if let Some(rest) = trimmed
        .strip_prefix("e: ")
        .or_else(|| trimmed.strip_prefix("w: "))
    {
        let severity = if trimmed.starts_with('e') {
            "error"
        } else {
            "warning"
        };
        return parse_kotlinc_location(rest).map(|(path, line_no, column, message)| {
            DiagnosticItem {
                path,
                line: line_no,
                column,
                severity: severity.to_string(),
                code: None,
                message,
            }
        });
    }
    if let Some((path_part, rest)) = split_diagnostic_location(trimmed) {
        let (severity_word, message_part) = rest.split_once(": ")?;
        let severity = match severity_word.trim() {
            "error" => "error",
            "warning" => "warning",
            _ => return None,
        };
        let (path_text, column, line_no) = path_part;
        return Some(DiagnosticItem {
            path: path_text,
            line: line_no,
            column,
            severity: severity.to_string(),
            code: None,
            message: message_part.trim().to_string(),
        });
    }
    None
}

/// Parse the location part of a kotlinc line after the 'e: '/'w: ' prefix.
fn parse_kotlinc_location(rest: &str) -> Option<(String, u64, Option<u64>, String)> {
    let rest = rest.trim();
    let rest = rest.strip_prefix("file://").unwrap_or(rest);
    // Kotlin bracket form: '/path/File.kt: (12, 34): message'.
    if let Some(open) = rest.rfind('(')
        && let Some(close_rel) = rest[open..].find(')')
    {
        let close = open + close_rel;
        let inside = rest[open + 1..close].trim();
        let mut parts = inside.splitn(2, ',');
        if let (Some(line_raw), Some(col_raw)) = (parts.next(), parts.next())
            && let (Ok(line_no), Ok(column)) = (
                line_raw.trim().parse::<u64>(),
                col_raw.trim().parse::<u64>(),
            )
        {
            let path_text = rest[..open].trim().trim_end_matches(':').trim();
            let message = rest[close + 1..].trim().trim_start_matches(':').trim();
            if !path_text.is_empty() {
                return Some((
                    path_text.to_string(),
                    line_no,
                    Some(column),
                    message.to_string(),
                ));
            }
        }
    }
    if let Some(((path_text, column, line_no), message)) = split_diagnostic_location(rest) {
        if path_text.is_empty() {
            return None;
        }
        return Some((path_text, line_no, column, message.trim().to_string()));
    }
    // kotlinc prints 'file:line:col message' (space, not ': ') after the
    // location, which split_diagnostic_location requires.
    let (head, tail) = rest.split_once(' ')?;
    let (path_text, column, line_no) = parse_path_line(head)?;
    if path_text.is_empty() {
        return None;
    }
    Some((path_text, line_no, column, tail.trim().to_string()))
}

/// Parse Gradle (`classes`) combined output: javac and kotlinc diagnostics.
fn parse_gradle(stdout: &str, stderr: &str) -> Vec<DiagnosticItem> {
    stdout
        .lines()
        .chain(stderr.lines())
        .filter_map(parse_gradle_line)
        .collect()
}

/// Parse Maven `test-compile` output ('[ERROR] /path/File.java:[line,col] message').
fn parse_mvn(stdout: &str, stderr: &str) -> Vec<DiagnosticItem> {
    let mut items = Vec::new();
    for line in stdout.lines().chain(stderr.lines()) {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("[ERROR]") else {
            continue;
        };
        let rest = rest.trim();
        let Some(open) = rest.rfind('[') else {
            continue;
        };
        let Some(close_rel) = rest[open..].find(']') else {
            continue;
        };
        let close = open + close_rel;
        let inside = rest[open + 1..close].trim();
        let mut parts = inside.splitn(2, ',');
        let (Some(line_raw), Some(col_raw)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(line_no), Ok(column)) = (
            line_raw.trim().parse::<u64>(),
            col_raw.trim().parse::<u64>(),
        ) else {
            continue;
        };
        let path_text = rest[..open].trim().trim_end_matches(':').trim();
        if path_text.is_empty() {
            continue;
        }
        items.push(DiagnosticItem {
            path: path_text.to_string(),
            line: line_no,
            column: Some(column),
            severity: "error".to_string(),
            code: None,
            message: rest[close + 1..].trim().to_string(),
        });
    }
    items
}

/// Remove ANSI CSI escape sequences (`ESC [ ... final-byte`).
fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('\x40'..='\x7e').contains(&next) {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

/// Parse SwiftPM `swift build` output ('path:line:col: error|warning: message').
/// The Swift driver colors diagnostics even when stdout is not a terminal, so
/// ANSI escapes are stripped first.
fn parse_swift(stdout: &str, stderr: &str) -> Vec<DiagnosticItem> {
    let mut items = Vec::new();
    for raw_line in stdout.lines().chain(stderr.lines()) {
        let line = strip_ansi(raw_line);
        let Some((path_part, rest)) = split_diagnostic_location(&line) else {
            continue;
        };
        let Some((severity_word, message_part)) = rest.split_once(": ") else {
            continue;
        };
        let severity = match severity_word.trim() {
            "error" => "error",
            "warning" => "warning",
            "note" => "note",
            _ => continue,
        };
        let (path_text, column, line_no) = path_part;
        if path_text.is_empty() {
            continue;
        }
        items.push(DiagnosticItem {
            path: path_text,
            line: line_no,
            column,
            severity: severity.to_string(),
            code: None,
            message: message_part.trim().to_string(),
        });
    }
    items
}
fn parse_runner_output(runner: &str, stdout: &str, stderr: &str) -> Vec<DiagnosticItem> {
    match runner {
        "cargo" => parse_cargo(stdout),
        "tsc" => parse_tsc(stdout, stderr),
        "ruff" => parse_ruff(stdout),
        "mypy" => parse_mypy(stdout, stderr),
        "go" => parse_go(stdout, stderr),
        "eslint" => parse_eslint(stdout),
        "biome" => parse_biome(stdout),
        "gradle" => parse_gradle(stdout, stderr),
        "mvn" => parse_mvn(stdout, stderr),
        "swift" => parse_swift(stdout, stderr),
        _ => Vec::new(),
    }
}

/// Filter, count, sort and truncate normalized diagnostics.
/// Pathless entries (build failures without a span) are kept verbatim and never counted
/// as sensitive-filtered.
fn finalize_diagnostics(
    raw: Vec<DiagnosticItem>,
    workspace: &Path,
    policy: &workbee_core::PolicyEngine,
    include_warnings: bool,
    max_diagnostics: usize,
) -> (Vec<DiagnosticItem>, usize, usize, usize, bool) {
    let mut kept: Vec<DiagnosticItem> = Vec::new();
    let mut filtered_sensitive = 0usize;
    let mut error_count = 0usize;
    let mut warning_count = 0usize;
    for mut item in raw {
        if item.path.trim().is_empty() {
            match item.severity.as_str() {
                "error" => error_count += 1,
                "warning" => warning_count += 1,
                _ => {}
            }
            kept.push(item);
            continue;
        }
        let Some(normalized) = normalize_path(workspace, &item.path, policy) else {
            filtered_sensitive += 1;
            continue;
        };
        item.path = normalized;
        match item.severity.as_str() {
            "error" => error_count += 1,
            "warning" => warning_count += 1,
            _ => {}
        }
        kept.push(item);
    }
    sort_diagnostics(&mut kept);
    if !include_warnings {
        kept.retain(|item| item.severity == "error");
    }
    let truncated = kept.len() > max_diagnostics;
    kept.truncate(max_diagnostics);
    (
        kept,
        error_count,
        warning_count,
        filtered_sensitive,
        truncated,
    )
}

/// Timeout for one diagnostics run: the configured ceiling, cut to what remains of the session.
fn diagnostics_timeout(ceiling: Duration, session_deadline: tokio::time::Instant) -> Duration {
    ceiling
        .min(session_deadline.saturating_duration_since(tokio::time::Instant::now()))
        .max(Duration::from_secs(1))
}

/// Decide whether the raw combined output must be spilled for later `readSpill` access.
fn raw_needs_spill(stdout: &str, stderr: &str, any_unparsed_error_line: bool) -> bool {
    stdout.len() + stderr.len() > RAW_SPILL_THRESHOLD_BYTES || any_unparsed_error_line
}

fn has_unparsed_error_line(runner: &str, stdout: &str, stderr: &str) -> bool {
    if runner == "cargo" || runner == "ruff" || runner == "eslint" || runner == "biome" {
        return false;
    }
    let combined = format!("{stdout}\n{stderr}");
    let has_error_word = combined
        .lines()
        .any(|line| line.contains("error") || line.contains("Error"));
    let parsed = parse_runner_output(runner, stdout, stderr);
    has_error_word && parsed.iter().all(|item| item.severity != "error")
}

/// Broker entry point for `tools.diagnostics`.
pub(super) fn diagnostics<'a>(
    host: &'a BrokerHostTools,
    req: DiagnosticsRequest,
) -> HostFuture<'a, Value> {
    Box::pin(async move {
        let spec = resolve_runner(&host.workspace, req.runner.as_deref(), &host.policy)?;
        host.policy
            .check_run_preset(spec.preset)
            .map_err(|err| CodeModeError::HostToolError {
                tool: "tools.diagnostics".to_string(),
                message: err.to_string(),
            })?;
        let include_warnings = req.include_warnings.unwrap_or(true);
        let max_diagnostics = req
            .max_diagnostics
            .unwrap_or(DEFAULT_MAX_DIAGNOSTICS)
            .min(MAX_DIAGNOSTICS);
        let is_readonly = PresetsConfig::is_readonly_preset(spec.preset);
        if !is_readonly {
            host.exploration_mutation();
        }
        let permit =
            host.scheduler
                .acquire_exec()
                .await
                .map_err(|err| CodeModeError::HostToolError {
                    tool: "tools.diagnostics".to_string(),
                    message: err.to_string(),
                })?;
        host.meter
            .add_exec_queue_wait(permit.queue_wait().as_millis() as u64);
        host.meter
            .add_ram_throttle(permit.ram_wait().as_millis() as u64);
        let request = PresetRequest {
            preset: spec.preset.to_string(),
            args: preset_args(spec),
            env: host.env.clone(),
            timeout: diagnostics_timeout(host.preset_timeout, host.session_deadline),
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        };
        let output = host
            .sandbox
            .run_preset(&request, host.cancel.child_token())
            .await
            .map_err(|err| CodeModeError::HostToolError {
                tool: "tools.diagnostics".to_string(),
                message: err.to_string(),
            })?;
        if output.cancelled {
            return Err(CodeModeError::Cancelled);
        }
        host.meter
            .record_preset_run(request.preset.clone(), output.exit_code.unwrap_or(-1));
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let unparsed = has_unparsed_error_line(spec.name, &stdout, &stderr);
        let raw = parse_runner_output(spec.name, &stdout, &stderr);
        let (items, error_count, warning_count, filtered_sensitive, truncated) =
            finalize_diagnostics(
                raw,
                &host.workspace,
                &host.policy,
                include_warnings,
                max_diagnostics,
            );
        let diagnostics: Vec<Value> = items.iter().map(DiagnosticItem::to_json).collect();
        let mut value = json!({
            "runner": spec.name,
            "preset": spec.preset,
            "exitCode": output.exit_code,
            "timedOut": output.timed_out,
            "errorCount": error_count,
            "warningCount": warning_count,
            "diagnostics": diagnostics,
            "filteredSensitive": filtered_sensitive,
            "truncated": truncated,
        });
        if output.stdout_truncated || output.stderr_truncated {
            value["truncated"] = json!(true);
        }
        if raw_needs_spill(&stdout, &stderr, unparsed) {
            let combined = format!("{stdout}\n{stderr}");
            if let Ok(SpillOutcome::Spilled(preview)) = host
                .spill_guard
                .spill_if_needed_shared("diagnostics-raw", &combined)
            {
                value["rawSpillId"] = json!(preview.spill_id());
            }
        }
        if !is_readonly {
            host.cache.invalidate_search_results(&host.workspace);
        }
        Ok(value)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use workbee_core::{PolicyConfig, PolicyEngine, PolicyProfile, PresetsConfig};

    fn policy_for(root: &Path, profile: PolicyProfile, presets: PresetsConfig) -> PolicyEngine {
        PolicyEngine::new(PolicyConfig {
            profile,
            worktree_root: root.to_path_buf(),
            scope_paths: vec!["**".to_string()],
            session_temp_dir: None,
            allow_in_place: true,
            network_access: workbee_core::NetworkAccess::Deny,
            presets,
            mcp_allowlist: Default::default(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: false,
        })
        .expect("policy")
    }

    #[test]
    fn parse_all_runners_and_filters() {
        let dir = tempfile::tempdir().expect("dir");
        std::fs::create_dir_all(dir.path().join("src")).expect("src");
        let policy = policy_for(dir.path(), PolicyProfile::Editor, PresetsConfig::default());
        let cargo_out = r#"{"reason":"compiler-message","message":{"level":"error","code":{"code":"E0308"},"message":"mismatched types","spans":[{"file_name":"src/main.rs","line_start":10,"line_end":10,"column_start":5,"column_end":9,"is_primary":true}]}}"#;
        let items = parse_cargo(cargo_out);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].code.as_deref(), Some("E0308"));
        assert_eq!(items[0].line, 10);

        let tsc_out =
            "src/app.ts(12,7): error TS2322: Type 'string' is not assignable to type 'number'.";
        let tsc_items = parse_tsc(tsc_out, "");
        assert_eq!(tsc_items[0].severity, "error");
        assert_eq!(tsc_items[0].code.as_deref(), Some("TS2322"));
        assert_eq!(tsc_items[0].column, Some(7));

        let ruff_out = r#"[{"filename":"/ws/pkg/a.py","code":"F401","message":"`os` imported but unused","location":{"row":3,"column":8}}]"#;
        let ruff_items = parse_ruff(ruff_out);
        assert_eq!(ruff_items[0].severity, "warning");
        assert_eq!(ruff_items[0].code.as_deref(), Some("F401"));

        let mypy_out = "pkg/a.py:7:5: error: Incompatible types in assignment [assignment]";
        let mypy_items = parse_mypy(mypy_out, "");
        assert_eq!(mypy_items[0].severity, "error");
        assert_eq!(mypy_items[0].code.as_deref(), Some("assignment"));
        assert_eq!(mypy_items[0].column, Some(5));

        let go_out = "./main.go:12:9: undefined: x";
        let go_items = parse_go(go_out, "");
        assert_eq!(go_items[0].severity, "error");
        assert_eq!(go_items[0].path, "./main.go");

        let (kept, errors, warnings, filtered, truncated) = finalize_diagnostics(
            vec![
                DiagnosticItem {
                    path: "src/main.rs".into(),
                    line: 1,
                    column: Some(1),
                    severity: "error".into(),
                    code: None,
                    message: "e".into(),
                },
                DiagnosticItem {
                    path: "src/main.rs".into(),
                    line: 2,
                    column: Some(1),
                    severity: "warning".into(),
                    code: None,
                    message: "w".into(),
                },
                DiagnosticItem {
                    path: ".env".into(),
                    line: 1,
                    column: None,
                    severity: "error".into(),
                    code: None,
                    message: "secret".into(),
                },
                DiagnosticItem {
                    path: "../outside.rs".into(),
                    line: 1,
                    column: None,
                    severity: "error".into(),
                    code: None,
                    message: "outside".into(),
                },
            ],
            dir.path(),
            &policy,
            true,
            1,
        );
        assert_eq!(kept.len(), 1);
        assert!(truncated);
        assert_eq!(errors, 1);
        assert_eq!(warnings, 1);
        assert_eq!(filtered, 2);
    }

    #[test]
    fn resolve_runner_uses_markers_and_allowlist() {
        let dir = tempfile::tempdir().expect("dir");
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").expect("marker");
        let presets = PresetsConfig {
            editor: vec!["cargo".to_string()],
            ..PresetsConfig::default()
        };
        let policy = policy_for(dir.path(), PolicyProfile::Editor, presets);
        let spec = resolve_runner(dir.path(), None, &policy).expect("cargo resolves");
        assert_eq!(spec.name, "cargo");
        assert!(
            resolve_runner(dir.path(), Some("go"), &policy).is_err(),
            "go preset is not allowlisted"
        );

        let empty = tempfile::tempdir().expect("dir");
        let err = resolve_runner(empty.path(), None, &policy).expect_err("no marker must fail");
        assert!(err.to_string().contains("no diagnostics runner"), "{err}");
    }

    #[test]
    fn parse_new_runners_and_filters() {
        let dir = tempfile::tempdir().expect("dir");
        let policy = policy_for(dir.path(), PolicyProfile::Editor, PresetsConfig::default());
        let ws = dir.path().to_string_lossy().replace('\\', "/");

        // ESLint JSON: severity 2 -> error, 1 -> warning, ruleId -> code.
        let eslint_out = format!(
            r#"[{{"filePath":"{ws}/src/app.ts","messages":[{{"ruleId":"no-unused-vars","severity":2,"line":12,"column":7,"message":"'x' is defined but never used."}},{{"ruleId":"eqeqeq","severity":1,"line":3,"column":9,"message":"Expected ===."}}],"errorCount":1,"warningCount":1}}]"#
        );
        let items = parse_eslint(&eslint_out);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].severity, "error");
        assert_eq!(items[0].code.as_deref(), Some("no-unused-vars"));
        assert_eq!(items[0].line, 12);
        assert_eq!(items[0].column, Some(7));
        assert_eq!(items[1].severity, "warning");
        let (kept, errors, warnings, filtered, _) =
            finalize_diagnostics(items.clone(), dir.path(), &policy, true, 100);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].path, "src/app.ts");
        assert_eq!((errors, warnings, filtered), (1, 1, 0));

        // Biome JSON reporter: unknown fields tolerated, rich message fallback.
        let biome_value = serde_json::json!({
            "summary": { "errors": 1 },
            "diagnostics": [
                {
                    "category": "lint/correctness/noUnusedVariables",
                    "severity": "warning",
                    "description": "This function NaN is unused.",
                    "message": [{ "content": "rich " }],
                    "location": {
                        "path": { "file": format!("{ws}/src/b.ts") },
                        "span": [41, 46],
                        "sourceCode": null
                    },
                    "tags": [],
                    "futureField": {}
                },
                {
                    "category": "format",
                    "severity": "error",
                    "message": [
                        { "content": "Formatter would have " },
                        { "content": "printed:" }
                    ],
                    "location": {
                        "path": { "file": format!("{ws}/src/b.ts") },
                        "span": null
                    }
                }
            ],
            "command": "check"
        });
        let biome_out = biome_value.to_string();
        let items = parse_biome(&biome_out);
        assert_eq!(items.len(), 2, "{items:?}");
        assert_eq!(items[0].severity, "warning");
        assert_eq!(
            items[0].code.as_deref(),
            Some("lint/correctness/noUnusedVariables")
        );
        assert_eq!(items[0].message, "This function NaN is unused.");
        // Legacy byte spans are not columns; without 'start' the column is omitted.
        assert_eq!(items[0].line, 1);
        assert_eq!(items[0].column, None);
        assert_eq!(items[1].severity, "error");
        assert_eq!(items[1].code.as_deref(), Some("format"));
        assert_eq!(items[1].message, "Formatter would have printed:");
        assert_eq!(items[1].column, None);
        let (kept, errors, warnings, filtered, _) =
            finalize_diagnostics(items, dir.path(), &policy, true, 100);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].path, "src/b.ts");
        assert_eq!((errors, warnings, filtered), (1, 1, 0));

        // Gradle: javac line, both kotlinc forms, warning prefix.
        let gradle_out = format!(
            "{ws}/src/Main.java:12: error: cannot find symbol\n{ws}/src/Main.java:20: warning: deprecated API used\ne: file://{ws}/src/App.kt:3:14 Unresolved reference: foo\nw: {ws}/src/Legacy.kt: (7, 2): parameter is never used\n> Task :compileJava FAILED"
        );
        let items = parse_gradle(&gradle_out, "");
        assert_eq!(items.len(), 4, "{items:?}");
        assert_eq!(items[0].line, 12);
        assert_eq!(items[0].column, None);
        assert_eq!(items[0].severity, "error");
        assert_eq!(items[0].message, "cannot find symbol");
        assert_eq!(items[1].severity, "warning");
        assert_eq!(items[2].line, 3);
        assert_eq!(items[2].column, Some(14));
        assert_eq!(items[2].message, "Unresolved reference: foo");
        assert_eq!(items[3].severity, "warning");
        assert_eq!(items[3].line, 7);
        assert_eq!(items[3].column, Some(2));
        assert_eq!(items[3].message, "parameter is never used");
        let (kept, _, _, filtered, _) = finalize_diagnostics(items, dir.path(), &policy, true, 100);
        assert_eq!(kept.len(), 4);
        assert_eq!(kept[0].path, "src/App.kt");
        assert_eq!(filtered, 0);

        // Maven: only [ERROR] location lines are parsed.
        let mvn_out = format!(
            "[ERROR] {ws}/src/main/java/app/Main.java:[12,34] cannot find symbol\n[INFO] BUILD FAILURE"
        );
        let items = parse_mvn(&mvn_out, "");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].line, 12);
        assert_eq!(items[0].column, Some(34));
        assert_eq!(items[0].severity, "error");
        let (kept, errors, _, filtered, _) =
            finalize_diagnostics(items, dir.path(), &policy, true, 100);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].path, "src/main/java/app/Main.java");
        assert_eq!((errors, filtered), (1, 0));

        // Swift: path:line:col: severity: message.
        let swift_out = format!(
            "{ws}/Sources/App/main.swift:12:7: error: cannot find 'x' in scope\n{ws}/Sources/App/main.swift:3:9: warning: initialization of immutable value was never used"
        );
        let items = parse_swift(&swift_out, "");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].severity, "error");
        assert_eq!(items[0].line, 12);
        assert_eq!(items[0].column, Some(7));
        assert_eq!(items[1].severity, "warning");
        let (kept, errors, warnings, _, _) =
            finalize_diagnostics(items, dir.path(), &policy, true, 100);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].path, "Sources/App/main.swift");
        assert_eq!((errors, warnings), (1, 1));

        // Sensitive and out-of-workspace paths are filtered by finalize.
        let sensitive_out = serde_json::json!([{
            "filePath": format!("{ws}/.env"),
            "messages": [{
                "ruleId": "x",
                "severity": 2,
                "line": 1,
                "column": 1,
                "message": "leak"
            }]
        }])
        .to_string();

        let items = parse_eslint(&sensitive_out);
        let (kept, _, _, filtered, _) = finalize_diagnostics(items, dir.path(), &policy, true, 100);
        assert!(kept.is_empty());
        assert_eq!(filtered, 1);
        let outside = parse_swift("/etc/passwd.swift:1:1: error: boom", "");
        let (kept, _, _, filtered, _) =
            finalize_diagnostics(outside, dir.path(), &policy, true, 100);
        assert!(kept.is_empty());
        assert_eq!(filtered, 1);

        // Raw-output spill threshold still applies to the new runners.
        let big = "x".repeat(RAW_SPILL_THRESHOLD_BYTES + 1);
        assert!(raw_needs_spill(&big, "", false));
    }

    /// Colored lines captured from a real `swift build` (Swift 6, piped output).
    #[test]
    fn parse_swift_strips_ansi_colors() {
        let out = "error: SwiftCompile normal arm64 failed with a nonzero exit code.\n/ws/Sources/App/main.swift:2:7: \x1b[1;31merror: \x1b[1;39mcannot find 'zzz' in scope\x1b[0;0m\n  \x1b[0;36m|\x1b[0;0m       `- \x1b[1;31merror: \x1b[1;39mcannot find 'zzz' in scope\x1b[0;0m\nerror: Build failed";
        let items = parse_swift(out, "");
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0].path, "/ws/Sources/App/main.swift");
        assert_eq!(items[0].line, 2);
        assert_eq!(items[0].column, Some(7));
        assert_eq!(items[0].severity, "error");
        assert_eq!(items[0].message, "cannot find 'zzz' in scope");
    }

    /// Shape captured from a real `biome check --reporter=json` run (Biome 2.5.14).
    #[test]
    fn parse_biome_2x_reporter_output() {
        let out = r#"{"summary":{"changed":0,"unchanged":2,"errors":2,"warnings":1},"diagnostics":[{"severity":"warning","message":"This function foo is unused.","category":"lint/correctness/noUnusedVariables","location":{"path":"src/b.js","start":{"line":3,"column":10},"end":{"line":3,"column":13}},"advices":[]},{"severity":"error","message":"Using == may be unsafe if you are relying on type coercion.","category":"lint/suspicious/noDoubleEquals","location":{"path":"src/b.js","start":{"line":5,"column":9},"end":{"line":5,"column":11}},"advices":[]},{"severity":"error","message":"Formatter would have printed the following content:","category":"format","location":{"path":"src/b.js","start":{"line":1,"column":2},"end":{"line":1,"column":2}},"advices":[]}],"command":"check"}"#;
        let items = parse_biome(out);
        assert_eq!(items.len(), 3, "{items:?}");
        assert_eq!(items[0].path, "src/b.js");
        assert_eq!(items[0].line, 3);
        assert_eq!(items[0].column, Some(10));
        assert_eq!(items[0].severity, "warning");
        assert_eq!(items[0].message, "This function foo is unused.");
        assert_eq!(items[1].severity, "error");
        assert_eq!(items[1].line, 5);
        assert_eq!(
            items[1].code.as_deref(),
            Some("lint/suspicious/noDoubleEquals")
        );

        let dir = tempfile::tempdir().expect("dir");
        let policy = policy_for(dir.path(), PolicyProfile::Editor, PresetsConfig::default());
        let (kept, errors, warnings, filtered, _) =
            finalize_diagnostics(items, dir.path(), &policy, true, 100);
        assert_eq!(kept.len(), 3);
        assert!(kept.iter().all(|item| item.path == "src/b.js"));
        assert_eq!((errors, warnings, filtered), (2, 1, 0));

        let sensitive = r#"{"diagnostics":[{"severity":"error","message":"x","category":"parse","location":{"path":".env","start":{"line":1,"column":1}}}]}"#;
        let (kept, _, _, filtered, _) =
            finalize_diagnostics(parse_biome(sensitive), dir.path(), &policy, true, 100);
        assert!(kept.is_empty());
        assert_eq!(filtered, 1);
    }

    #[test]
    fn auto_detect_new_markers_and_gradle_fallback() {
        // Each new marker resolves to its runner when that preset is allowlisted.
        let cases: &[(&str, &str, &str)] = &[
            ("eslint.config.mjs", "eslint", "eslint"),
            (".eslintrc.json", "eslint", "eslint"),
            ("biome.jsonc", "biome", "biome"),
            ("pom.xml", "mvn", "mvn"),
            ("Package.swift", "swift", "swift"),
        ];
        for (marker, preset, runner) in cases {
            let dir = tempfile::tempdir().expect("dir");
            std::fs::write(dir.path().join(marker), "").expect("marker");
            let presets = PresetsConfig {
                editor: vec![(*preset).to_string()],
                ..PresetsConfig::default()
            };
            let policy = policy_for(dir.path(), PolicyProfile::Editor, presets);
            let spec = resolve_runner(dir.path(), None, &policy)
                .unwrap_or_else(|e| panic!("{marker} should resolve to {runner}: {e}"));
            assert_eq!(spec.name, *runner, "{marker}");
            assert_eq!(spec.preset, *preset, "{marker}");
        }

        // Gradle: the wrapper wins when both presets are allowed and gradlew exists.
        let dir = tempfile::tempdir().expect("dir");
        std::fs::write(dir.path().join("gradlew"), "").expect("wrapper");
        std::fs::write(dir.path().join("build.gradle.kts"), "").expect("build");
        let presets = PresetsConfig {
            editor: vec!["./gradlew".to_string(), "gradle".to_string()],
            ..PresetsConfig::default()
        };
        let policy = policy_for(dir.path(), PolicyProfile::Editor, presets);
        let spec = resolve_runner(dir.path(), None, &policy).expect("gradle resolves");
        assert_eq!(spec.name, "gradle");
        assert_eq!(spec.preset, "./gradlew");
        assert_eq!(spec.args, &["classes"]);

        // Gradle: without the wrapper preset, an allowlisted installed
        // 'gradle' is the fallback; without either preset it fails closed.
        let presets = PresetsConfig {
            editor: vec!["gradle".to_string()],
            ..PresetsConfig::default()
        };
        let policy = policy_for(dir.path(), PolicyProfile::Editor, presets);
        let spec = resolve_runner(dir.path(), None, &policy).expect("gradle resolves");
        assert_eq!(spec.preset, "gradle");
        let presets = PresetsConfig {
            editor: vec!["rg".to_string()],
            ..PresetsConfig::default()
        };
        let policy = policy_for(dir.path(), PolicyProfile::Editor, presets);
        assert!(resolve_runner(dir.path(), None, &policy).is_err());
        assert!(resolve_runner(dir.path(), Some("gradle"), &policy).is_err());

        // Explicit 'gradle' with only the installed preset allowlisted uses it.
        let presets = PresetsConfig {
            editor: vec!["gradle".to_string()],
            ..PresetsConfig::default()
        };
        let policy = policy_for(dir.path(), PolicyProfile::Editor, presets);
        let spec = resolve_runner(dir.path(), Some("gradle"), &policy).expect("explicit gradle");
        assert_eq!(spec.preset, "gradle");

        // Explicit 'gradle' without a wrapper file skips './gradlew' even when allowlisted.
        let no_wrapper = tempfile::tempdir().expect("dir");
        std::fs::write(no_wrapper.path().join("build.gradle"), "").expect("build");
        let presets = PresetsConfig {
            editor: vec!["./gradlew".to_string(), "gradle".to_string()],
            ..PresetsConfig::default()
        };
        let policy = policy_for(no_wrapper.path(), PolicyProfile::Editor, presets);
        let spec =
            resolve_runner(no_wrapper.path(), Some("gradle"), &policy).expect("explicit gradle");
        assert_eq!(spec.preset, "gradle");

        // Historical precedence is unchanged: cargo beats a JS marker.
        let dir = tempfile::tempdir().expect("dir");
        std::fs::write(dir.path().join("Cargo.toml"), "").expect("cargo");
        std::fs::write(dir.path().join("biome.json"), "{}").expect("biome");
        let presets = PresetsConfig {
            editor: vec!["cargo".to_string(), "biome".to_string()],
            ..PresetsConfig::default()
        };
        let policy = policy_for(dir.path(), PolicyProfile::Editor, presets);
        let spec = resolve_runner(dir.path(), None, &policy).expect("cargo wins");
        assert_eq!(spec.name, "cargo");

        // New runners fail closed when their preset is not allowlisted,
        // both via auto-detection and via an explicit runner name.
        for runner in ["eslint", "biome", "gradle", "mvn", "swift"] {
            let dir = tempfile::tempdir().expect("dir");
            let policy = policy_for(
                dir.path(),
                PolicyProfile::Editor,
                PresetsConfig {
                    editor: vec!["rg".to_string()],
                    ..PresetsConfig::default()
                },
            );
            assert!(
                resolve_runner(dir.path(), Some(runner), &policy).is_err(),
                "{runner} preset is not allowlisted"
            );
        }
    }
    #[test]
    fn diagnostics_rejects_when_preset_not_allowlisted() {
        let dir = tempfile::tempdir().expect("dir");
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").expect("marker");
        let presets = PresetsConfig {
            editor: vec!["rg".to_string()],
            ..PresetsConfig::default()
        };
        let policy = policy_for(dir.path(), PolicyProfile::Editor, presets);
        assert!(
            resolve_runner(dir.path(), None, &policy).is_err(),
            "auto-detect must fail closed"
        );
        assert!(
            resolve_runner(dir.path(), Some("cargo"), &policy).is_err(),
            "explicit cargo must fail closed"
        );
    }
}
