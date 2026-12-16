//! Preset execution for `tools.runPreset`: the session-bounded timeout, the
//! shared spill sink for long stdout/stderr streams, and the run itself.

use std::time::Duration;

use serde_json::{Value, json};
use workbee_codemode::{CodeModeError, HostFuture, RunPresetRequest};
use workbee_core::spill::MAX_PREVIEW_BYTES;
use workbee_core::{PresetsConfig, SessionSpillGuard, SpillOutcome};
use workbee_sandbox::{DEFAULT_MAX_OUTPUT_BYTES, PresetRequest};

use super::host_tools::BrokerHostTools;

/// Timeout for one `tools.runPreset`: the configured ceiling, cut to what is left of the session.
fn preset_timeout(ceiling: Duration, session_deadline: tokio::time::Instant) -> Duration {
    ceiling
        .min(session_deadline.saturating_duration_since(tokio::time::Instant::now()))
        .max(Duration::from_secs(1))
}

/// One `runPreset` stream as it is handed back to the model.
pub(super) struct SpilledStream {
    /// The full stream when it stayed inline, else the preview with its truncation marker.
    pub(super) text: String,
    /// Whether `text` is only a preview of a longer stream stored in a spill file.
    pub(super) truncated: bool,
}

/// Builds the marker appended to a truncated stream.
///
/// It is written into the stream text itself, not only into the outer `hint`: a model that
/// reads `r.stdout` without inspecting `spilled` must still see that the lines above are a
/// preview, how long the real output was, and how to read the rest.
pub(super) fn truncation_marker(
    total_lines: usize,
    preview_lines: usize,
    spill_id: &str,
) -> String {
    format!(
        "[TRUNCATED: showing preview of {preview_lines} lines; full output in spill '{spill_id}']\n\
         [total lines: {total_lines}; call tools.readSpill({{ id: \"{spill_id}\" }}) to read the full output]"
    )
}

/// Returns the longest prefix of `text` that fits `budget` bytes and ends on a char boundary.
fn trim_to_budget(text: &str, budget: usize) -> &str {
    if text.len() <= budget {
        return text;
    }
    let mut end = budget;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Spills one `runPreset` stream when it exceeds the session threshold.
///
/// Returns the full stream when it stayed inline, else the bounded head/tail preview with a
/// trailing truncation marker; either way the spill id is recorded in `spilled`.
pub(super) fn spill_preset_stream(
    spill_guard: &SessionSpillGuard,
    label: &str,
    stream: &str,
    text: &str,
    spilled: &mut Vec<Value>,
) -> Result<SpilledStream, CodeModeError> {
    match spill_guard
        .spill_if_needed_shared(label, text)
        .map_err(CodeModeError::Core)?
    {
        SpillOutcome::Inline(text) => Ok(SpilledStream {
            text,
            truncated: false,
        }),
        SpillOutcome::Spilled(preview) => {
            let spill_id = preview.spill_id();
            spilled.push(json!({
                "stream": stream,
                "id": spill_id,
                "totalBytes": preview.total_bytes,
                "previewLines": preview.preview_lines,
            }));
            let marker = truncation_marker(text.lines().count(), preview.preview_lines, &spill_id);
            // The marker rides inside the stream, so it is paid for out of the preview's own byte
            // budget: a byte-capped preview is trimmed by the marker's length rather than handing
            // back more than `MAX_PREVIEW_BYTES`.
            let budget = MAX_PREVIEW_BYTES.saturating_sub(marker.len() + 1);
            let mut text = trim_to_budget(&preview.preview, budget).to_string();
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&marker);
            Ok(SpilledStream {
                text,
                truncated: true,
            })
        }
    }
}

