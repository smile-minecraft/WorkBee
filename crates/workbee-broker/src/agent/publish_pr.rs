//! `tools.publishPr`: request validation, committing and pushing the worktree
//! branch, and opening (or reusing) the pull request.

use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};
use workbee_codemode::{CodeModeError, HostFuture, PublishPrRequest};
use workbee_core::{PolicyEngine, PolicyProfile};

use std::time::Duration;

use crate::protocol::{Event, EventFrame, PublishPrConfirmationRequest};
use crate::worktree::head_sha;

use super::confirmations::CONFIRM_TIMEOUT_SECS;
use super::host_tools::BrokerHostTools;

pub(super) fn publish_pr<'a>(
    host: &'a BrokerHostTools,
    req: PublishPrRequest,
) -> HostFuture<'a, Value> {
    Box::pin(async move {
        host.exploration_mutation();
        if !host.policy.allows_publish_pr() {
            // Recoverable, not a policy denial: this session was dispatched without
            // publishing rights, so the orchestrator integrates the branch itself. The
            // worker should wrap up its delivery report instead of spending denial steps.
            return Err(CodeModeError::HostToolError {
                tool: "tools.publishPr".to_string(),
                message: "publishPr is not allowed in this session (allowPublishPr is false); \
                          the orchestrator will commit, push, and open the PR from the \
                          worktree and branch in the delivery report"
                    .to_string(),
            });
        }
        if host.policy.profile() != PolicyProfile::Editor || !host.can_publish_pr {
            return Err(CodeModeError::PolicyDenied {
                tool: "tools.publishPr".to_string(),
                reason: "publishPr requires an isolated editor worktree or a reused linked \
                             worktree"
                    .to_string(),
            });
        }
        // An explicit `branchName` decides where the PR branch is pushed; without one the
        // branch the session is bound to is used.
        let branch = publish_branch(req.branch_name.as_deref(), host.branch_name.as_deref())?;

        let commit_message = req.commit_message.trim().to_string();
        let title = req.title.trim().to_string();
        let body = req.body.unwrap_or_default().trim().to_string();
        validate_publish_text("commitMessage", &commit_message)?;
        validate_publish_text("title", &title)?;
        validate_publish_text("body", &body)?;

        let base_branch = match req.base_branch {
            Some(raw) => {
                let trimmed = raw.trim().to_string();
                validate_branch_arg("baseBranch", &trimmed)?;
                Some(trimmed)
            }
            None => None,
        };
        let draft = req.draft.unwrap_or(false);

        let workspace = host.workspace.clone();
        let policy = Arc::clone(&host.policy);
        let base_commit = host.base_commit.clone();

        // Local prechecks (scope, protected branch, sensitive paths, committed paths) run
        // first; only a publishable change may ask the user. The confirmation wait itself is
        // asynchronous so it holds no blocking thread and no lock other bees need.
        let precheck = {
            let workspace = workspace.clone();
            let policy = Arc::clone(&policy);
            let branch = branch.clone();
            let base_commit = base_commit.clone();
            tokio::task::spawn_blocking(move || {
                precheck_publish(&workspace, &policy, &branch, base_commit.as_deref())
            })
            .await
            .map_err(|err| CodeModeError::HostToolError {
                tool: "tools.publishPr".to_string(),
                message: format!("publish precheck task failed: {err}"),
            })??
        };

        let confirmed = host.publish_confirmations.is_some();
        if let Some(confirmations) = &host.publish_confirmations {
            let confirmation_id = workbee_core::generate_session_id();
            let pending = confirmations.ask(&host.session_id, &confirmation_id);
            let request = PublishPrConfirmationRequest {
                session_id: host.session_id.clone(),
                confirmation_id,
                branch_name: branch.clone(),
                changed_file_count: precheck.changed_file_count,
                commit_message_title: commit_message
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                pr_title: title.clone(),
                timeout_secs: CONFIRM_TIMEOUT_SECS,
            };
            let _ = host
                .events
                .send(EventFrame::new(Event::PublishPrConfirmationRequested(
                    Box::new(request),
                )));
            if !pending
                .wait(Duration::from_secs(CONFIRM_TIMEOUT_SECS))
                .await
            {
                return Err(CodeModeError::HostToolError {
                    tool: "tools.publishPr".to_string(),
                    message: "publishPr was not confirmed by the user; nothing was pushed or opened. Wrap up with a delivery report instead"
                        .to_string(),
                });
            }
        }

        let result = tokio::task::spawn_blocking(move || {
            if confirmed {
                // The user approved what the first precheck saw; the worktree may have changed
                // during the wait, so re-run every precheck and push only the approved state.
                let fresh = precheck_publish(&workspace, &policy, &branch, base_commit.as_deref())?;
                if fresh != precheck {
                    return Err(CodeModeError::HostToolError {
                        tool: "tools.publishPr".to_string(),
                        message: "the worktree changed while waiting for confirmation; nothing was pushed or opened. Call tools.publishPr again to ask for a fresh confirmation"
                            .to_string(),
                    });
                }
            }
            publish_worktree_pr(
                &workspace,
                &policy,
                &branch,
                &commit_message,
                &title,
                &body,
                base_branch.as_deref(),
                draft,
                precheck,
            )
        })
        .await
        .map_err(|err| CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: format!("publish task failed: {err}"),
        })??;

        if let Some(url) = result.get("prUrl").and_then(Value::as_str)
            && let Ok(mut slot) = host.published_pr.lock()
        {
            *slot = Some(url.to_string());
        }
        // Publishing pushes the branch and may move `HEAD`, so nothing this worktree cached
        // is trusted afterwards.
        host.cache.invalidate_workspace(&host.workspace);
        Ok(result)
    })
}

