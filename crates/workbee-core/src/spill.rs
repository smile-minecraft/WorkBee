//! Output spill protection (> 6 KB) with automatic session cleanup.
//!
//! Enforces `.project-doc/workbee-v1-spec.md` §6.2 & §8.2:
//! - Tool outputs exceeding the spill threshold are spilled to `<data_dir>/spills/<sessionId>/`.
//! - Only a bounded head/tail preview, the total byte count, and the spill file path are returned
//!   inline.
//! - [`SessionSpillGuard`] deletes the entire `<data_dir>/spills/<sessionId>/` directory once its
//!   last clone is dropped.
//!
//! Every clone of a guard shares one directory, one sequence counter, and one spill count, so
//! `execute_code` output and the `stdout`/`stderr` of `tools.runPreset` all land in the same
//! session directory and are cleaned up together.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::error::CoreError;

/// Default spill threshold (6 KiB = 6,144 bytes).
///
/// `[code_mode].spill_threshold_bytes` defaults to this constant, so the guard built from
/// configuration and the guard built by [`SessionSpillGuard::new`] agree.
pub const DEFAULT_SPILL_THRESHOLD_BYTES: usize = 6 * 1024;

/// Default number of preview lines returned inline when an output spills.
///
/// Mirrors `[code_mode].spill_preview_lines`.
pub const DEFAULT_PREVIEW_LINES: usize = 25;

/// Hard ceiling on the bytes of a single inline preview.
///
/// A line cap alone is not enough: one minified or machine-generated line can be hundreds of
/// kilobytes, which would reintroduce exactly the context blow-up spilling exists to prevent.
pub const MAX_PREVIEW_BYTES: usize = 8 * 1024;

/// Metadata returned inline when an output exceeds the spill threshold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpillPreview {
    /// Bounded head/tail preview of the output (at most [`MAX_PREVIEW_BYTES`] bytes).
    pub preview: String,
    /// Number of lines included in `preview`.
    pub preview_lines: usize,
    /// Total uncompressed byte length of the full spilled output.
    pub total_bytes: usize,
    /// Path to the full spilled output file under `<data_dir>/spills/<sessionId>/`.
    pub path: PathBuf,
}

impl SpillPreview {
    /// Returns the safe filename identifier inside the session spill directory
    /// (e.g. `0001-execute_code.txt`) used by `tools.readSpill`.
    pub fn spill_id(&self) -> String {
        self.path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("output.txt")
            .to_string()
    }
}

/// Builds a bounded preview of `content`. When `content` has more lines than `max_lines` and
/// `max_lines >= 4`, keeps both the head and the tail separated by an omission marker line so
/// build/test errors at the end of long logs are never lost. The result is additionally capped at
/// [`MAX_PREVIEW_BYTES`] to bound single-line outputs.
fn build_head_tail_preview(content: &str, max_lines: usize) -> (String, usize) {
    let all_lines: Vec<&str> = content.lines().collect();
    let preview = if all_lines.len() <= max_lines {
        all_lines.join("\n")
    } else if max_lines < 4 {
        all_lines[..max_lines].join("\n")
    } else {
        // Reserve 1 line for the omission marker, ~40% for head, ~60% for tail (errors are usually
        // at the end of compiler/test output).
        let content_budget = max_lines - 1;
        let head_count = (content_budget * 2 / 5).max(1);
        let tail_count = content_budget - head_count;
        let omitted = all_lines.len() - head_count - tail_count;

        let mut preview_lines = Vec::with_capacity(max_lines);
        preview_lines.extend_from_slice(&all_lines[..head_count]);
        let marker = format!("... ({omitted} lines omitted) ...");
        preview_lines.push(marker.as_str());
        preview_lines.extend_from_slice(&all_lines[all_lines.len() - tail_count..]);
        preview_lines.join("\n")
    };

    let preview = cap_preview_bytes(preview);
    let count = preview.lines().count();
    (preview, count)
}

/// Truncates `preview` to [`MAX_PREVIEW_BYTES`] without splitting a UTF-8 character.
fn cap_preview_bytes(preview: String) -> String {
    if preview.len() <= MAX_PREVIEW_BYTES {
        return preview;
    }
    let mut end = MAX_PREVIEW_BYTES;
    while end > 0 && !preview.is_char_boundary(end) {
        end -= 1;
    }
    let mut capped = preview[..end].to_string();
    capped.push_str("\n... (preview truncated) ...");
    capped
}

