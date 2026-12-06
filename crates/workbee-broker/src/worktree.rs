//! Git worktree lifecycle management and TTL garbage collection.
//!
//! `.project-doc/workbee-v1-spec.md` §8.2 restricts worktrees to `editor` sessions:
//! - `scout` and `verifier` never get one.
//! - `editor` gets `<data_dir>/worktrees/<sessionId>/` with shared build caches injected.
//! - `keepWorktree = false` removes the worktree (`remove --force` + `prune`) as soon as the session
//!   settles; `keepWorktree = true` retains it (marked by a `<sessionId>.keep` sidecar) for
//!   SmileWork `verify_run` until an explicit cleanup or until it becomes older than
//!   `kept_worktree_ttl_mins`. A kept worktree the session left untouched is removed right away.
//!
//! Garbage collection only ever touches directory entries directly under
//! `<data_dir>/worktrees/` that are registered git linked worktrees of a real repository, so it can
//! never delete unrelated user directories.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use chrono::{DateTime, Utc};

use workbee_core::{GcReport, StorageLayout};

use crate::error::BrokerError;

/// Subdirectory of `data_dir` holding shared build caches.
pub const BUILD_CACHE_DIR_NAME: &str = "build-caches";

/// Prefix required for every session worktree directory name.
pub const SESSION_DIR_PREFIX: &str = "sess_";

/// A worktree created and owned by the broker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedWorktree {
    /// Session that owns the worktree.
    pub session_id: String,
    /// Absolute worktree path (`<data_dir>/worktrees/<sessionId>`).
    pub path: PathBuf,
    /// Branch checked out in the worktree.
    pub branch: String,
    /// Repository the worktree was linked from.
    pub repo_root: PathBuf,
    /// `HEAD` of the repository recorded when the worktree was created.
    pub base_commit: Option<String>,
    /// Environment injected for shared build caches.
    pub env: BTreeMap<String, String>,
}

/// Creates, removes, and reaps session worktrees under `<data_dir>/worktrees/`.
#[derive(Debug, Clone)]
pub struct WorktreeManager {
    worktrees_root: PathBuf,
    build_cache_root: PathBuf,
    share_build_caches: bool,
}

impl WorktreeManager {
    /// Builds a manager bound to `layout` and the `share_build_caches` setting.
    pub fn new(layout: &StorageLayout, share_build_caches: bool) -> Self {
        Self {
            worktrees_root: layout.worktrees_dir(),
            build_cache_root: layout.data_dir().join(BUILD_CACHE_DIR_NAME),
            share_build_caches,
        }
    }

    /// Builds a manager from explicit roots (useful for tests and alternate layouts).
    pub fn with_roots(worktrees_root: PathBuf, build_cache_root: PathBuf, share: bool) -> Self {
        Self {
            worktrees_root,
            build_cache_root,
            share_build_caches: share,
        }
    }

    /// Returns `<data_dir>/worktrees`.
    pub fn worktrees_root(&self) -> &Path {
        &self.worktrees_root
    }

    /// Returns the shared cargo target directory used by every worktree.
    pub fn cargo_target_dir(&self) -> PathBuf {
        self.build_cache_root.join("cargo-target")
    }

    /// Returns the environment injected into worktrees so builds share one cache.
    pub fn build_cache_env(&self) -> BTreeMap<String, String> {
        if !self.share_build_caches {
            return BTreeMap::new();
        }
        let root = self.build_cache_root.to_string_lossy().into_owned();
        BTreeMap::from([
            (
                "CARGO_TARGET_DIR".to_string(),
                self.cargo_target_dir().to_string_lossy().into_owned(),
            ),
            ("CARGO_INCREMENTAL".to_string(), "1".to_string()),
            ("SCCACHE_DIR".to_string(), format!("{root}/sccache")),
            ("GOCACHE".to_string(), format!("{root}/go-build")),
        ])
    }

