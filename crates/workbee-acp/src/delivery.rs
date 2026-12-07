//! Plain-text hand-off for `editor` turns.
//!
//! Generic ACP clients ignore `PromptResponse._meta`, so the only place they reliably see where an
//! `editor` left its changes is the agent's message text. After every `editor` turn this module
//! renders one final message naming the worktree, branch, commits, and changed files, or saying
//! plainly that the changes were discarded because the worktree was not kept.

use std::path::Path;
use std::process::Command;

use workbee_broker::protocol::SessionStatus;
use workbee_core::PolicyProfile;

/// Changed-file lines listed before the rest are summarized as a count.
const MAX_LISTED_CHANGES: usize = 50;

/// Files that differ in a kept worktree, as `git status`-style `<code> <path>` lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeChanges {
    /// The lines, committed and uncommitted changes against the base commit plus untracked files.
    Listed(Vec<String>),
    /// Git could not report them; the reason is shown instead of a list.
    Unavailable(String),
}

/// Collects the changes in `worktree` relative to `base_commit` (or handles newly initialized
/// repositories with unborn `HEAD` / first root commits cleanly).
///
/// Blocking: it runs `git`. Call it off the async runtime.
pub fn collect_changes(worktree: &Path, base_commit: Option<&str>) -> WorktreeChanges {
    let has_head = git_lines(worktree, &["rev-parse", "--verify", "HEAD"]).is_ok();
    if let Some(base) = base_commit {
        let tracked = match git_lines(worktree, &["diff", "--name-status", "--no-renames", base]) {
            Ok(lines) => lines,
            Err(reason) => return WorktreeChanges::Unavailable(reason),
        };
        let untracked = match git_lines(worktree, &["ls-files", "--others", "--exclude-standard"]) {
            Ok(lines) => lines,
            Err(reason) => return WorktreeChanges::Unavailable(reason),
        };
        let mut lines: Vec<String> = tracked
            .into_iter()
            .map(|line| match line.split_once('\t') {
                Some((code, path)) => format!("{code} {path}"),
                None => line,
            })
            .collect();
        lines.extend(untracked.into_iter().map(|path| format!("? {path}")));
        return WorktreeChanges::Listed(lines);
    }

    if !has_head {
        // Unborn HEAD (newly `git init`ed repo or orphan worktree before any commit): inspect
        // staged and untracked changes via `git status --porcelain=v1`.
        let status_lines = match git_lines(worktree, &["status", "--porcelain=v1", "-uall"]) {
            Ok(lines) => lines,
            Err(reason) => return WorktreeChanges::Unavailable(reason),
        };
        let lines = status_lines
            .into_iter()
            .filter_map(|line| {
                if line.len() < 4 {
                    return None;
                }
                let code = line[..2].trim();
                let path = line[3..].trim();
                let tag = if code == "??" { "?" } else { code };
                Some(format!("{tag} {path}"))
            })
            .collect();
        return WorktreeChanges::Listed(lines);
    }

    // Orphan worktree that created a root commit (`base_commit` was None, `HEAD` now exists).
    let committed = match git_lines(
        worktree,
        &[
            "diff-tree",
            "--no-commit-id",
            "--name-status",
            "--no-renames",
            "-r",
            "--root",
            "HEAD",
        ],
    ) {
        Ok(lines) => lines,
        Err(reason) => return WorktreeChanges::Unavailable(reason),
    };
    let dirty = match git_lines(worktree, &["diff", "--name-status", "--no-renames", "HEAD"]) {
        Ok(lines) => lines,
        Err(reason) => return WorktreeChanges::Unavailable(reason),
    };
    let untracked = match git_lines(worktree, &["ls-files", "--others", "--exclude-standard"]) {
        Ok(lines) => lines,
        Err(reason) => return WorktreeChanges::Unavailable(reason),
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut lines = Vec::new();
    for raw in committed.into_iter().chain(dirty) {
        let formatted = match raw.split_once('\t') {
            Some((code, path)) => format!("{code} {path}"),
            None => raw,
        };
        if seen.insert(formatted.clone()) {
            lines.push(formatted);
        }
    }
    for path in untracked {
        let formatted = format!("? {path}");
        if seen.insert(formatted.clone()) {
            lines.push(formatted);
        }
    }
    WorktreeChanges::Listed(lines)
}

fn git_lines(dir: &Path, args: &[&str]) -> Result<Vec<String>, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.quotepath=false", "-c", "color.ui=false"])
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .map_err(|err| format!("could not run git: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_string)
        .collect())
}

/// What the client should be told about an `editor` worktree once the turn settles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    /// The worktree survives the turn; `changes` lists what differs from the base commit.
    Kept { changes: WorktreeChanges },
    /// The worktree was removed with the turn, so its file changes are gone.
    Discarded,
}

