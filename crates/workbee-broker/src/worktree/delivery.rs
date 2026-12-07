//! Hand-off notices for dependency pre-warming, rendered into the editor delivery report.
//!
//! The broker computes the notes when an editor session settles (before its worktree is
//! removed) and publishes them on `SessionStatus.dependencyNotes`; the ACP layer appends them to
//! the final hand-off message via [`render_delivery_notes`].

use std::path::Path;

use crate::worktree::{DepLockfileSnapshot, DepPrewarmMarker};

/// Hand-off note for lockfiles changed since worktree creation, or `None` when unchanged.
pub fn lockfile_stale_note(snapshot: &DepLockfileSnapshot, worktree_path: &Path) -> Option<String> {
    snapshot.stale_notice(worktree_path)
}

/// Hand-off notes for the worktree at `worktree_path`, read from its pre-warm sidecar.
///
/// Covers trees that could not be pre-warmed and lockfiles changed since creation. Empty when
/// no sidecar was recorded (pre-warming disabled or no worktree).
pub fn dependency_notes(worktree_path: &Path) -> Vec<String> {
    DepPrewarmMarker::read(worktree_path)
        .map(|marker| marker.notes(worktree_path))
        .unwrap_or_default()
}

/// Appends dependency notes to an editor delivery report, one `- dependencies: ...` line each.
pub fn render_delivery_notes(report: &str, notes: &[String]) -> String {
    let mut text = report.to_string();
    for note in notes {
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

    use crate::worktree::{DepPrewarmEntry, DepPrewarmOutcome, DepPrewarmReport};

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
            entries: vec![DepPrewarmEntry {
                rel_path: PathBuf::from("node_modules"),
                outcome: DepPrewarmOutcome::Skipped {
                    reason: "cp exited with status: 1".to_string(),
                },
            }],
        };
        let notes = [report.unavailable_notice().expect("skip notice"), note];
        let text = render_delivery_notes("report", &notes);
        assert!(text.contains("were not pre-warmed"), "{text}");
        assert!(text.contains("need reinstalling"), "{text}");
        assert_eq!(render_delivery_notes("report", &[]), "report");
    }

    #[test]
    fn dependency_notes_read_the_prewarm_sidecar() {
        let tmp = tempfile::tempdir().expect("tmp");
        let worktree = tmp.path().join("sess_01JNOTES");
        std::fs::create_dir_all(&worktree).expect("mkdir worktree");
        std::fs::write(worktree.join("package-lock.json"), "{}").expect("write lockfile");

        assert!(
            dependency_notes(&worktree).is_empty(),
            "no sidecar, no notes"
        );

        let manager = crate::worktree::WorktreeManager::with_roots(
            tmp.path().join("worktrees"),
            tmp.path().join("caches"),
            false,
        );
        let report = DepPrewarmReport {
            entries: vec![DepPrewarmEntry {
                rel_path: PathBuf::from(".venv"),
                outcome: DepPrewarmOutcome::Failed {
                    reason: "disk full".to_string(),
                },
            }],
        };
        manager.record_prewarm(&worktree, &report);
        let notes = dependency_notes(&worktree);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("were not pre-warmed"), "{notes:?}");

        std::fs::write(worktree.join("package-lock.json"), "{\"edited\": true}")
            .expect("edit lockfile");
        let notes = dependency_notes(&worktree);
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[1].contains("need reinstalling"), "{notes:?}");
        assert!(notes[1].contains("package-lock.json"), "{notes:?}");
    }
}