    /// Creates `<worktrees_root>/<session_id>` as a linked git worktree on a new `branch`.
    pub fn create(
        &self,
        repo_root: &Path,
        session_id: &str,
        branch: &str,
    ) -> Result<ManagedWorktree, BrokerError> {
        if !session_id.starts_with(SESSION_DIR_PREFIX) {
            return Err(BrokerError::InvalidRequest(format!(
                "session id '{session_id}' must start with '{SESSION_DIR_PREFIX}'"
            )));
        }
        let repo_root = repo_root
            .canonicalize()
            .map_err(|source| BrokerError::io(repo_root, source))?;
        let repo = git_toplevel(&repo_root)?.ok_or_else(|| {
            BrokerError::Worktree(format!(
                "{} is not inside a git work tree",
                repo_root.display()
            ))
        })?;

        std::fs::create_dir_all(&self.worktrees_root)
            .map_err(|source| BrokerError::io(&self.worktrees_root, source))?;
        // Keep the caller-visible path under the configured root (no `/var` -> `/private/var`
        // canonicalization surprises); git accepts absolute paths as-is.
        let path = self.worktrees_root.join(session_id);
        if path.exists() {
            return Err(BrokerError::Worktree(format!(
                "worktree path {} already exists",
                path.display()
            )));
        }

        // Newly `git init`ed repositories have an unborn `HEAD` with no commit yet; use
        // `git worktree add --orphan` so editor sessions work without requiring a dummy commit.
        let base_commit = head_sha(&repo)?;
        if base_commit.is_some() {
            run_git(
                &repo,
                [
                    "worktree",
                    "add",
                    "-b",
                    branch,
                    path.to_string_lossy().as_ref(),
                    "HEAD",
                ],
            )?;
        } else {
            run_git(
                &repo,
                [
                    "worktree",
                    "add",
                    "--orphan",
                    "-b",
                    branch,
                    path.to_string_lossy().as_ref(),
                ],
            )?;
        }

        let env = self.build_cache_env();
        for key in ["CARGO_TARGET_DIR", "SCCACHE_DIR", "GOCACHE"] {
            if let Some(dir) = env.get(key) {
                std::fs::create_dir_all(dir).map_err(|source| BrokerError::io(dir, source))?;
            }
        }

        Ok(ManagedWorktree {
            session_id: session_id.to_string(),
            path,
            branch: branch.to_string(),
            repo_root: repo,
            base_commit,
            env,
        })
    }

    /// Persists that the worktree at `path` must outlive its session (see
    /// [`workbee_core::worktree_keep_marker`]), so GC applies `kept_worktree_ttl_mins` even after a
    /// broker restart.
    pub fn mark_kept(&self, path: &Path) -> Result<(), BrokerError> {
        let marker = workbee_core::worktree_keep_marker(path);
        std::fs::write(&marker, b"").map_err(|source| BrokerError::io(&marker, source))
    }

    /// Removes `worktree` with `git worktree remove --force` followed by `git worktree prune`.
    pub fn remove(&self, worktree: &ManagedWorktree) -> Result<(), BrokerError> {
        self.remove_path(&worktree.repo_root, &worktree.path)
    }