/// Outcome of [`SessionSpillGuard::spill_if_needed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpillOutcome {
    /// Output fit within the threshold and was not written to disk.
    Inline(String),
    /// Output exceeded the threshold and was spilled to disk.
    Spilled(SpillPreview),
}

/// Mutable spill bookkeeping shared by every clone of one session guard.
#[derive(Debug, Default)]
struct SpillState {
    next_seq: u32,
    spill_count: u32,
}

/// Session-scoped spill directory plus its limits; removed when the last handle is dropped.
#[derive(Debug)]
struct SpillCore {
    session_dir: PathBuf,
    threshold_bytes: usize,
    preview_lines: usize,
    state: Mutex<SpillState>,
}

impl SpillCore {
    fn spill(&self, label: &str, content: &str) -> Result<SpillOutcome, CoreError> {
        if content.len() <= self.threshold_bytes {
            return Ok(SpillOutcome::Inline(content.to_string()));
        }

        std::fs::create_dir_all(&self.session_dir).map_err(|source| CoreError::Io {
            path: self.session_dir.clone(),
            source,
        })?;

        let mut state = self.state.lock().map_err(|_| CoreError::Io {
            path: self.session_dir.clone(),
            source: std::io::Error::other("session spill state poisoned"),
        })?;
        state.next_seq = state.next_seq.saturating_add(1);
        let safe_label = sanitize_label(label);
        let file_path = self
            .session_dir
            .join(format!("{:04}-{safe_label}.txt", state.next_seq));

        std::fs::write(&file_path, content.as_bytes()).map_err(|source| CoreError::Io {
            path: file_path.clone(),
            source,
        })?;

        let (preview, preview_lines) = build_head_tail_preview(content, self.preview_lines);
        state.spill_count = state.spill_count.saturating_add(1);

        Ok(SpillOutcome::Spilled(SpillPreview {
            preview,
            preview_lines,
            total_bytes: content.len(),
            path: file_path,
        }))
    }
}

impl Drop for SpillCore {
    fn drop(&mut self) {
        if self.session_dir.exists() {
            let _ = std::fs::remove_dir_all(&self.session_dir);
        }
    }
}

/// Per-session spill manager that removes `<data_dir>/spills/<sessionId>/` when the last clone is
/// dropped.
///
/// Clones are cheap handles onto the same directory: one sequence counter, one spill count, one
/// cleanup. They exist because `tools.runPreset` reaches the guard through a shared
/// `Arc<dyn HostTools>` while `execute_code` borrows it mutably at the same time.
#[derive(Debug, Clone)]
pub struct SessionSpillGuard {
    core: Arc<SpillCore>,
}

impl SessionSpillGuard {
    /// Creates a guard rooted at `<spills_root>/<session_id>` with the `[code_mode]` defaults.
    pub fn new(spills_root: &Path, session_id: &str) -> Self {
        Self::with_limits(
            spills_root.join(session_id),
            DEFAULT_SPILL_THRESHOLD_BYTES,
            DEFAULT_PREVIEW_LINES,
        )
    }

    /// Creates a guard bound directly to `session_dir` with custom limits.
    pub fn with_limits(session_dir: PathBuf, threshold_bytes: usize, preview_lines: usize) -> Self {
        Self {
            core: Arc::new(SpillCore {
                session_dir,
                threshold_bytes,
                preview_lines,
                state: Mutex::new(SpillState::default()),
            }),
        }
    }

    /// Returns the session spill directory path.
    pub fn session_dir(&self) -> &Path {
        &self.core.session_dir
    }

    /// Returns how many times outputs spilled in this session (`codeMode.outputSpillCount`).
    pub fn spill_count(&self) -> u32 {
        self.core
            .state
            .lock()
            .map(|state| state.spill_count)
            .unwrap_or_default()
    }

    /// Spills `content` to disk if its byte length strictly exceeds the threshold.
    pub fn spill_if_needed(
        &mut self,
        label: &str,
        content: &str,
    ) -> Result<SpillOutcome, CoreError> {
        self.core.spill(label, content)
    }

    /// Same as [`Self::spill_if_needed`], reached through a shared clone instead of `&mut self`.
    ///
    /// All spill state sits behind the guard's internal mutex, so handles handed to the host
    /// tools (`tools.runPreset`) and the `&mut` handle borrowed by `execute_code` spill into the
    /// same directory and bump the same counters.
    pub fn spill_if_needed_shared(
        &self,
        label: &str,
        content: &str,
    ) -> Result<SpillOutcome, CoreError> {
        self.core.spill(label, content)
    }
}

