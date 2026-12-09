//! Side-channel observation of host calls made inside `execute_code`.
//!
//! A sandbox observer never feeds data back to JavaScript and never enters the model
//! conversation. It only receives a compact description of actions with side effects so a
//! broker IPC client can render per-action tool cards next to the outer `execute_code` card.

use std::fmt::Debug;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

/// Maximum text kept in one side-channel diff (64 KiB).
pub const MAX_OBSERVED_DIFF_BYTES: usize = 64 * 1024;
/// Maximum side-channel text preview for commands and failures.
pub const MAX_OBSERVED_PREVIEW_CHARS: usize = 480;
/// Maximum number of individual action events before the broker collapses them into a summary.
pub const MAX_OBSERVED_ACTIONS: usize = 32;

/// ACP-style category of one observed sandbox action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxActionKind {
    Edit,
    Delete,
    Move,
    Execute,
    PublishPr,
    /// Collapsed summary card; carries no file or command detail.
    Other,
    /// Kind added by a newer producer; maps to a generic ACP card instead of failing the event.
    #[serde(other)]
    Unknown,
}

/// Whether an action is opening or settling its card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxActionPhase {
    Started,
    Finished,
}

/// One side-channel event for a single host call inside `execute_code`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SandboxActionEvent {
    /// Stable id of this action within one `execute_code` call.
    pub action_id: String,
    /// One-based index of the host call inside the script.
    pub step: u32,
    /// Tool that produced the action (`editFile`, `runPreset`, ...).
    pub tool_name: String,
    /// ACP card category.
    pub kind: SandboxActionKind,
    pub phase: SandboxActionPhase,
    /// Whether the settled action succeeded. Always `true` while starting.
    pub success: bool,
    /// Human-readable title, already bounded.
    pub title: String,
    /// Affected paths. They may be relative here; the broker resolves them to absolute paths.
    #[serde(default)]
    pub paths: Vec<PathBuf>,
    /// One-based changed lines, from the host tool result.
    #[serde(default)]
    pub lines: Vec<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Concrete command line behind an `Execute` action (`runPreset`), already bounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Process exit code reported for an `Execute` action, when the host returned one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Whether an `Execute` action hit its own timeout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timed_out: Option<bool>,
    /// Set when text was cut for size or safety.
    pub truncated: bool,
    /// Set when many actions in one script were collapsed into this card.
    pub summary: bool,
}

impl SandboxActionEvent {
    fn new(action_id: String, step: u32, tool_name: &str, kind: SandboxActionKind) -> Self {
        Self {
            action_id,
            step,
            tool_name: tool_name.to_string(),
            kind,
            phase: SandboxActionPhase::Started,
            success: true,
            title: String::new(),
            paths: Vec::new(),
            lines: Vec::new(),
            old_text: None,
            new_text: None,
            output_preview: None,
            error: None,
            url: None,
            command: None,
            exit_code: None,
            timed_out: None,
            truncated: false,
            summary: false,
        }
    }
}

/// Receives actions from one sandbox run. Implementations live in the broker; the sandbox only
/// knows this narrow, infallible interface so observation can never alter tool behavior.
pub trait SandboxActionObserver: Debug + Send + Sync {
    fn on_action(&self, event: SandboxActionEvent);
    fn on_read_only_call(&self);
    /// Called once when the `execute_code` run settles, so a collapsing observer can close its
    /// summary card with the final count.
    fn on_finish(&self) {}
}

impl<T: SandboxActionObserver + ?Sized> SandboxActionObserver for std::sync::Arc<T> {
    fn on_action(&self, event: SandboxActionEvent) {
        (**self).on_action(event)
    }

    fn on_read_only_call(&self) {
        (**self).on_read_only_call()
    }

    fn on_finish(&self) {
        (**self).on_finish()
    }
}

/// Which tools are read-only and therefore only counted, never rendered as cards.
pub fn is_read_only_builtin(tool_name: &str) -> bool {
    !matches!(
        tool_name,
        "editFile"
            | "applyPatch"
            | "writeFile"
            | "deleteFile"
            | "moveFile"
            | "gitRestore"
            | "runPreset"
            | "publishPr"
            | "diagnostics"
    )
}

/// Bounds one text field to the observed-diff ceiling without cutting UTF-8 code points.
pub fn bound_text(text: &str) -> (String, bool) {
    if text.len() <= MAX_OBSERVED_DIFF_BYTES {
        return (text.to_string(), false);
    }
    let mut cut = MAX_OBSERVED_DIFF_BYTES;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    (text[..cut].to_string(), true)
}