    /// Removes a linked worktree by repository root and path, then prunes the admin directory.
    pub fn remove_path(&self, repo_root: &Path, path: &Path) -> Result<(), BrokerError> {
        let repo = git_toplevel(repo_root)?.ok_or_else(|| {
            BrokerError::Worktree(format!(
                "{} is not inside a git work tree",
                repo_root.display()
            ))
        })?;

        if path.exists() {
            run_git(
                &repo,
                [
                    "worktree",
                    "remove",
                    "--force",
                    path.to_string_lossy().as_ref(),
                ],
            )?;
        }
        run_git(&repo, ["worktree", "prune"])?;

        if path.exists() {
            std::fs::remove_dir_all(path).map_err(|source| BrokerError::io(path, source))?;
        }
        let marker = workbee_core::worktree_keep_marker(path);
        match std::fs::remove_file(&marker) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(BrokerError::io(&marker, source)),
        }
    }

    /// Whether the worktree at `path` holds no session work: `HEAD` still equals `base_commit` and
    /// `git status --porcelain` is empty. Any doubt (no base, git failure) counts as changed.
    pub fn is_pristine(path: &Path, base_commit: Option<&str>) -> bool {
        let Some(base) = base_commit else {
            return false;
        };
        if head_sha(path).ok().flatten().as_deref() != Some(base) {
            return false;
        }
        matches!(
            run_git(path, ["status", "--porcelain"]),
            Ok(status) if status.trim().is_empty()
        )
    }

    /// Removes every worktree registered to `live` sessions that is no longer active.
    pub fn cleanup_sessions<'a>(
        &self,
        worktrees: impl IntoIterator<Item = &'a ManagedWorktree>,
    ) -> Result<Vec<PathBuf>, BrokerError> {
        let mut removed = Vec::new();
        for worktree in worktrees {
            self.remove(worktree)?;
            removed.push(worktree.path.clone());
        }
        Ok(removed)
    }

    /// Stale worktrees [`Self::gc_stale`] would remove: `(path, repository, bytes)`.
    pub fn plan_stale(
        &self,
        layout: &StorageLayout,
        now: DateTime<Utc>,
        live_sessions: &BTreeSet<String>,
    ) -> Result<Vec<(PathBuf, PathBuf, u64)>, BrokerError> {
        let mut plan = Vec::new();
        for path in layout.list_stale_worktrees(now)? {
            let Some(session_id) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !session_id.starts_with(SESSION_DIR_PREFIX) || live_sessions.contains(session_id) {
                continue;
            }
            if path.parent() != Some(self.worktrees_root.as_path()) {
                continue;
            }
            let Some(repo_root) = linked_repo_root(&path) else {
                continue;
            };
            let bytes = directory_size(&path);
            plan.push((path, repo_root, bytes));
        }
        Ok(plan)
    }

    /// Reclaims worktrees older than `stale_worktree_ttl_mins` that no live session owns.
    ///
    /// Only directory entries directly under `worktrees_root` whose names start with `sess_` and
    /// that are registered linked git worktrees are considered, so unrelated directories are safe.
    pub fn gc_stale(
        &self,
        layout: &StorageLayout,
        now: DateTime<Utc>,
        live_sessions: &BTreeSet<String>,
    ) -> Result<GcReport, BrokerError> {
        let mut report = GcReport::default();
        for (path, repo_root, bytes) in self.plan_stale(layout, now, live_sessions)? {
            match self.remove_path(&repo_root, &path) {
                Ok(()) => {
                    report.removed_files += 1;
                    report.reclaimed_bytes += bytes;
                    report.removed_paths.push(path);
                }
                Err(err) => {
                    tracing::warn!(
                        worktree = %path.display(),
                        error = %err,
                        "failed to reclaim stale worktree"
                    );
                }
            }
        }

        report.removed_paths.sort();
        Ok(report)
    }
}

/// Returns the `HEAD` commit of `repo_root`, or `None` when it is not a git work tree.
pub fn head_sha(repo_root: &Path) -> Result<Option<String>, BrokerError> {
    match git_output(Command::new("git").arg("-C").arg(repo_root).args([
        "rev-parse",
        "--verify",
        "HEAD",
    ])) {
        Ok(Some(sha)) => Ok(Some(sha)),
        // A plain directory or a repository without commits has no usable HEAD yet; cache keys fall
        // back to the filesystem mtime in both cases.
        Ok(None) | Err(_) => Ok(None),
    }
}

/// Returns the `HEAD` of `worktree_path` when it moved away from `base_commit`.
///
/// `completedCommit` only reports work the session actually committed: an unchanged `HEAD` (or a
/// session that never ran in a worktree) yields `None`, and WorkBee never commits on its own.
pub fn completed_commit(worktree_path: &Path, base_commit: Option<&str>) -> Option<String> {
    if !worktree_path.is_dir() {
        return None;
    }
    let head = head_sha(worktree_path).ok().flatten()?;
    if base_commit.is_some_and(|base| base == head) {
        return None;
    }
    Some(head)
}

