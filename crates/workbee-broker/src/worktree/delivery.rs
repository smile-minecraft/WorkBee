//! Hand-off notices for dependency pre-warming, rendered into the editor delivery report.
//!
//! Kept separate from `crates/workbee-acp/src/delivery.rs` (which owns the ACP message and
//! lives outside this change's allowed scope): the broker-side helpers here compute the notices,
//! and the ACP layer appends them to the final hand-off message via `render_delivery_notes`.

use std::path::Path;

use crate::worktree::{DepLockfileSnapshot, DepPrewarmReport, changed_lockfiles};

/// Hand-off note for lockfiles changed since worktree creation, or `None` when unchanged.
pub fn lockfile_stale_note(snapshot: &DepLockfileSnapshot, worktree_path: &Path) -> Option<String> {
    let changed = changed_lockfiles(snapshot, worktree_path);
    (!changed.is_empty()).then(|| {
        format!(
            "dependencies need reinstalling: lockfiles changed since the worktree was created ({})",
            changed
                .iter()
                .map(|rel| rel.to_string_lossy())
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

/// Appends pre-warm notes (skipped trees, stale lockfiles) to an editor delivery report.
pub fn render_delivery_notes(
    report: &str,
    prewarm: Option<&DepPrewarmReport>,
    lockfile_note: Option<&str>,
) -> String {
    let mut text = report.to_string();
    if let Some(notice) = prewarm.and_then(DepPrewarmReport::unavailable_notice) {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!("- dependencies: {notice}\n"));
    }
    if let Some(note) = lockfile_note {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!("- dependencies: {note}\n"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;

    #[test]
    fn delivery_notes_flag_stale_lockfiles_and_skipped_trees() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path();
        std::fs::write(root.join("package-lock.json"), "{}").expect("write lockfile");
        let snapshot = DepLockfileSnapshot::capture(root);
        assert!(lockfile_stale_note(&snapshot, root).is_none());

        std::fs::write(root.join("package-lock.json"), "{\"name\": \"edited\"}")
            .expect("edit lockfile");
        let note = lockfile_stale_note(&snapshot, root).expect("stale note");
        assert!(note.contains("reinstall"), "{note}");
        assert!(note.contains("package-lock.json"), "{note}");

        let report = DepPrewarmReport {
            entries: vec![crate::worktree::DepPrewarmEntry {
                rel_path: PathBuf::from("node_modules"),
                outcome: crate::worktree::DepPrewarmOutcome::Skipped {
                    reason: "cp exited with status: 1".to_string(),
                },
            }],
        };
        let text = render_delivery_notes("report", Some(&report), Some(&note));
        assert!(text.contains("were not pre-warmed"), "{text}");
        assert!(text.contains("need reinstalling"), "{text}");
    }
}
