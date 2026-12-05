//! Output spill protection (> 6 KB) with automatic `Drop`-based session cleanup.
//!
//! Enforces `.project-doc/workbee-v1-spec.md` §6.2 & §8.2:
//! - Tool outputs exceeding 6 KB are spilled to `<data_dir>/spills/<sessionId>/`.
//! - Only the first 25 lines, total byte count, and spill file path are returned inline.
//! - [`SessionSpillGuard`] deletes the entire `<data_dir>/spills/<sessionId>/` directory on `Drop`.

use std::path::{Path, PathBuf};

use crate::error::CoreError;

/// Default spill threshold (6 KiB = 6,144 bytes).
pub const DEFAULT_SPILL_THRESHOLD_BYTES: usize = 6 * 1024;

/// Default number of preview lines returned inline when an output spills.
pub const DEFAULT_PREVIEW_LINES: usize = 25;

/// Metadata returned inline when an output exceeds the spill threshold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpillPreview {
    /// First `preview_lines` lines of the output.
    pub preview: String,
    /// Number of lines included in `preview`.
    pub preview_lines: usize,
    /// Total uncompressed byte length of the full spilled output.
    pub total_bytes: usize,
    /// Path to the full spilled output file under `<data_dir>/spills/<sessionId>/`.
    pub path: PathBuf,
}

/// Outcome of [`SessionSpillGuard::spill_if_needed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpillOutcome {
    /// Output fit within the threshold and was not written to disk.
    Inline(String),
    /// Output exceeded the threshold and was spilled to disk.
    Spilled(SpillPreview),
}

/// Per-session spill manager that removes `<data_dir>/spills/<sessionId>/` when dropped.
#[derive(Debug)]
pub struct SessionSpillGuard {
    session_dir: PathBuf,
    threshold_bytes: usize,
    preview_lines: usize,
    next_seq: u32,
    spill_count: u32,
}

impl SessionSpillGuard {
    /// Creates a guard rooted at `<spills_root>/<session_id>` with default 6 KB / 25-line limits.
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
            session_dir,
            threshold_bytes,
            preview_lines,
            next_seq: 0,
            spill_count: 0,
        }
    }

    /// Returns the session spill directory path.
    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }

    /// Returns how many times outputs spilled in this session (`codeMode.outputSpillCount`).
    pub fn spill_count(&self) -> u32 {
        self.spill_count
    }

    /// Spills `content` to disk if its byte length strictly exceeds `threshold_bytes`.
    pub fn spill_if_needed(
        &mut self,
        label: &str,
        content: &str,
    ) -> Result<SpillOutcome, CoreError> {
        if content.len() <= self.threshold_bytes {
            return Ok(SpillOutcome::Inline(content.to_string()));
        }

        std::fs::create_dir_all(&self.session_dir).map_err(|source| CoreError::Io {
            path: self.session_dir.clone(),
            source,
        })?;

        self.next_seq = self.next_seq.saturating_add(1);
        let safe_label = sanitize_label(label);
        let file_path = self
            .session_dir
            .join(format!("{:04}-{safe_label}.txt", self.next_seq));

        std::fs::write(&file_path, content.as_bytes()).map_err(|source| CoreError::Io {
            path: file_path.clone(),
            source,
        })?;

        let preview_vec: Vec<&str> = content.lines().take(self.preview_lines).collect();
        let preview_lines = preview_vec.len();
        let preview = preview_vec.join("\n");

        self.spill_count = self.spill_count.saturating_add(1);

        Ok(SpillOutcome::Spilled(SpillPreview {
            preview,
            preview_lines,
            total_bytes: content.len(),
            path: file_path,
        }))
    }
}

impl Drop for SessionSpillGuard {
    fn drop(&mut self) {
        if self.session_dir.exists() {
            let _ = std::fs::remove_dir_all(&self.session_dir);
        }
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
}
