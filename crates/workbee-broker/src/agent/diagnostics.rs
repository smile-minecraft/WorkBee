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

/// Runner table: marker file -> (runner name, underlying preset, fixed argv).
#[derive(Debug)]
struct RunnerSpec {
    name: &'static str,
    preset: &'static str,
    marker: &'static str,
    args: &'static [&'static str],
}

const RUNNERS: &[RunnerSpec] = &[
    RunnerSpec {
        name: "cargo",
        preset: "cargo",
        marker: "Cargo.toml",
        args: &["check", "--message-format=json", "--all-targets"],
    },
    RunnerSpec {
        name: "tsc",
        preset: "tsc",
        marker: "tsconfig.json",
        args: &["--noEmit", "--pretty", "false"],
    },
    RunnerSpec {
        name: "ruff",
        preset: "ruff",
        marker: "pyproject.toml",
        args: &["check", "--output-format=json"],
    },
    RunnerSpec {
        name: "mypy",
        preset: "mypy",
        marker: "pyproject.toml",
        args: &["--show-column-numbers", "--no-error-summary"],
    },
    RunnerSpec {
        name: "go",
        preset: "go",
        marker: "go.mod",
        args: &["vet", "./..."],
    },
];

fn spec_for(name: &str) -> Option<&'static RunnerSpec> {
    RUNNERS.iter().find(|spec| spec.name == name.trim())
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
                "unsupported diagnostics runner '{name}'; supported: cargo, tsc, ruff, mypy, go"
            ),
        })?;
        policy
            .check_run_preset(spec.preset)
            .map_err(|err| CodeModeError::HostToolError {
                tool: "tools.diagnostics".to_string(),
                message: err.to_string(),
            })?;
        return Ok(spec);
    }
    for spec in RUNNERS {
        if workspace.join(spec.marker).exists() && policy.preset_allowlist().is_allowed(spec.preset)
        {
            return Ok(spec);
        }
    }
    Err(CodeModeError::HostToolError {
        tool: "tools.diagnostics".to_string(),
        message: format!(
            "no diagnostics runner available: no Cargo.toml/tsconfig.json/pyproject.toml/go.mod marker with an allowlisted preset (allowed presets: {})",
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

fn parse_runner_output(runner: &str, stdout: &str, stderr: &str) -> Vec<DiagnosticItem> {
    match runner {
        "cargo" => parse_cargo(stdout),
        "tsc" => parse_tsc(stdout, stderr),
        "ruff" => parse_ruff(stdout),
        "mypy" => parse_mypy(stdout, stderr),
        "go" => parse_go(stdout, stderr),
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
    if runner == "cargo" || runner == "ruff" {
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