fn validate_publish_text(field: &str, text: &str) -> Result<(), CodeModeError> {
    if text.contains('\0') {
        return Err(CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: format!("{field} contains invalid NUL byte"),
        });
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("co-authored-by:") {
        return Err(CodeModeError::PolicyDenied {
            tool: "tools.publishPr".to_string(),
            reason: format!("{field} must not include Co-Authored-By trailers"),
        });
    }
    if contains_smilework_id(&lower) {
        return Err(CodeModeError::PolicyDenied {
            tool: "tools.publishPr".to_string(),
            reason: format!("{field} must not contain internal work tracking IDs"),
        });
    }
    Ok(())
}

fn contains_smilework_id(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    let prefix = b"work-";
    let mut i = 0;
    while i + prefix.len() + 8 <= bytes.len() {
        if &bytes[i..i + prefix.len()] == prefix {
            let hex_slice = &bytes[i + prefix.len()..i + prefix.len() + 8];
            if hex_slice.iter().all(|b| b.is_ascii_hexdigit())
                && bytes.get(i + prefix.len() + 8) == Some(&b'-')
            {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn is_forbidden_remote_path(rel_path: &str) -> bool {
    Path::new(rel_path).components().any(|component| {
        matches!(
            component.as_os_str().to_str(),
            Some(".ultrawork") | Some(".project-doc")
        )
    })
}

fn parse_porcelain_z_paths(raw: &[u8]) -> Result<Vec<String>, CodeModeError> {
    let mut paths = Vec::new();
    let mut iter = raw.split(|&b| b == 0).filter(|entry| !entry.is_empty());
    while let Some(entry) = iter.next() {
        if entry.len() < 4 || entry[2] != b' ' {
            return Err(CodeModeError::HostToolError {
                tool: "tools.publishPr".to_string(),
                message: "unexpected git status --porcelain=v1 -z entry".to_string(),
            });
        }
        let status_xy = &entry[..2];
        let path = String::from_utf8_lossy(&entry[3..]).into_owned();
        paths.push(path);
        // Rename (`R`) and copy (`C`) records carry the original path as the next NUL field.
        if (status_xy.contains(&b'R') || status_xy.contains(&b'C'))
            && let Some(orig) = iter.next()
        {
            paths.push(String::from_utf8_lossy(orig).into_owned());
        }
    }
    Ok(paths)
}

/// Rejects branch names that could be parsed as CLI flags or escape the ref namespace.
///
/// The push target (`branch`) additionally may not be a protected branch; a `baseBranch` may
/// legitimately be `main` or `master`, so only its shape is checked.
fn validate_branch_arg(label: &str, branch: &str) -> Result<(), CodeModeError> {
    let checked = if label == "branch" {
        workbee_core::validate_branch_name(branch)
    } else {
        workbee_core::validate_branch_syntax(branch)
    };
    checked.map_err(|reason| CodeModeError::HostToolError {
        tool: "tools.publishPr".to_string(),
        message: format!("invalid {label} '{branch}': {reason}"),
    })
}

/// Resolves the branch a `tools.publishPr` call pushes to.
///
/// An explicit `branchName` wins over the branch the session is bound to; either way the result
/// must be a usable, non-protected branch name.
fn publish_branch(explicit: Option<&str>, bound: Option<&str>) -> Result<String, CodeModeError> {
    let branch = match explicit {
        Some(raw) => raw.trim().to_string(),
        None => bound
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .ok_or_else(|| CodeModeError::PolicyDenied {
                tool: "tools.publishPr".to_string(),
                reason: "publishPr requires a feature branch name".to_string(),
            })?
            .to_string(),
    };
    validate_branch_arg("branch", &branch)?;
    Ok(branch)
}

/// Lists the paths touched by commits between `base_commit` (or the whole history) and HEAD.
fn committed_paths_since(
    workspace: &Path,
    base_commit: Option<&str>,
) -> Result<Vec<String>, CodeModeError> {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C").arg(workspace).env("GIT_OPTIONAL_LOCKS", "0");
    match base_commit {
        Some(base) => {
            cmd.args(["diff", "--name-only", "-z", &format!("{base}..HEAD")]);
        }
        None => {
            // Works for root commits on newly initialized/orphan repositories as well.
            cmd.args([
                "diff-tree",
                "--no-commit-id",
                "--name-only",
                "-r",
                "-z",
                "--root",
                "HEAD",
            ]);
        }
    }
    let output = cmd.output().map_err(|err| CodeModeError::HostToolError {
        tool: "tools.publishPr".to_string(),
        message: format!("failed to list committed paths: {err}"),
    })?;
    if !output.status.success() {
        return Err(CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: format!(
                "git path listing failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        });
    }
    Ok(output
        .stdout
        .split(|&b| b == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| String::from_utf8_lossy(entry).into_owned())
        .collect())
}

/// Applies the dirty-worktree path rules to commits that are already on the branch.
fn ensure_committed_paths_allowed(
    workspace: &Path,
    policy: &PolicyEngine,
    base_commit: Option<&str>,
) -> Result<(), CodeModeError> {
    for rel in committed_paths_since(workspace, base_commit)? {
        if is_forbidden_remote_path(&rel) {
            return Err(CodeModeError::PolicyDenied {
                tool: "tools.publishPr".to_string(),
                reason: format!("refusing to publish internal/local path '{rel}'"),
            });
        }
        policy.check_write(Path::new(&rel))?;
    }
    Ok(())
}

fn commit_and_push_worktree(
    workspace: &Path,
    branch: &str,
    commit_message: &str,
    has_changes: bool,
) -> Result<String, CodeModeError> {
    if has_changes {
        run_host_cmd(workspace, "git", &["add", "-A", "--", "."])?;
        run_host_cmd(workspace, "git", &["commit", "-m", commit_message])?;
    }
    let commit_sha = head_sha(workspace)
        .map_err(|err| CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: err.to_string(),
        })?
        .ok_or_else(|| CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: "could not resolve HEAD commit SHA after commit".to_string(),
        })?;
    // Qualify the destination so pushing to an explicit override branch works even when that
    // branch does not exist locally or on `origin` yet.
    let remote_ref = if branch.starts_with("refs/") {
        branch.to_string()
    } else {
        format!("refs/heads/{branch}")
    };
    let refspec = format!("HEAD:{remote_ref}");
    run_host_cmd(workspace, "git", &["push", "-u", "origin", &refspec])?;
    Ok(commit_sha)
}

/// Outcome of the local prechecks that must pass before any confirmation ask or push.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PublishPrecheck {
    /// Whether the worktree has uncommitted changes the publish would commit first.
    has_changes: bool,
    /// Changed-file count reported to the user (dirty paths, or committed paths when clean).
    changed_file_count: usize,
    /// `HEAD` at precheck time; a confirmed publish refuses if it moved during the wait.
    head: Option<String>,
    /// Raw `git status --porcelain=v1 -z` output, so any rename, swap, or new path made while
    /// waiting for the user invalidates the approval.
    status: Vec<u8>,
    /// Content hashes of the dirty paths, so an in-place edit to an already-changed file
    /// during the wait also invalidates the approval.
    dirty_content: Vec<u8>,
}

/// Runs every local precheck (scope, protected branch, sensitive/internal paths, committed
/// paths) without touching the remote. Confirmation, when enabled, happens after this.
fn precheck_publish(
    workspace: &Path,
    policy: &PolicyEngine,
    branch: &str,
    base_commit: Option<&str>,
) -> Result<PublishPrecheck, CodeModeError> {
    validate_branch_arg("branch", branch)?;
    let status_out = std::process::Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["status", "--porcelain=v1", "-z", "-uall"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .map_err(|err| CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: format!("failed to inspect git status: {err}"),
        })?;
    if !status_out.status.success() {
        return Err(CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: format!(
                "git status failed: {}",
                String::from_utf8_lossy(&status_out.stderr).trim()
            ),
        });
    }

    let changed_paths = parse_porcelain_z_paths(&status_out.stdout)?;
    for rel in &changed_paths {
        if is_forbidden_remote_path(rel) {
            return Err(CodeModeError::PolicyDenied {
                tool: "tools.publishPr".to_string(),
                reason: format!("refusing to publish internal/local path '{rel}'"),
            });
        }
        policy.check_write(Path::new(rel))?;
    }

    let has_changes = !changed_paths.is_empty();
    let head = head_sha(workspace).map_err(|err| CodeModeError::HostToolError {
        tool: "tools.publishPr".to_string(),
        message: err.to_string(),
    })?;
    let dirty_content = hash_dirty_paths(workspace, &changed_paths)?;
    let changed_file_count = if has_changes {
        changed_paths.len()
    } else {
        if head.is_none() || head.as_deref() == base_commit {
            return Err(CodeModeError::HostToolError {
                tool: "tools.publishPr".to_string(),
                message: "no worktree changes or new commits to publish".to_string(),
            });
        }
        ensure_committed_paths_allowed(workspace, policy, base_commit)?;
        committed_paths_since(workspace, base_commit)?.len()
    };
    Ok(PublishPrecheck {
        has_changes,
        changed_file_count,
        head,
        status: status_out.stdout,
        dirty_content,
    })
}

/// Hashes the dirty paths' contents with `git hash-object` (missing paths hash as deleted).
fn hash_dirty_paths(workspace: &Path, paths: &[String]) -> Result<Vec<u8>, CodeModeError> {
    let existing: Vec<&String> = paths
        .iter()
        .filter(|rel| workspace.join(rel).is_file())
        .collect();
    if existing.is_empty() {
        return Ok(Vec::new());
    }
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["hash-object", "--no-filters", "--"])
        .args(existing.iter().map(|rel| rel.as_str()))
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .map_err(|err| CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: format!("failed to hash changed files: {err}"),
        })?;
    if !output.status.success() {
        return Err(CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: format!(
                "git hash-object failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        });
    }
    Ok(output.stdout)
}

#[allow(clippy::too_many_arguments)]
fn publish_worktree_pr(
    workspace: &Path,
    _policy: &PolicyEngine,
    branch: &str,
    commit_message: &str,
    title: &str,
    body: &str,
    base_branch: Option<&str>,
    draft: bool,
    precheck: PublishPrecheck,
) -> Result<Value, CodeModeError> {
    let has_changes = precheck.has_changes;

    let commit_sha = commit_and_push_worktree(workspace, branch, commit_message, has_changes)?;

    if let Some(existing) = existing_open_pr(workspace, branch) {
        // The sandbox has no `gh`, so a draft PR opened by an earlier call can never be promoted
        // by the model itself: this call promotes it when a ready PR was asked for.
        let update = update_existing_pr(existing, draft, || mark_pr_ready(workspace, branch))?;
        return Ok(json!({
            "commitSha": commit_sha,
            "branchName": branch,
            "baseBranch": base_branch,
            "prUrl": update.pr_url,
            "created": false,
            "draft": update.draft,
            "markedReadyForReview": update.marked_ready,
        }));
    }

    let mut gh_args: Vec<&str> = vec![
        "pr", "create", "--head", branch, "--title", title, "--body", body,
    ];
    if let Some(base) = base_branch {
        gh_args.push("--base");
        gh_args.push(base);
    }
    if draft {
        gh_args.push("--draft");
    }
    let pr_stdout = run_host_cmd(workspace, "gh", &gh_args)?;
    let pr_url = pr_stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.starts_with("https://") || line.starts_with("http://"))
        .ok_or_else(|| CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: format!("gh pr create did not output a PR URL: {pr_stdout}"),
        })?
        .to_string();

    Ok(json!({
        "commitSha": commit_sha,
        "branchName": branch,
        "baseBranch": base_branch,
        "prUrl": pr_url,
        "created": true,
        "draft": draft,
        "markedReadyForReview": false,
    }))
}