/// Renders the final hand-off message, or `None` when the turn had no worktree to report.
pub fn render(status: &SessionStatus, delivery: &Delivery, kept_ttl_mins: u64) -> Option<String> {
    if status.profile != PolicyProfile::Editor {
        return None;
    }
    let worktree = status.worktree_path.as_deref()?;
    let changes = match delivery {
        Delivery::Discarded => {
            return Some(workbee_broker::worktree::delivery::render_delivery_notes(
                "\n\nWorkBee editor result: the temporary worktree was removed when the turn ended, \
                 so its file changes were discarded. Launch WorkBee with `--keep-worktree` (or \
                 set `keep_worktree = true` under `[acp]` in config.toml) to keep editor changes \
                 for review.",
                &status.dependency_notes,
            ));
        }
        Delivery::Kept { changes } => changes,
    };

    // Clients often concatenate message chunks, so start on a fresh paragraph after the summary.
    let mut text =
        String::from("\n\nWorkBee editor result (changes are kept in a git worktree):\n");
    text.push_str(&format!("- worktree: {}\n", worktree.display()));
    if let Some(branch) = &status.branch_name {
        text.push_str(&format!("- branch: {branch}\n"));
    }
    if let Some(base) = &status.base_commit {
        text.push_str(&format!("- base commit: {base}\n"));
    }
    match &status.completed_commit {
        Some(commit) => text.push_str(&format!("- completed commit: {commit}\n")),
        None => text.push_str("- completed commit: none (changes are not committed)\n"),
    }
    if let Some(pr_url) = &status.pr_url {
        text.push_str(&format!("- pull request: {pr_url}\n"));
    }
    match changes {
        WorktreeChanges::Listed(lines) if lines.is_empty() => {
            text.push_str("- changed files: none\n");
        }
        WorktreeChanges::Listed(lines) => {
            text.push_str(&format!(
                "- changed files vs base ({}; M modified, A added, D deleted, ? untracked):\n",
                lines.len()
            ));
            for line in lines.iter().take(MAX_LISTED_CHANGES) {
                text.push_str(&format!("  {line}\n"));
            }
            if lines.len() > MAX_LISTED_CHANGES {
                text.push_str(&format!(
                    "  ... and {} more\n",
                    lines.len() - MAX_LISTED_CHANGES
                ));
            }
        }
        WorktreeChanges::Unavailable(reason) => {
            text.push_str(&format!("- changed files: unavailable ({reason})\n"));
        }
    }
    text =
        workbee_broker::worktree::delivery::render_delivery_notes(&text, &status.dependency_notes);
    if kept_ttl_mins == 0 {
        text.push_str(
            "Review, commit, or merge from that worktree; WorkBee keeps it until you remove it.",
        );
    } else {
        text.push_str(&format!(
            "Review, commit, or merge from that worktree; WorkBee reclaims it after \
             {kept_ttl_mins} minutes."
        ));
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;

    use chrono::Utc;
    use workbee_broker::protocol::SessionState;

    fn status(profile: PolicyProfile, worktree: Option<&str>) -> SessionStatus {
        let json = serde_json::json!({
            "sessionId": "sess_test",
            "state": "finished",
            "profile": profile,
            "steps": 1,
            "maxSteps": 4,
            "createdAt": Utc::now(),
            "elapsedMs": 1,
            "queueWaitMs": 0,
            "cancelRequested": false,
        });
        let mut status: SessionStatus = serde_json::from_value(json).expect("status");
        assert_eq!(status.state, SessionState::Finished);
        status.worktree_path = worktree.map(PathBuf::from);
        status
    }

    fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .expect("git")
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn kept_worktrees_report_location_commits_and_changes() {
        let mut status = status(PolicyProfile::Editor, Some("/data/worktrees/sess_test"));
        status.branch_name = Some("workbee/sess_test".to_string());
        status.base_commit = Some("abc123".to_string());
        let delivery = Delivery::Kept {
            changes: WorktreeChanges::Listed(vec!["M src/lib.rs".into(), "? notes.md".into()]),
        };
        let text = render(&status, &delivery, 60).expect("editor turn reports");
        assert!(
            text.contains("- worktree: /data/worktrees/sess_test"),
            "{text}"
        );
        assert!(text.contains("- branch: workbee/sess_test"), "{text}");
        assert!(text.contains("- base commit: abc123"), "{text}");
        assert!(text.contains("none (changes are not committed)"), "{text}");
        assert!(text.contains("  M src/lib.rs\n  ? notes.md\n"), "{text}");
        assert!(text.contains("after 60 minutes"), "{text}");
        let never = render(&status, &delivery, 0).expect("editor turn reports");
        assert!(never.contains("keeps it until you remove it"), "{never}");

        status.completed_commit = Some("def456".to_string());
        let text = render(&status, &delivery, 60).expect("editor turn reports");
        assert!(text.contains("- completed commit: def456"), "{text}");
    }

    #[test]
    fn dependency_notes_are_appended_to_editor_deliveries() {
        let mut status = status(PolicyProfile::Editor, Some("/wt"));
        let delivery = Delivery::Kept {
            changes: WorktreeChanges::Listed(Vec::new()),
        };
        let plain = render(&status, &delivery, 60).expect("report");
        assert!(
            !plain.contains("- dependencies:"),
            "no notes, no dependency lines: {plain}"
        );

        status.dependency_notes = vec![
            "dependencies need reinstalling: lockfiles changed since the worktree was created \
             (package-lock.json)"
                .to_string(),
        ];
        let text = render(&status, &delivery, 60).expect("report");
        assert!(
            text.contains("- dependencies: dependencies need reinstalling"),
            "{text}"
        );
        assert!(text.contains("package-lock.json"), "{text}");
        assert!(
            text.find("need reinstalling") < text.find("Review, commit, or merge"),
            "notes come before the closing sentence: {text}"
        );

        let discarded = render(&status, &Delivery::Discarded, 60).expect("report");
        assert!(discarded.contains("need reinstalling"), "{discarded}");
    }

    #[test]
    fn long_change_lists_are_truncated_with_a_count() {
        let status = status(PolicyProfile::Editor, Some("/wt"));
        let lines = (0..MAX_LISTED_CHANGES + 3)
            .map(|index| format!("A f{index}"))
            .collect();
        let delivery = Delivery::Kept {
            changes: WorktreeChanges::Listed(lines),
        };
        let text = render(&status, &delivery, 60).expect("report");
        assert!(text.contains("... and 3 more"), "{text}");
        assert!(
            !text.contains(&format!("A f{MAX_LISTED_CHANGES}\n")),
            "{text}"
        );
    }

    #[test]
    fn discarded_worktrees_say_how_to_keep_changes() {
        let status = status(PolicyProfile::Editor, Some("/wt"));
        let text = render(&status, &Delivery::Discarded, 60).expect("report");
        assert!(text.contains("discarded"), "{text}");
        assert!(text.contains("--keep-worktree"), "{text}");
        assert!(text.contains("[acp]"), "{text}");
    }

    #[test]
    fn non_editor_turns_and_turns_without_a_worktree_report_nothing() {
        let delivery = Delivery::Discarded;
        assert_eq!(
            render(&status(PolicyProfile::Scout, Some("/wt")), &delivery, 60),
            None
        );
        assert_eq!(
            render(&status(PolicyProfile::Editor, None), &delivery, 60),
            None
        );
    }

    #[test]
    fn changes_cover_commits_uncommitted_edits_deletions_and_untracked_files() {
        let tmp = tempfile::tempdir().expect("tmp");
        let dir = tmp.path();
        git(dir, &["init", "--quiet"]);
        git(dir, &["config", "user.email", "test@example.com"]);
        git(dir, &["config", "user.name", "Test"]);
        git(dir, &["config", "commit.gpgsign", "false"]);
        std::fs::write(dir.join("keep.txt"), "a\n").expect("write");
        std::fs::write(dir.join("gone.txt"), "a\n").expect("write");
        std::fs::write(dir.join(".gitignore"), "ignored.log\n").expect("write");
        git(dir, &["add", "."]);
        git(dir, &["commit", "--quiet", "-m", "base"]);
        let base = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("rev-parse");
        let base = String::from_utf8_lossy(&base.stdout).trim().to_string();

        std::fs::write(dir.join("committed.txt"), "c\n").expect("write");
        git(dir, &["add", "committed.txt"]);
        git(dir, &["commit", "--quiet", "-m", "work"]);
        std::fs::write(dir.join("keep.txt"), "b\n").expect("write");
        std::fs::remove_file(dir.join("gone.txt")).expect("remove");
        std::fs::write(dir.join("new.txt"), "n\n").expect("write");
        std::fs::write(dir.join("ignored.log"), "x\n").expect("write");

        let WorktreeChanges::Listed(mut lines) = collect_changes(dir, Some(&base)) else {
            panic!("git must report changes");
        };
        lines.sort();
        assert_eq!(
            lines,
            ["? new.txt", "A committed.txt", "D gone.txt", "M keep.txt"]
        );
    }

    #[test]
    fn missing_worktrees_report_why_changes_are_unavailable() {
        let tmp = tempfile::tempdir().expect("tmp");
        let missing = tmp.path().join("missing");
        assert!(matches!(
            collect_changes(&missing, None),
            WorktreeChanges::Unavailable(_)
        ));
    }

    #[test]
    fn changes_handle_unborn_head_and_root_commits_without_base_commit() {
        let tmp = tempfile::tempdir().expect("tmp");
        let dir = tmp.path();
        git(dir, &["init", "--quiet"]);
        git(dir, &["config", "user.email", "test@example.com"]);
        git(dir, &["config", "user.name", "Test"]);
        git(dir, &["config", "commit.gpgsign", "false"]);

        std::fs::write(dir.join("hello.txt"), "hi\n").expect("write");
        let WorktreeChanges::Listed(lines) = collect_changes(dir, None) else {
            panic!("unborn HEAD must report untracked files");
        };
        assert_eq!(lines, ["? hello.txt"]);

        git(dir, &["add", "hello.txt"]);
        git(dir, &["commit", "--quiet", "-m", "root commit"]);
        std::fs::write(dir.join("extra.txt"), "more\n").expect("write");
        let WorktreeChanges::Listed(mut lines) = collect_changes(dir, None) else {
            panic!("orphan root commit must report committed and untracked files");
        };
        lines.sort();
        assert_eq!(lines, ["? extra.txt", "A hello.txt"]);
    }
}