pub(super) fn run_preset<'a>(
    host: &'a BrokerHostTools,
    req: RunPresetRequest,
) -> HostFuture<'a, Value> {
    Box::pin(async move {
        host.policy.check_run_preset(&req.preset)?;
        if !PresetsConfig::is_readonly_preset(&req.preset) {
            host.exploration_mutation();
        }
        let permit =
            host.scheduler
                .acquire_exec()
                .await
                .map_err(|err| CodeModeError::HostToolError {
                    tool: "tools.runPreset".to_string(),
                    message: err.to_string(),
                })?;
        host.meter
            .add_exec_queue_wait(permit.queue_wait().as_millis() as u64);
        host.meter
            .add_ram_throttle(permit.ram_wait().as_millis() as u64);
        let request = PresetRequest {
            preset: req.preset.clone(),
            args: req.args.clone(),
            env: host.env.clone(),
            timeout: preset_timeout(host.preset_timeout, host.session_deadline),
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        };
        let output = host
            .sandbox
            .run_preset(&request, host.cancel.child_token())
            .await
            .map_err(|err| CodeModeError::HostToolError {
                tool: "tools.runPreset".to_string(),
                message: err.to_string(),
            })?;
        if output.cancelled {
            return Err(CodeModeError::Cancelled);
        }
        // Recorded from the real process result, never from the model's claim: `bee_status`
        // reports exactly which presets ran and how they exited.
        host.meter
            .record_preset_run(request.preset.clone(), output.exit_code.unwrap_or(-1));
        // Preset output is bounded exactly like `execute_code` output: a 1 MiB `cargo test`
        // log must never be pasted straight into the model's context.
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut spilled = Vec::new();
        let stdout_stream = spill_preset_stream(
            &host.spill_guard,
            "runPreset-stdout",
            "stdout",
            &stdout,
            &mut spilled,
        )?;
        let stderr_stream = spill_preset_stream(
            &host.spill_guard,
            "runPreset-stderr",
            "stderr",
            &stderr,
            &mut spilled,
        )?;
        // A read-only preset (`git status`, `rg`, `ls`, ...) cannot have changed the worktree,
        // so it keeps every cached file text and query result warm. Mutating presets (`cargo
        // fmt`, `git commit`, `make`, ...) may rewrite arbitrary files: file text revalidates
        // itself through its stamp, only query answers have to be recomputed.
        if !PresetsConfig::is_readonly_preset(&req.preset) {
            host.cache.invalidate_search_results(&host.workspace);
        }
        // Truncation has two sources — the sandbox byte cap and the spill preview — and either
        // one makes the returned text a preview, so both set the same flag.
        let mut value = json!({
            "preset": req.preset,
            "exitCode": output.exit_code,
            "stdout": stdout_stream.text,
            "stderr": stderr_stream.text,
            "timedOut": output.timed_out,
            "stdoutTruncated": output.stdout_truncated || stdout_stream.truncated,
            "stderrTruncated": output.stderr_truncated || stderr_stream.truncated,
        });
        if !spilled.is_empty() {
            value["spilled"] = Value::Array(spilled);
            value["hint"] = json!(
                "Long output was written to the session spill directory; call \
                     tools.readSpill({ id, query, tailLines, startLine, endLine }) with one of the spilled stream \
                     ids to read the rest before the session ends."
            );
        }
        Ok(value)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_timeout_is_the_ceiling_cut_to_the_session_remainder() {
        let now = tokio::time::Instant::now();
        assert_eq!(
            preset_timeout(Duration::from_secs(300), now + Duration::from_secs(3_600)),
            Duration::from_secs(300),
            "a long session leaves the configured ceiling in charge"
        );
        let near_end = preset_timeout(Duration::from_secs(300), now + Duration::from_secs(20));
        assert!(
            near_end <= Duration::from_secs(20) && near_end > Duration::from_secs(15),
            "{near_end:?}"
        );
        assert_eq!(
            preset_timeout(Duration::from_secs(300), now),
            Duration::from_secs(1),
            "a spent session still hands the sandbox a non-zero timeout"
        );
    }

    #[test]
    fn spilled_stream_ends_with_a_truncation_marker_naming_the_spill() {
        let dir = tempfile::tempdir().expect("tempdir");
        let guard = SessionSpillGuard::with_limits(dir.path().join("spills"), 64, 5);
        let log = (1..=60)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");

        let mut spilled = Vec::new();
        let stream = spill_preset_stream(&guard, "runPreset-stdout", "stdout", &log, &mut spilled)
            .expect("spill");

        assert!(
            stream.truncated,
            "a spilled stream is a preview, not the text"
        );
        assert_eq!(spilled.len(), 1);
        let spill_id = spilled[0]["id"].as_str().expect("spill id").to_string();
        assert!(spill_id.ends_with("runPreset-stdout.txt"), "{spill_id}");
        assert_eq!(spilled[0]["previewLines"], serde_json::json!(5));

        // The preview keeps the head and the tail of the log...
        assert!(stream.text.starts_with("line 1\n"), "{}", stream.text);
        assert!(stream.text.contains("line 60"), "{}", stream.text);
        // ...and the end of the string itself, not just the outer hint, says it is a preview.
        assert!(
            stream.text.contains(&format!(
                "[TRUNCATED: showing preview of 5 lines; full output in spill '{spill_id}']"
            )),
            "{}",
            stream.text
        );
        assert!(
            stream
                .text
                .contains("total lines: 60; call tools.readSpill("),
            "{}",
            stream.text
        );
        assert!(
            stream.text.ends_with("to read the full output]"),
            "the marker is the last thing in the string: {}",
            stream.text
        );
        assert!(!stream.text.contains("line 30"), "{}", stream.text);
    }

    #[test]
    fn inline_streams_stay_verbatim_and_unflagged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let guard = SessionSpillGuard::with_limits(dir.path().join("spills"), 1024, 5);

        let mut spilled = Vec::new();
        let stream =
            spill_preset_stream(&guard, "runPreset-stderr", "stderr", "short", &mut spilled)
                .expect("inline");

        assert!(!stream.truncated, "a short stream is handed back whole");
        assert_eq!(stream.text, "short");
        assert!(spilled.is_empty());
    }

    #[test]
    fn the_truncation_marker_is_paid_for_out_of_the_preview_byte_budget() {
        let dir = tempfile::tempdir().expect("tempdir");
        let guard = SessionSpillGuard::with_limits(dir.path().join("spills"), 1024, 25);
        // A single 40 KB line is the worst case: the preview alone already hits the byte cap.
        let huge = "0123456789".repeat(4_000);

        let mut spilled = Vec::new();
        let stream = spill_preset_stream(&guard, "runPreset-stdout", "stdout", &huge, &mut spilled)
            .expect("spill");

        assert!(stream.truncated);
        assert!(
            stream.text.len() <= MAX_PREVIEW_BYTES,
            "the marker must fit inside the preview budget, got {} bytes",
            stream.text.len()
        );
        assert!(
            stream.text.ends_with("to read the full output]"),
            "the marker is still the last thing in the string"
        );
        // The byte cap adds its own "preview truncated" line, so the preview is two lines
        // long; what matters is that the marker still names the spill at the end.
        assert!(
            stream
                .text
                .contains("[TRUNCATED: showing preview of 2 lines; full output in spill '"),
            "the byte-capped preview still says what it is: {} bytes",
            stream.text.len()
        );
    }
}