fn bound_preview(text: &str) -> (String, bool) {
    if text.chars().count() <= MAX_OBSERVED_PREVIEW_CHARS {
        return (text.to_string(), false);
    }
    (
        text.chars().take(MAX_OBSERVED_PREVIEW_CHARS).collect(),
        true,
    )
}

/// Keeps the end of `text`: failures are reported at the tail of a process log.
fn bound_preview_tail(text: &str) -> (String, bool) {
    let total = text.chars().count();
    if total <= MAX_OBSERVED_PREVIEW_CHARS {
        return (text.to_string(), false);
    }
    (
        text.chars()
            .skip(total - MAX_OBSERVED_PREVIEW_CHARS)
            .collect(),
        true,
    )
}

fn json_lines(value: &JsonValue) -> Vec<u32> {
    let Some(changes) = value.get("changes").and_then(JsonValue::as_array) else {
        return Vec::new();
    };
    let mut lines: Vec<u32> = changes
        .iter()
        .filter_map(|change| change.get("startLine").and_then(JsonValue::as_u64))
        .map(|line| line.max(1).min(u32::MAX as u64) as u32)
        .collect();
    lines.sort_unstable();
    lines.dedup();
    lines
}

fn json_text(value: &JsonValue, field: &str) -> (Option<String>, bool) {
    match value.get(field).and_then(JsonValue::as_str) {
        Some(text) => {
            let (text, truncated) = bound_text(text);
            (Some(text), truncated)
        }
        None => (None, false),
    }
}

