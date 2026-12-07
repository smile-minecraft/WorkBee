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
    Summary,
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
}

impl<T: SandboxActionObserver + ?Sized> SandboxActionObserver for std::sync::Arc<T> {
    fn on_action(&self, event: SandboxActionEvent) {
        (**self).on_action(event)
    }

    fn on_read_only_call(&self) {
        (**self).on_read_only_call()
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
            | "runPreset"
            | "publishPr"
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
        "runPreset" => {
            let preset = args.get("preset").and_then(JsonValue::as_str).unwrap_or("");
            let params = args
                .get("params")
                .map(|value| value.to_string())
                .unwrap_or_default();
            event.title = if params.is_empty() || params == "null" {
                format!("Run preset {preset}")
            } else {
                format!("Run preset {preset} {params}")
            };
            if let Some(result) = result {
                let text = result
                    .get("output")
                    .and_then(JsonValue::as_str)
                    .or_else(|| result.get("stdout").and_then(JsonValue::as_str))
                    .unwrap_or("");
                let (preview, truncated) = bound_preview(text);
                event.output_preview = Some(preview);
                event.truncated |= truncated;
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
    let mut finished = event;
    finished.phase = SandboxActionPhase::Finished;
    finished.success = error.is_none();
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
}