/// Returns the canonical repository root for `path` when it lives inside a git work tree.
pub fn git_toplevel(path: &Path) -> Result<Option<PathBuf>, BrokerError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|source| BrokerError::io(path, source))?;
    if !output.status.success() {
        return Ok(None);
    }
    let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if raw.is_empty() {
        return Ok(None);
    }
    let root = PathBuf::from(raw);
    root.canonicalize()
        .map(Some)
        .map_err(|source| BrokerError::io(root, source))
}

fn run_git<I, S>(repo: &Path, args: I) -> Result<String, BrokerError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|source| BrokerError::io(repo, source))?;
    if !output.status.success() {
        return Err(BrokerError::Worktree(format!(
            "git command failed in {}: {}",
            repo.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn git_output(command: &mut Command) -> Result<Option<String>, BrokerError> {
    let output = command
        .output()
        .map_err(|source| BrokerError::io("git", source))?;
    if !output.status.success() {
        return Err(BrokerError::Worktree(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok((!text.is_empty()).then_some(text))
}

/// Git repository state inspected for a session's `cwd`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitCheckoutState {
    /// `cwd` is not inside any git work tree.
    NotAGitRepo,
    /// `cwd` lies inside a git work tree (either primary checkout or linked worktree).
    GitRepo {
        /// Owning primary repository root.
        repo_root: PathBuf,
        /// Top-level directory of this work tree.
        toplevel: PathBuf,
        /// `true` when `.git` is a file pointing at `<repo>/.git/worktrees/<name>`.
        is_linked_worktree: bool,
        /// Attached branch name, or `None` on detached `HEAD`.
        branch: Option<String>,
        /// Whether the repository has at least one commit (`HEAD` resolves).
        has_commits: bool,
    },
}

/// Inspects `cwd` to determine whether it is a plain directory, a primary git checkout, or a
/// linked git worktree, along with its attached branch (if any).
pub fn inspect_git_checkout(cwd: &Path) -> Result<GitCheckoutState, BrokerError> {
    let Some(toplevel) = git_toplevel(cwd)? else {
        return Ok(GitCheckoutState::NotAGitRepo);
    };
    let is_linked_worktree =
        std::fs::symlink_metadata(toplevel.join(".git")).is_ok_and(|metadata| metadata.is_file());
    let repo_root = if is_linked_worktree {
        linked_repo_root(&toplevel).unwrap_or_else(|| toplevel.clone())
    } else {
        toplevel.clone()
    };
    let branch = attached_branch(&toplevel)?;
    let has_commits = head_sha(&toplevel)?.is_some();
    Ok(GitCheckoutState::GitRepo {
        repo_root,
        toplevel,
        is_linked_worktree,
        branch,
        has_commits,
    })
}

/// An externally created linked git worktree a session may reuse in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedWorktree {
    /// Repository root that owns the worktree.
    pub repo_root: PathBuf,
    /// Worktree root (`git rev-parse --show-toplevel` of the inspected cwd).
    pub path: PathBuf,
    /// Branch currently checked out (the worktree has an attached `HEAD`).
    pub branch: String,
}

/// Detects an external linked git worktree at `cwd` with an attached, non-protected branch.
///
/// A linked worktree has a `.git` *file* (`gitdir: <repo>/.git/worktrees/<name>`), while the main
/// checkout has a `.git` directory, so a primary checkout is never reused in place. A detached
/// `HEAD`, or one on `main`/`master`/`HEAD`, is refused as well: the session would share the
/// caller's branch instead of working on its own.
pub fn external_linked_worktree(cwd: &Path) -> Result<Option<LinkedWorktree>, BrokerError> {
    let Some(toplevel) = git_toplevel(cwd)? else {
        return Ok(None);
    };
    match std::fs::symlink_metadata(toplevel.join(".git")) {
        Ok(metadata) if metadata.is_file() => {}
        _ => return Ok(None),
    }
    let Some(repo_root) = linked_repo_root(&toplevel) else {
        return Ok(None);
    };
    let Some(branch) = attached_branch(&toplevel)? else {
        return Ok(None);
    };
    if workbee_core::is_protected_branch(&branch) {
        return Ok(None);
    }
    Ok(Some(LinkedWorktree {
        repo_root,
        path: toplevel,
        branch,
    }))
}

/// Returns the branch `dir` has checked out, or `None` on a detached `HEAD`.
fn attached_branch(dir: &Path) -> Result<Option<String>, BrokerError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
        .output()
        .map_err(|source| BrokerError::io(dir, source))?;
    if !output.status.success() {
        return Ok(None);
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok((!branch.is_empty()).then_some(branch))
}

/// Returns the repository root that owns the linked worktree at `path`.
///
/// A linked worktree contains a `.git` file with `gitdir: <repo>/.git/worktrees/<name>`, so the
/// repository root can be recovered without trusting any user-supplied path.
pub fn linked_repo_root(path: &Path) -> Option<PathBuf> {
    let dot_git = path.join(".git");
    let metadata = std::fs::symlink_metadata(&dot_git).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let contents = std::fs::read_to_string(&dot_git).ok()?;
    let gitdir = contents.strip_prefix("gitdir:")?.trim();
    let gitdir = PathBuf::from(gitdir);
    let gitdir = if gitdir.is_absolute() {
        gitdir
    } else {
        path.join(gitdir)
    };
    let gitdir = gitdir.canonicalize().ok()?;

    // Expect `<repo>/.git/worktrees/<name>`; walk up three levels and confirm the layout.
    let worktrees_dir = gitdir.parent()?;
    if worktrees_dir.file_name()? != "worktrees" {
        return None;
    }
    let dot_git_dir = worktrees_dir.parent()?;
    if dot_git_dir.file_name()? != ".git" {
        return None;
    }
    let repo_root = dot_git_dir.parent()?;
    Some(repo_root.to_path_buf())
}

fn directory_size(path: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                stack.push(entry.path());
            } else {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::tempdir;

    fn init_repo(dir: &Path) {
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "--quiet", "-b", "main"]);
        run(&["config", "user.email", "test@example.invalid"]);
        run(&["config", "user.name", "WorkBee Test"]);
        std::fs::write(dir.join("README.md"), "hello\n").expect("write readme");
        run(&["add", "."]);
        run(&["commit", "--quiet", "-m", "initial"]);
    }

    fn manager(tmp: &Path) -> (WorktreeManager, StorageLayout) {
        let data = tmp.join("data");
        let layout = StorageLayout::resolve_with_checker(
            data.clone(),
            workbee_core::MissingDataDirPolicy::Fail,
            workbee_core::RetentionConfig::default(),
            &workbee_core::SystemMountChecker,
            tmp,
        )
        .expect("layout");
        layout.ensure_dirs().expect("ensure dirs");
        (WorktreeManager::new(&layout, true), layout)
    }

    #[test]
    fn create_and_remove_roundtrip_leaves_no_admin_entry() {
        let tmp = tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);

        let (manager, _layout) = manager(tmp.path());
        let worktree = manager
            .create(&repo, "sess_01JTESTA", "workbee/test-a")
            .expect("create worktree");

        assert!(worktree.path.is_dir());
        assert_eq!(
            worktree.path.parent(),
            Some(manager.worktrees_root()),
            "worktree must live under <data_dir>/worktrees"
        );
        assert!(worktree.env.contains_key("CARGO_TARGET_DIR"));
        assert_eq!(
            worktree.env.get("CARGO_TARGET_DIR").map(String::as_str),
            Some(manager.cargo_target_dir().to_string_lossy().as_ref())
        );
        assert_eq!(
            worktree.base_commit,
            head_sha(&repo).expect("repo head"),
            "the worktree base is the repository HEAD at creation time"
        );
        assert!(worktree.base_commit.is_some());
        assert!(manager.cargo_target_dir().is_dir(), "cache dir is prepared");
        assert_eq!(
            linked_repo_root(&worktree.path).as_deref(),
            Some(repo.canonicalize().expect("canonical repo").as_path())
        );

        manager.remove(&worktree).expect("remove worktree");
        assert!(!worktree.path.exists(), "worktree directory must be gone");
        let list = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .expect("list worktrees");
        let listed = String::from_utf8_lossy(&list.stdout);
        assert!(
            !listed.contains("sess_01JTESTA"),
            "prune must drop the admin entry: {listed}"
        );
    }

    #[test]
    fn external_linked_worktree_requires_a_linked_non_protected_attached_branch() {
        let tmp = tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);
        let run = |dir: &Path, args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };

        // The primary checkout has a `.git` directory: never reused in place.
        assert_eq!(
            external_linked_worktree(&repo).expect("detect primary"),
            None
        );

        // Free `main` from the primary checkout so a linked worktree can hold it.
        run(&repo, &["checkout", "--quiet", "--detach"]);
        let on_main = tmp.path().join("on-main");
        run(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                &on_main.to_string_lossy(),
                "main",
            ],
        );
        assert_eq!(
            external_linked_worktree(&on_main).expect("detect main"),
            None,
            "a linked worktree parked on main must not be reused"
        );

        // The same linked worktree on a feature branch is reusable, from a subdirectory too.
        run(&on_main, &["checkout", "--quiet", "-b", "feat/external"]);
        std::fs::create_dir_all(on_main.join("pkg")).expect("mkdir pkg");
        let detected = external_linked_worktree(&on_main.join("pkg"))
            .expect("detect linked")
            .expect("linked feature worktree");
        assert_eq!(detected.branch, "feat/external");
        assert_eq!(
            detected.path,
            on_main.canonicalize().expect("canonical linked")
        );
        assert_eq!(
            detected.repo_root,
            repo.canonicalize().expect("canonical repo")
        );

        // A detached linked worktree has no branch to bind to.
        let detached = tmp.path().join("detached");
        run(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                &detached.to_string_lossy(),
            ],
        );
        assert_eq!(
            external_linked_worktree(&detached).expect("detect detached"),
            None
        );
    }

    #[test]
    fn shared_build_cache_env_is_disabled_when_configured_off() {
        let tmp = tempdir().expect("tmp");
        let (_, layout) = manager(tmp.path());
        let manager = WorktreeManager::new(&layout, false);
        assert!(manager.build_cache_env().is_empty());
    }

    #[test]
    fn gc_reclaims_only_stale_registered_session_worktrees() {
        let tmp = tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);

        let (manager, layout) = manager(tmp.path());
        let worktree = manager
            .create(&repo, "sess_01JSTALE", "workbee/stale")
            .expect("create worktree");

        // Unrelated directory under worktrees/ must never be removed.
        let unrelated = manager.worktrees_root().join("sess_not_a_worktree");
        std::fs::create_dir_all(&unrelated).expect("mkdir unrelated");
        std::fs::write(unrelated.join("keep.txt"), b"keep").expect("write keep");

        let old = (Utc::now() - chrono::Duration::hours(3)).format("%Y%m%d%H%M.%S");
        let touched = Command::new("touch")
            .arg("-t")
            .arg(old.to_string())
            .arg(&worktree.path)
            .status()
            .expect("touch worktree dir");
        assert!(touched.success(), "touch -t failed");

        let live = BTreeSet::from(["sess_live".to_string()]);
        let report = manager
            .gc_stale(&layout, Utc::now(), &live)
            .expect("gc stale");

        assert_eq!(report.removed_paths, vec![worktree.path.clone()]);
        assert!(!worktree.path.exists());
        assert!(unrelated.is_dir(), "unrelated directories must survive");
        assert!(unrelated.join("keep.txt").is_file());
        assert!(report.reclaimed_bytes > 0);
    }

    #[test]
    fn gc_applies_the_kept_ttl_to_worktrees_with_a_keep_marker() {
        let tmp = tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);
        let (manager, default_layout) = manager(tmp.path());
        let layout_with = |kept_worktree_ttl_mins| {
            StorageLayout::resolve_with_checker(
                default_layout.data_dir().to_path_buf(),
                workbee_core::MissingDataDirPolicy::Fail,
                workbee_core::RetentionConfig {
                    kept_worktree_ttl_mins,
                    ..workbee_core::RetentionConfig::default()
                },
                &workbee_core::SystemMountChecker,
                tmp.path(),
            )
            .expect("layout")
        };
        let age = |path: &Path, hours: i64| {
            let stamp = (Utc::now() - chrono::Duration::hours(hours)).format("%Y%m%d%H%M.%S");
            let touched = Command::new("touch")
                .arg("-t")
                .arg(stamp.to_string())
                .arg(path)
                .status()
                .expect("touch");
            assert!(touched.success(), "touch -t failed");
        };
        let live = BTreeSet::new();

        let kept = manager
            .create(&repo, "sess_01JKEPT", "workbee/kept")
            .expect("create kept");
        manager.mark_kept(&kept.path).expect("mark kept");
        let marker = workbee_core::worktree_keep_marker(&kept.path);
        assert!(marker.is_file());
        assert!(
            run_git(&kept.path, ["status", "--porcelain"])
                .expect("status")
                .is_empty(),
            "the marker lives outside the work tree"
        );

        // Past the 60-minute stale TTL but inside the default 24-hour kept TTL.
        age(&kept.path, 3);
        let report = manager
            .gc_stale(&layout_with(1440), Utc::now(), &live)
            .expect("gc");
        assert!(report.removed_paths.is_empty());
        assert!(kept.path.is_dir(), "kept worktree outlives the stale TTL");

        // `0` never collects a kept worktree, however old.
        age(&kept.path, 24 * 30);
        let report = manager
            .gc_stale(&layout_with(0), Utc::now(), &live)
            .expect("gc");
        assert!(report.removed_paths.is_empty());
        assert!(kept.path.is_dir());

        // Past the kept TTL it is reclaimed together with its marker.
        let report = manager
            .gc_stale(&layout_with(1440), Utc::now(), &live)
            .expect("gc");
        assert_eq!(report.removed_paths, vec![kept.path.clone()]);
        assert!(!kept.path.exists());
        assert!(!marker.exists(), "removal deletes the keep marker");
    }

    #[test]
    fn pristine_means_unmoved_head_and_clean_status() {
        let tmp = tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);
        let (manager, _layout) = manager(tmp.path());
        let wt = manager
            .create(&repo, "sess_01JPRISTINE", "workbee/pristine")
            .expect("create");
        let base = wt.base_commit.as_deref();

        assert!(WorktreeManager::is_pristine(&wt.path, base));
        assert!(!WorktreeManager::is_pristine(&wt.path, None));
        std::fs::write(wt.path.join("new.txt"), "x").expect("write");
        assert!(!WorktreeManager::is_pristine(&wt.path, base));
        run_git(&wt.path, ["add", "."]).expect("add");
        run_git(&wt.path, ["commit", "--quiet", "-m", "work"]).expect("commit");
        assert!(
            !WorktreeManager::is_pristine(&wt.path, base),
            "a committed change is not pristine even with a clean status"
        );
    }

    #[test]
    fn gc_skips_worktrees_of_live_sessions() {
        let tmp = tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);

        let (manager, layout) = manager(tmp.path());
        let worktree = manager
            .create(&repo, "sess_01JLIVE", "workbee/live")
            .expect("create worktree");
        let old = (Utc::now() - chrono::Duration::hours(3)).format("%Y%m%d%H%M.%S");
        let touched = Command::new("touch")
            .arg("-t")
            .arg(old.to_string())
            .arg(&worktree.path)
            .status()
            .expect("touch worktree dir");
        assert!(touched.success(), "touch -t failed");

        let live = BTreeSet::from(["sess_01JLIVE".to_string()]);
        let report = manager
            .gc_stale(&layout, Utc::now(), &live)
            .expect("gc stale");
        assert!(report.removed_paths.is_empty());
        assert!(worktree.path.is_dir(), "live session worktree must survive");
    }

    #[test]
    fn create_rejects_non_session_ids_and_missing_repos() {
        let tmp = tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);
        let (manager, _layout) = manager(tmp.path());

        let err = manager
            .create(&repo, "not-a-session", "workbee/x")
            .expect_err("bad session id");
        assert!(matches!(err, BrokerError::InvalidRequest(_)));

        let plain = tmp.path().join("plain");
        std::fs::create_dir_all(&plain).expect("mkdir plain");
        let err = manager
            .create(&plain, "sess_01JPLAIN", "workbee/plain")
            .expect_err("non-repo must fail");
        assert!(matches!(err, BrokerError::Worktree(_)));
    }

    #[test]
    fn create_handles_newly_initialized_repo_with_unborn_head() {
        let tmp = tempdir().expect("tmp");
        let repo = tmp.path().join("empty-repo");
        std::fs::create_dir_all(&repo).expect("mkdir empty-repo");
        let status = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["init", "--quiet", "-b", "main"])
            .status()
            .expect("git init");
        assert!(status.success());

        let (manager, _layout) = manager(tmp.path());
        let worktree = manager
            .create(&repo, "sess_01JUNBORN", "feat/first")
            .expect("unborn HEAD repo must still create an orphan worktree");
        assert!(worktree.path.is_dir());
        assert_eq!(worktree.base_commit, None);
        assert_eq!(worktree.branch, "feat/first");

        manager.remove(&worktree).expect("remove orphan worktree");
        assert!(!worktree.path.exists());
    }

    #[test]
    fn duplicate_creation_is_rejected() {
        let tmp = tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);
        let (manager, _layout) = manager(tmp.path());

        manager
            .create(&repo, "sess_01JDUP", "workbee/dup-1")
            .expect("first worktree");
        let err = manager
            .create(&repo, "sess_01JDUP", "workbee/dup-2")
            .expect_err("duplicate must fail");
        assert!(matches!(err, BrokerError::Worktree(_)));
    }

    #[test]
    fn completed_commit_reports_only_a_moved_head() {
        let tmp = tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);

        let (manager, _layout) = manager(tmp.path());
        let worktree = manager
            .create(&repo, "sess_01JCOMMIT", "workbee/commit")
            .expect("create worktree");
        let base = worktree.base_commit.clone().expect("base commit");

        assert_eq!(
            completed_commit(&worktree.path, Some(&base)),
            None,
            "an untouched worktree has no completed commit"
        );

        std::fs::write(worktree.path.join("change.txt"), "work\n").expect("write change");
        assert_eq!(
            completed_commit(&worktree.path, Some(&base)),
            None,
            "uncommitted changes are not reported as a completed commit"
        );

        for args in [
            ["add", "."].as_slice(),
            ["commit", "--quiet", "-m", "work"].as_slice(),
        ] {
            let status = Command::new("git")
                .arg("-C")
                .arg(&worktree.path)
                .args(args)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        }

        let moved = completed_commit(&worktree.path, Some(&base)).expect("moved head");
        assert_ne!(moved, base);
        assert_eq!(
            Some(&moved),
            head_sha(&worktree.path).expect("worktree head").as_ref()
        );
        assert_eq!(
            completed_commit(tmp.path(), Some(&base)),
            None,
            "a non-git path never reports a completed commit"
        );
    }
}
