//! Preset execution for `tools.runPreset`: the session-bounded timeout, the
//! shared spill sink for long stdout/stderr streams, and the run itself.

use std::time::Duration;

use serde_json::{Value, json};
use workbee_codemode::{CodeModeError, HostFuture, RunPresetRequest};
use workbee_core::{PresetsConfig, SpillOutcome};
use workbee_sandbox::{DEFAULT_MAX_OUTPUT_BYTES, PresetRequest};

use super::host_tools::BrokerHostTools;

/// Timeout for one `tools.runPreset`: the configured ceiling, cut to what is left of the session.
fn preset_timeout(ceiling: Duration, session_deadline: tokio::time::Instant) -> Duration {
    ceiling
        .min(session_deadline.saturating_duration_since(tokio::time::Instant::now()))
        .max(Duration::from_secs(1))
}

/// Spills one `runPreset` stream when it exceeds the session threshold.
///
/// Returns the text to hand back: the full stream when it stayed inline, else the bounded
/// head/tail preview whose spill id is recorded in `spilled`.
pub(super) fn spill_preset_stream(
    host: &BrokerHostTools,
    label: &str,
    stream: &str,
    text: &str,
    spilled: &mut Vec<Value>,
) -> Result<String, CodeModeError> {
    match host
        .spill_guard
        .spill_if_needed_shared(label, text)
        .map_err(CodeModeError::Core)?
    {
        SpillOutcome::Inline(text) => Ok(text),
        SpillOutcome::Spilled(preview) => {
            spilled.push(json!({
                "stream": stream,
                "id": preview.spill_id(),
                "totalBytes": preview.total_bytes,
                "previewLines": preview.preview_lines,
            }));
            Ok(preview.preview)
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
        let stdout_text =
            spill_preset_stream(host, "runPreset-stdout", "stdout", &stdout, &mut spilled)?;
        let stderr_text =
            spill_preset_stream(host, "runPreset-stderr", "stderr", &stderr, &mut spilled)?;
        // A read-only preset (`git status`, `rg`, `ls`, ...) cannot have changed the worktree,
        // so it keeps every cached file text and query result warm. Mutating presets (`cargo
        // fmt`, `git commit`, `make`, ...) may rewrite arbitrary files: file text revalidates
        // itself through its stamp, only query answers have to be recomputed.
        if !PresetsConfig::is_readonly_preset(&req.preset) {
            host.cache.invalidate_search_results(&host.workspace);
        }
        let mut value = json!({
            "preset": req.preset,
            "exitCode": output.exit_code,
            "stdout": stdout_text,
            "stderr": stderr_text,
            "timedOut": output.timed_out,
            "stdoutTruncated": output.stdout_truncated,
            "stderrTruncated": output.stderr_truncated,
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
}