fn run_host_cmd(workspace: &Path, program: &str, args: &[&str]) -> Result<String, CodeModeError> {
    let output = std::process::Command::new(program)
        .current_dir(workspace)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GH_PROMPT_DISABLED", "1")
        .output()
        .map_err(|err| CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: format!("failed to run {program}: {err}"),
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: format!("{program} {} failed: {detail}", args.join(" ")),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The open pull request a branch already has, as reported by `gh pr view`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExistingPr {
    url: String,
    /// Whether the PR is still a draft, i.e. whether it needs `gh pr ready` to become reviewable.
    is_draft: bool,
}

/// State of an existing PR after `tools.publishPr` updated it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExistingPrUpdate {
    pr_url: String,
    /// Draft state once the update is done.
    draft: bool,
    /// Whether this call promoted a draft PR to ready for review.
    marked_ready: bool,
}

/// Promotes an existing draft PR when a ready PR was requested, and reports the result.
///
/// `mark_ready` is injected so the draft-to-ready transition is unit-testable without `gh`.
/// A failed promotion is returned as an error: silently leaving the PR a draft is the exact
/// outcome this exists to prevent.
fn update_existing_pr(
    existing: ExistingPr,
    draft: bool,
    mark_ready: impl FnOnce() -> Result<(), CodeModeError>,
) -> Result<ExistingPrUpdate, CodeModeError> {
    let marked_ready = !draft && existing.is_draft;
    if marked_ready {
        mark_ready()?;
    }
    Ok(ExistingPrUpdate {
        pr_url: existing.url,
        draft: existing.is_draft && !marked_ready,
        marked_ready,
    })
}

/// Runs `gh pr ready <branch>` to move a draft PR to ready for review.
fn mark_pr_ready(workspace: &Path, branch: &str) -> Result<(), CodeModeError> {
    run_host_cmd(workspace, "gh", &["pr", "ready", branch]).map(|_| ())
}

/// Parses `gh pr view --json url,state,isDraft` output, keeping only an open PR.
///
/// A `gh` that does not report `isDraft` is read as a ready PR, never as a draft.
fn parse_open_pr_view(raw: &[u8]) -> Option<ExistingPr> {
    let parsed: Value = serde_json::from_slice(raw).ok()?;
    let state = parsed.get("state").and_then(Value::as_str)?;
    if !state.eq_ignore_ascii_case("OPEN") {
        return None;
    }
    let url = parsed.get("url").and_then(Value::as_str)?.to_string();
    let is_draft = parsed
        .get("isDraft")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(ExistingPr { url, is_draft })
}

fn existing_open_pr(workspace: &Path, branch: &str) -> Option<ExistingPr> {
    let output = std::process::Command::new("gh")
        .current_dir(workspace)
        .args(["pr", "view", branch, "--json", "url,state,isDraft"])
        .env("GH_PROMPT_DISABLED", "1")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_open_pr_view(&output.stdout)
}

#[cfg(test)]
mod publish_pr_tests {
    use super::*;
    use tempfile::tempdir;
    use workbee_core::{PolicyConfig, PresetsConfig};

    #[test]
    fn validate_publish_text_rejects_ai_trailers_and_work_ids() {
        assert!(validate_publish_text("commitMessage", "feat: add jwt auth").is_ok());
        assert!(
            validate_publish_text(
                "commitMessage",
                "feat: add jwt auth\n\nCo-Authored-By: Assistant <ai@example.com>"
            )
            .is_err()
        );
        assert!(
            validate_publish_text(
                "title",
                "feat: work-9eaf3355-cd84-46d4-9457-03b4d56c197c fix"
            )
            .is_err()
        );
        assert!(is_forbidden_remote_path(".ultrawork/state.md"));
        assert!(is_forbidden_remote_path(".project-doc/spec.md"));
        assert!(!is_forbidden_remote_path("src/lib.rs"));
    }

    #[test]
    fn parse_porcelain_z_handles_modified_untracked_and_renamed_paths() {
        let raw = b" M src/lib.rs\0?? tests/new_test.rs\0R  src/new_name.rs\0src/old_name.rs\0";
        let paths = parse_porcelain_z_paths(raw).expect("parse");
        assert_eq!(
            paths,
            vec![
                "src/lib.rs",
                "tests/new_test.rs",
                "src/new_name.rs",
                "src/old_name.rs",
            ]
        );
    }

    #[test]
    fn publish_worktree_pr_rejects_out_of_scope_and_internal_paths() {
        let ws = tempdir().expect("ws");
        std::process::Command::new("git")
            .arg("-C")
            .arg(ws.path())
            .args(["init", "-q"])
            .status()
            .expect("git init");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir");
        std::fs::write(ws.path().join("src/a.rs"), "pub fn a() {}\n").expect("write");
        std::fs::write(ws.path().join("README.md"), "# hi\n").expect("write");

        let policy = PolicyEngine::new(PolicyConfig {
            profile: PolicyProfile::Editor,
            worktree_root: ws.path().to_path_buf(),
            scope_paths: vec!["src/**".to_string()],
            session_temp_dir: None,
            allow_in_place: false,
            network_access: workbee_core::NetworkAccess::Deny,
            presets: PresetsConfig::default(),
            mcp_allowlist: std::collections::BTreeSet::new(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: true,
        })
        .expect("policy");

        let err = precheck_publish(ws.path(), &policy, "feat/test", None)
            .expect_err("README.md outside src/** must be rejected");
        assert!(matches!(err, CodeModeError::Core(_)), "{err:?}");
    }

    #[test]
    fn precheck_changes_when_a_dirty_file_is_edited_in_place() {
        let ws = tempdir().expect("ws");
        git(ws.path(), &["init", "-q"]);
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir");
        std::fs::write(ws.path().join("src/a.rs"), "pub fn a() {}\n").expect("write");
        let policy = editor_policy(ws.path(), &["src/**"]);

        let approved = precheck_publish(ws.path(), &policy, "feat/test", None).expect("first");
        let unchanged = precheck_publish(ws.path(), &policy, "feat/test", None).expect("again");
        assert_eq!(
            approved, unchanged,
            "an untouched worktree keeps its approval"
        );

        // Same path, same count, same porcelain status: only the content differs.
        std::fs::write(ws.path().join("src/a.rs"), "pub fn b() {}\n").expect("rewrite");
        let edited = precheck_publish(ws.path(), &policy, "feat/test", None).expect("edited");
        assert_eq!(approved.changed_file_count, edited.changed_file_count);
        assert_ne!(
            approved, edited,
            "an in-place edit must invalidate the approval"
        );
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn editor_policy(root: &Path, scope: &[&str]) -> PolicyEngine {
        PolicyEngine::new(PolicyConfig {
            profile: PolicyProfile::Editor,
            worktree_root: root.to_path_buf(),
            scope_paths: scope.iter().map(|s| s.to_string()).collect(),
            session_temp_dir: None,
            allow_in_place: false,
            network_access: workbee_core::NetworkAccess::Deny,
            presets: PresetsConfig::default(),
            mcp_allowlist: std::collections::BTreeSet::new(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: true,
        })
        .expect("policy")
    }

    #[test]
    fn publish_worktree_pr_rejects_flag_like_branch_names() {
        let ws = tempdir().expect("ws");
        let policy = editor_policy(ws.path(), &["src/**"]);
        for branch in [
            "--upload-pack=evil",
            "feat/../main",
            "feat branch",
            "feat\0branch",
        ] {
            let err = precheck_publish(ws.path(), &policy, branch, None)
                .expect_err("branch must be rejected");
            assert!(
                matches!(err, CodeModeError::HostToolError { .. }),
                "{branch}: {err:?}"
            );
        }
    }

    #[test]
    fn publish_branch_prefers_the_explicit_name_and_rejects_protected_targets() {
        assert_eq!(
            publish_branch(Some("feat/override"), Some("feat/bound")).expect("explicit"),
            "feat/override"
        );
        assert_eq!(
            publish_branch(None, Some("feat/bound")).expect("bound"),
            "feat/bound"
        );
        assert_eq!(
            publish_branch(Some("  feat/trimmed  "), None).expect("trimmed"),
            "feat/trimmed"
        );

        for protected in ["main", "master", "HEAD", "head", "refs/heads/main"] {
            let err = publish_branch(Some(protected), Some("feat/bound"))
                .expect_err("a protected push target must be rejected");
            assert!(err.to_string().contains("protected"), "{protected}: {err}");
        }

        let err = publish_branch(None, None).expect_err("no branch at all");
        assert!(
            err.to_string().contains("requires a feature branch"),
            "{err}"
        );

        // A `baseBranch` may legitimately be the protected branch a PR targets.
        assert!(validate_branch_arg("baseBranch", "main").is_ok());
        assert!(validate_branch_arg("baseBranch", "master").is_ok());
        assert!(validate_branch_arg("branch", "main").is_err());
        assert!(validate_branch_arg("branch", "feat/ok").is_ok());
    }

    #[test]
    fn commit_and_push_worktree_publishes_to_a_local_bare_remote() {
        let root = tempdir().expect("root");
        let remote = root.path().join("remote.git");
        let ws = root.path().join("work");
        std::fs::create_dir_all(&remote).expect("mkdir remote");
        std::fs::create_dir_all(&ws).expect("mkdir work");
        git(&remote, &["init", "--bare", "-q"]);
        git(&ws, &["init", "-q"]);
        git(&ws, &["config", "user.email", "dev@example.com"]);
        git(&ws, &["config", "user.name", "Dev"]);
        git(
            &ws,
            &["remote", "add", "origin", remote.to_str().expect("utf8")],
        );
        std::fs::create_dir_all(ws.join("src")).expect("mkdir src");
        std::fs::write(ws.join("src/lib.rs"), "pub fn a() {}\n").expect("write");

        let sha =
            commit_and_push_worktree(&ws, "feat/test", "feat: update", true).expect("publish");

        assert_eq!(git(&remote, &["rev-parse", "refs/heads/feat/test"]), sha);
        assert_eq!(
            git(&remote, &["log", "-1", "--pretty=%s", "feat/test"]),
            "feat: update"
        );
    }

    #[test]
    fn ensure_committed_paths_allowed_rejects_internal_paths_already_committed() {
        let ws = tempdir().expect("ws");
        git(ws.path(), &["init", "-q"]);
        git(ws.path(), &["config", "user.email", "dev@example.com"]);
        git(ws.path(), &["config", "user.name", "Dev"]);
        std::fs::create_dir_all(ws.path().join(".project-doc")).expect("mkdir");
        std::fs::write(ws.path().join(".project-doc/spec.md"), "# spec\n").expect("write");
        git(ws.path(), &["add", "-A"]);
        git(ws.path(), &["commit", "-qm", "docs"]);

        let policy = editor_policy(ws.path(), &["**"]);
        let err = ensure_committed_paths_allowed(ws.path(), &policy, None)
            .expect_err("internal path must be rejected");
        assert!(matches!(err, CodeModeError::PolicyDenied { .. }), "{err:?}");
    }

    #[test]
    fn an_existing_draft_pr_is_promoted_when_a_ready_pr_is_requested() {
        let existing = ExistingPr {
            url: "https://github.com/o/r/pull/7".to_string(),
            is_draft: true,
        };

        let mut promotions = 0;
        let update = update_existing_pr(existing.clone(), false, || {
            promotions += 1;
            Ok(())
        })
        .expect("promotion succeeds");
        assert_eq!(promotions, 1, "`gh pr ready` runs exactly once");
        assert!(update.marked_ready);
        assert!(!update.draft, "the PR is ready for review afterwards");
        assert_eq!(update.pr_url, existing.url);

        // A draft PR that is still wanted as a draft must not be touched.
        let mut promotions = 0;
        let kept = update_existing_pr(existing, true, || {
            promotions += 1;
            Ok(())
        })
        .expect("no promotion needed");
        assert_eq!(promotions, 0);
        assert!(!kept.marked_ready);
        assert!(kept.draft);
    }

    #[test]
    fn a_ready_pr_is_left_alone_and_a_failed_promotion_is_reported() {
        let ready = ExistingPr {
            url: "https://github.com/o/r/pull/8".to_string(),
            is_draft: false,
        };
        let unchanged = update_existing_pr(ready, false, || {
            panic!("a ready PR must not be promoted again")
        })
        .expect("no promotion needed");
        assert!(!unchanged.marked_ready);
        assert!(!unchanged.draft);

        let draft = ExistingPr {
            url: "https://github.com/o/r/pull/9".to_string(),
            is_draft: true,
        };
        let err = update_existing_pr(draft, false, || {
            Err(CodeModeError::HostToolError {
                tool: "tools.publishPr".to_string(),
                message: "gh pr ready failed: not logged in".to_string(),
            })
        })
        .expect_err("a failed promotion must surface instead of leaving a draft PR");
        assert!(err.to_string().contains("gh pr ready failed"), "{err}");
    }

    #[test]
    fn parse_open_pr_view_reads_the_draft_flag_and_ignores_closed_prs() {
        let draft = parse_open_pr_view(
            br#"{"url":"https://github.com/o/r/pull/1","state":"OPEN","isDraft":true}"#,
        )
        .expect("open draft");
        assert!(draft.is_draft);
        assert_eq!(draft.url, "https://github.com/o/r/pull/1");

        let ready = parse_open_pr_view(
            br#"{"url":"https://github.com/o/r/pull/2","state":"OPEN","isDraft":false}"#,
        )
        .expect("open ready for review");
        assert!(!ready.is_draft);

        // An older `gh` that omits `isDraft` must not be read as a draft.
        let legacy =
            parse_open_pr_view(br#"{"url":"https://github.com/o/r/pull/3","state":"OPEN"}"#)
                .expect("open without isDraft");
        assert!(!legacy.is_draft);

        assert!(
            parse_open_pr_view(
                br#"{"url":"https://github.com/o/r/pull/4","state":"MERGED","isDraft":false}"#
            )
            .is_none(),
            "a closed PR is not reused"
        );
        assert!(parse_open_pr_view(b"not json").is_none());
    }
}