/// Builds the started/finished event pair for one successful or failed host call.
///
/// `applyPatch` can touch several files; the caller emits one pair per `files` entry.
pub fn action_events(
    tool_name: &str,
    args: &JsonValue,
    result: Option<&JsonValue>,
    error: Option<&str>,
    step: u32,
    action_index: usize,
    per_file: Option<&JsonValue>,
) -> Vec<SandboxActionEvent> {
    let (kind, default_title) = match tool_name {
        "deleteFile" => (SandboxActionKind::Delete, "Delete file"),
        "moveFile" => (SandboxActionKind::Move, "Move file"),
        "runPreset" => (SandboxActionKind::Execute, "Run preset"),
        "diagnostics" => (SandboxActionKind::Execute, "Run diagnostics"),
        "publishPr" => (SandboxActionKind::PublishPr, "Publish pull request"),
        _ => (SandboxActionKind::Edit, "Edit file"),
    };
    let action_id = format!("sandbox-{step}-{action_index}");
    let mut event = SandboxActionEvent::new(action_id, step, tool_name, kind);
    event.title = default_title.to_string();

    let path = per_file
        .and_then(|file| file.get("path"))
        .or_else(|| args.get("path"))
        .or_else(|| result.and_then(|value| value.get("path")))
        .and_then(JsonValue::as_str)
        .map(PathBuf::from);
    if let Some(path) = path.clone() {
        event.paths.push(path);
    }
    if tool_name == "moveFile" {
        if let Some(to) = args.get("to").and_then(JsonValue::as_str) {
            event.paths.push(PathBuf::from(to));
        }
        event.title = format!(
            "Move {}",
            args.get("from")
                .and_then(JsonValue::as_str)
                .unwrap_or("file")
        );
    }

    let source = per_file.or(result);
    if let Some(source) = source {
        event.lines = json_lines(source);
        // A diff the host tools already cut is not shipped partially: locations plus the
        // truncation note are enough for a card, and the full text stays in the tool result.
        let diff_truncated = source
            .get("diffTruncated")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let (old_text, old_truncated) = json_text(source, "oldText");
        let (new_text, new_truncated) = json_text(source, "newText");
        event.old_text = if diff_truncated { None } else { old_text };
        event.new_text = if diff_truncated { None } else { new_text };
        event.truncated |= diff_truncated || old_truncated || new_truncated;
        if event.lines.is_empty()
            && let Some(entries) = source.get("changes").and_then(JsonValue::as_array)
        {
            event.lines = entries
                .iter()
                .filter_map(|entry| entry.get("startLine").and_then(JsonValue::as_u64))
                .map(|line| line.max(1).min(u32::MAX as u64) as u32)
                .collect();
        }
    }

    match tool_name {
        "diagnostics" => {
            let runner = args.get("runner").and_then(JsonValue::as_str).unwrap_or("");
            event.title = if runner.is_empty() {
                "Run diagnostics".to_string()
            } else {
                format!("Diagnostics ({runner})")
            };
            if let Some(result) = result {
                event.exit_code = result
                    .get("exitCode")
                    .and_then(JsonValue::as_i64)
                    .map(|code| code.clamp(i32::MIN as i64, i32::MAX as i64) as i32);
                event.timed_out = result.get("timedOut").and_then(JsonValue::as_bool);
            }
        }
        "runPreset" => {
            let preset = args.get("preset").and_then(JsonValue::as_str).unwrap_or("");
            let preset_args: Vec<&str> = args
                .get("args")
                .and_then(JsonValue::as_array)
                .map(|items| items.iter().filter_map(JsonValue::as_str).collect())
                .unwrap_or_default();
            let command = if preset_args.is_empty() {
                preset.to_string()
            } else {
                format!("{preset} {}", preset_args.join(" "))
            };
            let (command, truncated) = bound_preview(&command);
            event.truncated |= truncated;
            event.title = format!("Run preset {command}");
            event.command = Some(command);
            if let Some(result) = result {
                let stderr = result
                    .get("stderr")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("");
                let stdout = result
                    .get("stdout")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("");
                // Failures are explained at the end of stderr; stdout is the fallback when the
                // process wrote nothing there.
                let text = if stderr.is_empty() { stdout } else { stderr };
                if !text.is_empty() {
                    let (preview, truncated) = bound_preview_tail(text);
                    event.output_preview = Some(preview);
                    event.truncated |= truncated;
                }
                event.exit_code = result
                    .get("exitCode")
                    .and_then(JsonValue::as_i64)
                    .map(|code| code.clamp(i32::MIN as i64, i32::MAX as i64) as i32);
                event.timed_out = result.get("timedOut").and_then(JsonValue::as_bool);
            }
        }
        "publishPr" => {
            if let Some(url) = result
                .and_then(|value| value.get("prUrl"))
                .and_then(JsonValue::as_str)
            {
                event.url = Some(url.to_string());
                event.title = "Publish pull request".to_string();
            }
        }
        _ => {
            if let Some(name) = path.as_ref().and_then(|path| path.to_str()) {
                event.title = match tool_name {
                    "deleteFile" => format!("Delete {name}"),
                    "moveFile" => event.title.clone(),
                    "writeFile" => format!("Write {name}"),
                    "gitRestore" => format!("Restore {name}"),
                    _ => format!("Edit {name}"),
                };
            }
        }
    }

    if let Some(error) = error {
        let (message, truncated) = bound_preview(error);
        event.error = Some(message);
        event.truncated |= truncated;
    }

    let mut started = event.clone();
    started.phase = SandboxActionPhase::Started;
    // Exit details describe a settled process; the opening card has no result yet.
    started.exit_code = None;
    started.timed_out = None;
    let mut finished = event;
    finished.phase = SandboxActionPhase::Finished;
    finished.success = error.is_none();
    if (tool_name == "runPreset" || tool_name == "diagnostics") && error.is_none() {
        let failed_exit = finished.exit_code.is_some_and(|code| code != 0);
        let timed_out = finished.timed_out.unwrap_or(false);
        finished.success = !failed_exit && !timed_out;
    }
    vec![started, finished]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn action_events_bound_diff_text_and_collect_lines() {
        let result = json!({
            "path": "src/lib.rs",
            "oldText": "before",
            "newText": "after",
            "changes": [{ "startLine": 3, "endLine": 4 }],
        });
        let events = action_events("editFile", &json!({}), Some(&result), None, 2, 0, None);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].phase, SandboxActionPhase::Started);
        assert_eq!(events[1].phase, SandboxActionPhase::Finished);
        assert_eq!(events[1].lines, vec![3]);
        assert_eq!(events[1].new_text.as_deref(), Some("after"));
    }

    #[test]
    fn an_already_truncated_diff_ships_locations_without_text() {
        let result = json!({
            "path": "src/big.rs",
            "oldText": "old",
            "newText": "new",
            "diffTruncated": true,
            "changes": [{ "startLine": 9 }],
        });
        let events = action_events("editFile", &json!({}), Some(&result), None, 3, 0, None);
        let finished = &events[1];
        assert!(finished.truncated);
        assert_eq!(finished.old_text, None);
        assert_eq!(finished.new_text, None);
        assert_eq!(finished.lines, vec![9]);
    }

    #[test]
    fn failed_action_events_carry_error() {
        let events = action_events(
            "editFile",
            &json!({ "path": "src/lib.rs" }),
            None,
            Some("policy denied"),
            1,
            0,
            None,
        );
        assert!(!events[1].success);
        assert_eq!(events[1].error.as_deref(), Some("policy denied"));
    }

    #[test]
    fn read_only_tools_are_not_rendered() {
        assert!(is_read_only_builtin("readFile"));
        assert!(!is_read_only_builtin("editFile"));
    }
    #[test]
    fn diagnostics_events_are_execute_cards() {
        assert!(!is_read_only_builtin("diagnostics"));
        let events = action_events(
            "diagnostics",
            &json!({ "runner": "cargo" }),
            Some(&json!({ "exitCode": 101, "timedOut": false })),
            None,
            1,
            0,
            None,
        );
        for event in &events {
            assert_eq!(event.kind, SandboxActionKind::Execute);
            assert_eq!(event.title, "Diagnostics (cargo)");
        }
        assert_eq!(events[1].exit_code, Some(101));
        assert!(
            !events[1].success,
            "a failing diagnostics run is not a success card"
        );

        let bare = action_events("diagnostics", &json!({}), None, None, 2, 0, None);
        assert_eq!(bare[0].title, "Run diagnostics");
    }

    #[test]
    fn git_restore_renders_as_an_edit_card_titled_restore() {
        assert!(!is_read_only_builtin("gitRestore"));

        let args = json!({ "path": "src/lib.rs" });
        let result = json!({
            "path": "src/lib.rs",
            "source": "HEAD",
            "restored": true,
            "bytes": 7,
            "created": false,
            "changes": [{ "startLine": 1, "endLine": 1 }],
        });
        let events = action_events("gitRestore", &args, Some(&result), None, 2, 0, None);
        assert_eq!(events.len(), 2);
        for event in &events {
            assert_eq!(event.kind, SandboxActionKind::Edit);
            assert_eq!(event.title, "Restore src/lib.rs");
            assert_eq!(event.paths, vec![PathBuf::from("src/lib.rs")]);
        }
        assert_eq!(events[1].lines, vec![1]);
        assert!(events[1].success);
    }

    #[test]
    fn run_preset_events_carry_the_real_command_line() {
        let args = json!({ "preset": "cargo", "args": ["test", "-p", "x"] });
        let events = action_events("runPreset", &args, None, None, 1, 0, None);
        for event in &events {
            assert_eq!(event.command.as_deref(), Some("cargo test -p x"));
            assert_eq!(event.title, "Run preset cargo test -p x");
        }

        let bare = action_events(
            "runPreset",
            &json!({ "preset": "make" }),
            None,
            None,
            2,
            0,
            None,
        );
        assert_eq!(bare[0].command.as_deref(), Some("make"));
        assert_eq!(bare[0].title, "Run preset make");
    }

    #[test]
    fn a_long_preset_command_is_bounded_like_other_previews() {
        let args = json!({ "preset": "cargo", "args": ["x".repeat(MAX_OBSERVED_PREVIEW_CHARS)] });
        let events = action_events("runPreset", &args, None, None, 1, 0, None);
        let command = events[0].command.as_deref().expect("command");
        assert_eq!(command.chars().count(), MAX_OBSERVED_PREVIEW_CHARS);
        assert!(events[0].truncated);
    }

    #[test]
    fn run_preset_failures_keep_the_exit_facts_and_the_stderr_tail() {
        let args = json!({ "preset": "cargo", "args": ["test"] });
        let stderr = format!(
            "{}boom: test failed",
            "x".repeat(MAX_OBSERVED_PREVIEW_CHARS)
        );
        let result = json!({
            "preset": "cargo",
            "exitCode": 1,
            "stdout": "stdout text",
            "stderr": stderr,
            "timedOut": false,
        });
        let events = action_events("runPreset", &args, Some(&result), None, 1, 0, None);
        let finished = &events[1];
        assert!(!finished.success);
        assert_eq!(finished.exit_code, Some(1));
        assert_eq!(finished.timed_out, Some(false));
        let preview = finished.output_preview.as_deref().expect("preview");
        assert!(preview.ends_with("boom: test failed"), "{preview}");
        assert_eq!(preview.chars().count(), MAX_OBSERVED_PREVIEW_CHARS);
        assert!(finished.truncated);

        let timed_out = json!({
            "exitCode": 0,
            "stdout": "partial",
            "stderr": "",
            "timedOut": true,
        });
        let events = action_events("runPreset", &args, Some(&timed_out), None, 2, 0, None);
        assert!(!events[1].success, "a timeout is a failed card");
        assert_eq!(events[1].output_preview.as_deref(), Some("partial"));

        let ok = json!({ "exitCode": 0, "stdout": "all good", "stderr": "", "timedOut": false });
        let events = action_events("runPreset", &args, Some(&ok), None, 3, 0, None);
        assert!(events[1].success);
        assert_eq!(events[1].output_preview.as_deref(), Some("all good"));
    }

    #[test]
    fn unknown_action_kinds_deserialize_to_the_fallback() {
        let kind: SandboxActionKind = serde_json::from_value(json!("teleport")).expect("kind");
        assert_eq!(kind, SandboxActionKind::Unknown);
        assert_eq!(
            serde_json::from_value::<SandboxActionKind>(json!("execute")).expect("known kind"),
            SandboxActionKind::Execute
        );
    }
}