fn sanitize_label(label: &str) -> String {
    let cleaned: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    if cleaned.is_empty() {
        "output".to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn small_output_stays_inline_and_large_output_spills_then_cleans_on_drop() {
        let root = tempdir().expect("root");
        let session_dir;

        {
            let mut guard = SessionSpillGuard::new(root.path(), "sess_01JTEST");
            session_dir = guard.session_dir().to_path_buf();

            // Under 6 KB stays inline without creating dir.
            let inline = guard
                .spill_if_needed("exec", "short output")
                .expect("inline");
            assert_eq!(inline, SpillOutcome::Inline("short output".to_string()));
            assert!(!session_dir.exists());
            assert_eq!(guard.spill_count(), 0);

            // Over 6 KB spills with 25-line preview.
            let mut large = String::new();
            for i in 1..=120 {
                large.push_str(&format!(
                    "line-{i:03}: 0123456789abcdef0123456789abcdef0123456789abcdef\n"
                ));
            }
            assert!(large.len() > DEFAULT_SPILL_THRESHOLD_BYTES);

            let outcome = guard
                .spill_if_needed("execute_code", &large)
                .expect("spill");
            match outcome {
                SpillOutcome::Spilled(sp) => {
                    assert_eq!(sp.total_bytes, large.len());
                    assert_eq!(sp.preview_lines, DEFAULT_PREVIEW_LINES);
                    assert_eq!(sp.preview.lines().count(), DEFAULT_PREVIEW_LINES);
                    assert_eq!(sp.spill_id(), "0001-execute_code.txt");
                    assert!(
                        sp.preview.contains("line-001:"),
                        "head must be preserved in preview"
                    );
                    assert!(
                        sp.preview.contains("... (96 lines omitted) ..."),
                        "omission marker must be present in preview"
                    );
                    assert!(
                        sp.preview.contains("line-120:"),
                        "tail must be preserved in preview"
                    );
                    assert!(sp.path.starts_with(&session_dir));
                    assert!(sp.path.is_file());
                    let on_disk = std::fs::read_to_string(&sp.path).expect("read spill");
                    assert_eq!(on_disk, large);
                }
                SpillOutcome::Inline(_) => panic!("expected spill"),
            }
            assert_eq!(guard.spill_count(), 1);
        }

        // Drop guard must have removed the entire session spill directory.
        assert!(!session_dir.exists());
    }

    #[test]
    fn one_huge_single_line_is_truncated_in_the_preview() {
        let root = tempdir().expect("root");
        let mut guard = SessionSpillGuard::new(root.path(), "sess_preview_cap");
        let single_line = "y".repeat(MAX_PREVIEW_BYTES * 2);

        match guard
            .spill_if_needed("runPreset-stdout", &single_line)
            .expect("spill")
        {
            SpillOutcome::Spilled(preview) => {
                assert_eq!(preview.total_bytes, single_line.len());
                assert!(
                    preview.preview.len() <= MAX_PREVIEW_BYTES + 64,
                    "one huge line must not be echoed whole: {} bytes",
                    preview.preview.len()
                );
                assert!(preview.preview.contains("preview truncated"));
            }
            SpillOutcome::Inline(_) => panic!("expected spill"),
        }
    }

    #[test]
    fn clones_share_one_directory_sequence_and_spill_count() {
        let root = tempdir().expect("root");
        let session_dir;
        {
            let mut guard = SessionSpillGuard::new(root.path(), "sess_shared");
            let shared = guard.clone();
            session_dir = guard.session_dir().to_path_buf();
            let big = "x".repeat(DEFAULT_SPILL_THRESHOLD_BYTES + 1);

            let first = shared
                .spill_if_needed_shared("runPreset-stdout", &big)
                .expect("spill from the shared handle");
            let second = guard
                .spill_if_needed("execute_code", &big)
                .expect("spill from the mutable handle");

            match (first, second) {
                (SpillOutcome::Spilled(stdout), SpillOutcome::Spilled(code)) => {
                    assert_eq!(stdout.spill_id(), "0001-runPreset-stdout.txt");
                    assert_eq!(code.spill_id(), "0002-execute_code.txt");
                }
                _ => panic!("expected both outputs to spill"),
            }
            assert_eq!(guard.spill_count(), 2);
            assert_eq!(shared.spill_count(), 2, "clones share one counter");

            drop(shared);
            assert!(
                session_dir.is_dir(),
                "dropping one clone must not delete the session directory"
            );
        }
        assert!(!session_dir.exists());
    }
}
