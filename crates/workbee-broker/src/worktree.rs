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

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Utc};

use workbee_core::{GcReport, StorageLayout};

use crate::error::BrokerError;

pub mod delivery;

/// Subdirectory of `data_dir` holding shared build caches.
pub const BUILD_CACHE_DIR_NAME: &str = "build-caches";

/// Subdirectory of the shared build cache used as a writable `CARGO_HOME` inside the sandbox.
pub const CARGO_HOME_DIR_NAME: &str = "cargo-home";

/// Registry subtrees copied from the host cargo home when seeding the shared cargo home:
/// `.crate` archives and the index cache, which is everything `cargo --offline` needs.
const CARGO_REGISTRY_SUBDIRS: [&str; 2] = ["cache", "index"];

/// Prefix required for every session worktree directory name.
pub const SESSION_DIR_PREFIX: &str = "sess_";

/// Maximum depth below the checkout root scanned for dependency trees during pre-warming.
pub const DEP_PREWARM_MAX_DEPTH: usize = 3;

/// Maximum number of dependency trees cloned into one worktree during pre-warming.
pub const DEP_PREWARM_MAX_TREES: usize = 32;

/// Relative paths of dependency trees pre-warmed at the checkout root.
pub const DEP_PREWARM_ROOT_TREES: [&str; 2] = ["node_modules", ".venv"];

/// Directory names that are never descended into while scanning for dependency trees.
const DEP_PREWARM_SKIP_DIRS: [&str; 6] =
    [".git", "target", "node_modules", ".venv", ".next", "dist"];

/// Lockfile names whose modification marks pre-warmed dependencies as stale.
pub const DEP_LOCKFILE_NAMES: [&str; 9] = [
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lockb",
    "bun.lock",
    "uv.lock",
    "poetry.lock",
    "requirements.txt",
    "requirements-dev.txt",
];

/// Outcome of cloning one dependency tree into a new worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DepPrewarmOutcome {
    /// The tree was cloned copy-on-write from the source checkout.
    Cloned,
    /// The tree was copied byte for byte because `dep_prewarm_fallback = "copy"`.
    Copied,
    /// The tree was skipped because copy-on-write cloning is unavailable and the fallback is
    /// `skip`; `reason` says why cloning was unavailable.
    Skipped { reason: String },
    /// Cloning failed; the partial tree was removed and `reason` says why.
    Failed { reason: String },
}

/// One dependency tree considered for pre-warming, relative to the checkout root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepPrewarmEntry {
    /// Path relative to the checkout root, e.g. `packages/web/node_modules` or `.venv`.
    pub rel_path: PathBuf,
    /// What happened to this tree.
    pub outcome: DepPrewarmOutcome,
}

/// Result of pre-warming one worktree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DepPrewarmReport {
    /// Every candidate tree and its outcome, sorted by relative path.
    pub entries: Vec<DepPrewarmEntry>,
}

impl DepPrewarmReport {
    /// `true` when no tree could be cloned or copied (every candidate was skipped or failed).
    pub fn all_unavailable(&self) -> bool {
        !self.entries.is_empty()
            && self.entries.iter().all(|entry| {
                matches!(
                    entry.outcome,
                    DepPrewarmOutcome::Skipped { .. } | DepPrewarmOutcome::Failed { .. }
                )
            })
    }

    /// One-line notice naming every tree the session cannot rely on, for hand-off reports.
    pub fn unavailable_notice(&self) -> Option<String> {
        let missing: Vec<String> = self
            .entries
            .iter()
            .filter(|entry| {
                matches!(
                    entry.outcome,
                    DepPrewarmOutcome::Skipped { .. } | DepPrewarmOutcome::Failed { .. }
                )
            })
            .map(|entry| entry.rel_path.to_string_lossy().into_owned())
            .collect();
        (!missing.is_empty()).then(|| {
            format!(
                "dependencies for {} were not pre-warmed (no copy-on-write clone available); run the package manager install step outside the sandbox before running tests",
                missing.join(", ")
            )
        })
    }
}

/// Lockfile state recorded at worktree creation, used to flag stale dependencies at hand-off.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DepLockfileSnapshot {
    /// Lockfiles present at creation: relative path to `(len, modified nanos since epoch)`.
    pub present: BTreeMap<PathBuf, (u64, i128)>,
}

impl DepLockfileSnapshot {
    /// Captures the current state of the well-known lockfiles under `root`.
    pub fn capture(root: &Path) -> Self {
        let mut present = BTreeMap::new();
        for rel in find_lockfiles(root) {
            if let Ok(metadata) = std::fs::metadata(root.join(&rel))
                && metadata.is_file()
            {
                present.insert(rel, (metadata.len(), modified_nanos(&metadata)));
            }
        }
        Self { present }
    }

    /// Relative paths of lockfiles added, removed, or resized/modified since this snapshot.
    pub fn changed_since(&self, root: &Path) -> Vec<PathBuf> {
        let now = Self::capture(root);
        let mut changed: Vec<PathBuf> = self
            .present
            .keys()
            .chain(now.present.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|rel| self.present.get(*rel) != now.present.get(*rel))
            .cloned()
            .collect();
        changed.sort();
        changed
    }

    /// Hand-off note for lockfiles changed since this snapshot, or `None` when unchanged.
    pub fn stale_notice(&self, root: &Path) -> Option<String> {
        let changed = self.changed_since(root);
        (!changed.is_empty()).then(|| {
            format!(
                "dependencies need reinstalling: lockfiles changed since the worktree was created ({})",
                changed.iter().map(|rel| rel.to_string_lossy()).collect::<Vec<_>>().join(", ")
            )
        })
    }
}

fn modified_nanos(metadata: &std::fs::Metadata) -> i128 {
    match metadata.modified() {
        Ok(modified) => match modified.duration_since(std::time::UNIX_EPOCH) {
            Ok(dur) => dur.as_nanos() as i128,
            Err(err) => -(err.duration().as_nanos() as i128),
        },
        Err(_) => 0,
    }
}

fn is_lockfile_name(name: &str) -> bool {
    DEP_LOCKFILE_NAMES.contains(&name)
        || (name.starts_with("requirements") && name.ends_with(".txt"))
}

fn find_lockfiles(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() && !file_type.is_symlink() {
                if depth < DEP_PREWARM_MAX_DEPTH && !DEP_PREWARM_SKIP_DIRS.contains(&name.as_str())
                {
                    stack.push((path, depth + 1));
                }
            } else if file_type.is_file()
                && is_lockfile_name(&name)
                && let Ok(rel) = path.strip_prefix(root)
            {
                found.push(rel.to_path_buf());
            }
        }
    }
    found.sort();
    found
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
}

/// Returns the host cargo home (`CARGO_HOME`, else `$HOME/.cargo`) whose registry the shared
/// cargo home is seeded from.
fn host_cargo_home() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("CARGO_HOME").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(explicit));
    }
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(|home| PathBuf::from(home).join(".cargo"))
}

/// Returns `true` when `repo_root` looks like a Cargo project, i.e. when a shared cargo home
/// would ever be read.
fn is_cargo_project(repo_root: &Path) -> bool {
    repo_root.join("Cargo.toml").is_file() || repo_root.join("Cargo.lock").is_file()
}

/// Finds dependency trees under `repo_root` worth pre-warming into a new worktree.
///
/// The checkout root plus subdirectories up to [`DEP_PREWARM_MAX_DEPTH`] are scanned; candidate
/// names are `node_modules` and `.venv`. Symlinked trees are never candidates: a shared symlink
/// would let work inside one worktree mutate the source checkout and sibling worktrees.
pub fn find_dep_trees(repo_root: &Path) -> Vec<PathBuf> {
    let mut found: BTreeSet<PathBuf> = BTreeSet::new();
    for name in DEP_PREWARM_ROOT_TREES {
        let candidate = repo_root.join(name);
        if is_real_dir(&candidate) {
            found.insert(PathBuf::from(name));
        }
    }
    let mut stack: Vec<(PathBuf, usize)> = vec![(repo_root.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        if depth >= DEP_PREWARM_MAX_DEPTH {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if DEP_PREWARM_SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() || file_type.is_symlink() {
                continue;
            }
            let sub = entry.path();
            // Skip nested git repositories, submodules, and linked worktrees placed inside the
            // primary checkout (for example `/repo/.worktrees/feat`) so their own dependency trees
            // are never cloned back into another worktree as nested copies.
            if sub.join(".git").symlink_metadata().is_ok() {
                continue;
            }
            for tree in DEP_PREWARM_ROOT_TREES {
                let candidate = sub.join(tree);
                if is_real_dir(&candidate)
                    && let Ok(rel) = candidate.strip_prefix(repo_root)
                {
                    found.insert(rel.to_path_buf());
                }
            }
            stack.push((sub, depth + 1));
        }
    }
    let mut trees: Vec<PathBuf> = found.into_iter().collect();
    trees.truncate(DEP_PREWARM_MAX_TREES);
    trees
}

/// Clone strategy reported for one tree: copy-on-write clone or unavailable.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CowClone {
    Cloned,
    Unavailable(String),
}

fn cow_clone_tree(src: &Path, dst: &Path) -> CowClone {
    #[cfg(target_os = "macos")]
    let cloned = Command::new("cp")
        .args(["-c", "-R", "-P"])
        .arg(src)
        .arg(dst)
        .status();
    #[cfg(target_os = "linux")]
    let cloned = Command::new("cp")
        .args(["--reflink=always", "-R", "-P", "-a"])
        .arg(src)
        .arg(dst)
        .status();
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let cloned: Result<std::process::ExitStatus, std::io::Error> = Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "unsupported platform",
    ));
    match cloned {
        Ok(status) if status.success() => CowClone::Cloned,
        Ok(status) => CowClone::Unavailable(format!("cp exited with {status}")),
        Err(err) => CowClone::Unavailable(format!("could not run cp: {err}")),
    }
}

fn plain_copy_tree(src: &Path, dst: &Path) -> Result<(), String> {
    let status = Command::new("cp")
        .args(["-R", "-P", "-a"])
        .arg(src)
        .arg(dst)
        .status()
        .map_err(|err| format!("could not run cp: {err}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("cp exited with {status}"))
    }
}

static PREWARM_STAGING_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PREWARM_WORKTREE_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();

fn prewarm_worktree_lock(worktree_path: &Path) -> Arc<Mutex<()>> {
    let key = worktree_path
        .canonicalize()
        .unwrap_or_else(|_| worktree_path.to_path_buf());
    let registry = PREWARM_WORKTREE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut locks = registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    locks
        .entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn staging_dep_path(dst: &Path) -> PathBuf {
    let base = dst
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    let seq = PREWARM_STAGING_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    dst.with_file_name(format!(
        ".{base}.workbee-prewarm-{}-{seq}",
        std::process::id()
    ))
}

/// Overridable clone seam for tests: `force_unavailable` forces every tree through the configured
/// fallback, as if copy-on-write cloning were unavailable on this filesystem pair.
///
/// Always populates a unique sibling staging path first and atomically renames it into `dst`, so
/// failed attempts only clean up their own staging directory and never delete a pre-existing `dst`.
fn clone_dep_tree_with(
    src: &Path,
    dst: &Path,
    fallback: workbee_core::DepPrewarmFallback,
    force_unavailable: bool,
) -> Option<DepPrewarmOutcome> {
    if let Some(parent) = dst.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let staging = staging_dep_path(dst);
    let _ = std::fs::remove_dir_all(&staging);

    let cloned = if force_unavailable {
        CowClone::Unavailable("forced unavailable (test seam)".to_string())
    } else {
        cow_clone_tree(src, &staging)
    };
    let staged_outcome = match cloned {
        CowClone::Cloned => DepPrewarmOutcome::Cloned,
        CowClone::Unavailable(reason) => {
            let _ = std::fs::remove_dir_all(&staging);
            match fallback {
                workbee_core::DepPrewarmFallback::Skip => {
                    return Some(DepPrewarmOutcome::Skipped { reason });
                }
                workbee_core::DepPrewarmFallback::Copy => match plain_copy_tree(src, &staging) {
                    Ok(()) => DepPrewarmOutcome::Copied,
                    Err(reason) => {
                        let _ = std::fs::remove_dir_all(&staging);
                        return Some(DepPrewarmOutcome::Failed { reason });
                    }
                },
            }
        }
    };

    if dst.symlink_metadata().is_ok() {
        let _ = std::fs::remove_dir_all(&staging);
        return None;
    }

    match std::fs::rename(&staging, dst) {
        Ok(()) => Some(staged_outcome),
        Err(err) => {
            let _ = std::fs::remove_dir_all(&staging);
            if dst.symlink_metadata().is_ok() {
                None
            } else {
                Some(DepPrewarmOutcome::Failed {
                    reason: format!("could not move pre-warmed tree into place: {err}"),
                })
            }
        }
    }
}

/// Pre-warms dependency trees from `repo_root` (the source checkout) into `worktree_path`.
///
/// Trees are independent copies, never symlinks: edits inside the worktree cannot leak back into
/// the source checkout or sibling worktrees. Failures are reported per tree instead of failing
/// worktree creation, because a checkout without installed dependencies must stay usable.
pub fn prewarm_dep_trees(
    repo_root: &Path,
    worktree_path: &Path,
    fallback: workbee_core::DepPrewarmFallback,
) -> DepPrewarmReport {
    prewarm_dep_trees_with(repo_root, worktree_path, fallback, false)
}

fn prewarm_dep_trees_with(
    repo_root: &Path,
    worktree_path: &Path,
    fallback: workbee_core::DepPrewarmFallback,
    force_unavailable: bool,
) -> DepPrewarmReport {
    let lock = prewarm_worktree_lock(worktree_path);
    let _guard = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut report = DepPrewarmReport::default();
    for rel in find_dep_trees(repo_root) {
        let src = repo_root.join(&rel);
        if !is_real_dir(&src) {
            continue;
        }
        let dst = worktree_path.join(&rel);
        if dst.symlink_metadata().is_ok() {
            continue;
        }
        if let Some(outcome) = clone_dep_tree_with(&src, &dst, fallback, force_unavailable) {
            report.entries.push(DepPrewarmEntry {
                rel_path: rel,
                outcome,
            });
        }
    }
    report.entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    report
}

/// Returns the path of the pre-warm sidecar recorded alongside `worktree_path`.
pub fn dep_prewarm_marker(worktree_path: &Path) -> PathBuf {
    let mut name = worktree_path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_default();
    name.push(".dep-prewarm.json");
    worktree_path.with_file_name(name)
}

/// Pre-warm state read back from `<sessionId>.dep-prewarm.json` at hand-off time.
///
/// The sidecar is written when the worktree is created ([`WorktreeManager::record_prewarm`]) and
/// is the only record of what was pre-warmed and which lockfiles existed, so it is read before
/// the worktree is removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DepPrewarmMarker {
    /// Per-tree pre-warm outcomes recorded at creation.
    pub report: DepPrewarmReport,
    /// Lockfile state recorded at creation.
    pub snapshot: DepLockfileSnapshot,
}

impl DepPrewarmMarker {
    /// Reads the sidecar recorded for the worktree at `worktree_path`.
    ///
    /// Returns `None` when no sidecar exists or it cannot be parsed; unknown or missing fields
    /// are tolerated so a sidecar written by an older build still yields its trees.
    pub fn read(worktree_path: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(dep_prewarm_marker(worktree_path)).ok()?;
        let payload: serde_json::Value = serde_json::from_str(&text).ok()?;

        let mut report = DepPrewarmReport::default();
        for entry in payload
            .get("trees")
            .and_then(|trees| trees.as_array())
            .into_iter()
            .flatten()
        {
            let Some(rel_path) = entry.get("path").and_then(|path| path.as_str()) else {
                continue;
            };
            let reason = entry
                .get("reason")
                .and_then(|reason| reason.as_str())
                .map(str::to_string);
            let outcome = match entry.get("outcome").and_then(|outcome| outcome.as_str()) {
                Some("cloned") => DepPrewarmOutcome::Cloned,
                Some("copied") => DepPrewarmOutcome::Copied,
                Some("skipped") => DepPrewarmOutcome::Skipped {
                    reason: reason.unwrap_or_default(),
                },
                Some("failed") => DepPrewarmOutcome::Failed {
                    reason: reason.unwrap_or_default(),
                },
                _ => continue,
            };
            report.entries.push(DepPrewarmEntry {
                rel_path: PathBuf::from(rel_path),
                outcome,
            });
        }
        report.entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

        let mut snapshot = DepLockfileSnapshot::default();
        for entry in payload
            .get("lockfiles")
            .and_then(|lockfiles| lockfiles.as_array())
            .into_iter()
            .flatten()
        {
            let (Some(rel_path), Some(len)) = (
                entry.get("path").and_then(|path| path.as_str()),
                entry.get("len").and_then(|len| len.as_u64()),
            ) else {
                continue;
            };
            let modified_nanos = entry
                .get("modifiedNanos")
                .and_then(|nanos| nanos.as_str())
                .and_then(|nanos| nanos.parse::<i128>().ok())
                .unwrap_or(0);
            snapshot
                .present
                .insert(PathBuf::from(rel_path), (len, modified_nanos));
        }

        Some(Self { report, snapshot })
    }

    /// Hand-off notes for the session: trees that were not pre-warmed, then lockfiles that
    /// changed since creation.
    pub fn notes(&self, worktree_path: &Path) -> Vec<String> {
        let mut notes = Vec::new();
        if let Some(notice) = self.report.unavailable_notice() {
            notes.push(notice);
        }
        if let Some(note) = self.snapshot.stale_notice(worktree_path) {
            notes.push(note);
        }
        notes
    }
}

/// Lockfiles whose content changed since worktree creation, for hand-off reporting.
///
/// Compares each recorded lockfile against the worktree copy; lockfiles present only in the
/// worktree or only at creation count as changed.
pub fn changed_lockfiles(snapshot: &DepLockfileSnapshot, worktree_path: &Path) -> Vec<PathBuf> {
    snapshot.changed_since(worktree_path)
}

/// Hand-off note when lockfiles changed since worktree creation, or `None` when unchanged.
pub fn lockfile_stale_notice(
    snapshot: &DepLockfileSnapshot,
    worktree_path: &Path,
) -> Option<String> {
    snapshot.stale_notice(worktree_path)
}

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
    prewarm_deps: bool,
    dep_prewarm_fallback: workbee_core::DepPrewarmFallback,
}

impl WorktreeManager {
    /// Builds a manager bound to `layout` and the `share_build_caches` setting.
    pub fn new(layout: &StorageLayout, share_build_caches: bool) -> Self {
        Self::with_prewarm(
            layout,
            share_build_caches,
            workbee_core::WorktreeConfig::default(),
        )
    }

    /// Builds a manager with dependency pre-warming bound to `worktree` (`[worktree]`).
    pub fn with_prewarm(
        layout: &StorageLayout,
        share_build_caches: bool,
        worktree: workbee_core::WorktreeConfig,
    ) -> Self {
        Self {
            worktrees_root: layout.worktrees_dir(),
            build_cache_root: layout.data_dir().join(BUILD_CACHE_DIR_NAME),
            share_build_caches,
            prewarm_deps: worktree.prewarm_deps,
            dep_prewarm_fallback: worktree.dep_prewarm_fallback,
        }
    }

    /// Builds a manager from explicit roots (useful for tests and alternate layouts).
    pub fn with_roots(worktrees_root: PathBuf, build_cache_root: PathBuf, share: bool) -> Self {
        let config = workbee_core::WorktreeConfig::default();
        Self {
            worktrees_root,
            build_cache_root,
            share_build_caches: share,
            prewarm_deps: config.prewarm_deps,
            dep_prewarm_fallback: config.dep_prewarm_fallback,
        }
    }

    /// Returns `true` when dependency pre-warming is enabled for new worktrees.
    pub fn prewarm_deps_enabled(&self) -> bool {
        self.prewarm_deps
    }

    /// Returns the configured fallback used when copy-on-write cloning is unavailable.
    pub fn dep_prewarm_fallback(&self) -> workbee_core::DepPrewarmFallback {
        self.dep_prewarm_fallback
    }

    /// Returns `<data_dir>/worktrees`.
    pub fn worktrees_root(&self) -> &Path {
        &self.worktrees_root
    }

    /// Returns the shared cargo target directory used by every worktree.
    pub fn cargo_target_dir(&self) -> PathBuf {
        self.build_cache_root.join("cargo-target")
    }

    /// Returns `<build cache>/cargo-home`, the cargo home shared by every worktree.
    pub fn shared_cargo_home(&self) -> PathBuf {
        self.build_cache_root.join(CARGO_HOME_DIR_NAME)
    }

    /// Seeds the shared cargo home with the host's downloaded crate cache (best effort).
    ///
    /// The sandbox keeps `~/.cargo` read-only, so a crate the host never unpacked cannot be
    /// extracted there; a writable shared cargo home holding the host's `registry/cache` and
    /// `registry/index` lets a freshly linked worktree resolve and unpack
    /// `cargo test --offline` dependencies. Returns `true` when the shared home holds a registry
    /// afterwards; the copy runs once per build cache root.
    ///
    /// A host cargo home with its own `config.toml`/`config` is never seeded: copying registries
    /// without that configuration (which may redirect registries or vendors) would make the shared
    /// home resolve differently from the host, and the sandbox can read the host cache just fine.
    pub fn seed_shared_cargo_home(&self) -> bool {
        match host_cargo_home() {
            Some(host) => self.seed_shared_cargo_home_from(&host),
            None => false,
        }
    }

    /// [`Self::seed_shared_cargo_home`] against an explicit host cargo home.
    pub fn seed_shared_cargo_home_from(&self, host_cargo_home: &Path) -> bool {
        let registry = self.shared_cargo_home().join("registry");
        if registry.is_dir() {
            return true;
        }
        if host_cargo_home.join("config.toml").is_file() || host_cargo_home.join("config").is_file()
        {
            return false;
        }
        for subdir in CARGO_REGISTRY_SUBDIRS {
            let src = host_cargo_home.join("registry").join(subdir);
            if !is_real_dir(&src) {
                continue;
            }
            let dst = registry.join(subdir);
            if dst.symlink_metadata().is_ok() {
                continue;
            }
            let _ = clone_dep_tree_with(&src, &dst, workbee_core::DepPrewarmFallback::Copy, false);
        }
        registry.is_dir()
    }

    /// Returns the environment injected into worktrees so builds share one cache.
    pub fn build_cache_env(&self) -> BTreeMap<String, String> {
        if !self.share_build_caches {
            return BTreeMap::new();
        }
        let root = self.build_cache_root.to_string_lossy().into_owned();
        let mut env = BTreeMap::from([
            (
                "CARGO_TARGET_DIR".to_string(),
                self.cargo_target_dir().to_string_lossy().into_owned(),
            ),
            ("CARGO_INCREMENTAL".to_string(), "1".to_string()),
            ("SCCACHE_DIR".to_string(), format!("{root}/sccache")),
            ("GOCACHE".to_string(), format!("{root}/go-build")),
        ]);
        // SwiftPM and Clang default their module and manifest caches to `~/Library/Caches`, which
        // the macOS Seatbelt profile denies, so `swift test` fails before it builds anything. The
        // shared build cache is writable: point them (and any XDG cache consumer) there.
        workbee_sandbox::env::apply_writable_cache_defaults(&mut env, &self.build_cache_root);
        // Cargo's home is only redirected once it holds a seeded registry: an empty `CARGO_HOME`
        // would hide every already-downloaded crate from `cargo --offline`, which is worse than
        // leaving cargo on the host cache it can still read.
        let shared_cargo_home = self.shared_cargo_home();
        if shared_cargo_home.join("registry").is_dir() {
            env.insert(
                "CARGO_HOME".to_string(),
                shared_cargo_home.to_string_lossy().into_owned(),
            );
        }
        env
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
        // Only the `git worktree add` itself runs under the per-repository lock: dependency
        // pre-warming below copies whole trees and must stay free to run in parallel.
        let base_commit = head_sha(&repo)?;
        let path_arg = path.to_string_lossy().into_owned();
        with_repo_worktree_lock(&repo, || {
            // Re-check under the lock so two racing creates of the same session cannot both
            // pass the existence check above.
            if path.exists() {
                return Err(BrokerError::Worktree(format!(
                    "worktree path {} already exists",
                    path.display()
                )));
            }
            if base_commit.is_some() {
                run_git_locked_with_retry(
                    &repo,
                    &["worktree", "add", "-b", branch, &path_arg, "HEAD"],
                )?;
            } else {
                run_git_locked_with_retry(
                    &repo,
                    &["worktree", "add", "--orphan", "-b", branch, &path_arg],
                )?;
            }
            Ok(())
        })?;

        // Only a Cargo project reads the shared cargo home, and seeding copies the host registry
        // once per build cache root, so it is skipped for every other repository.
        if self.share_build_caches && is_cargo_project(&repo) {
            self.seed_shared_cargo_home();
        }
        let env = self.build_cache_env();
        let cache_dir_keys = ["CARGO_TARGET_DIR", "SCCACHE_DIR", "GOCACHE"]
            .into_iter()
            .chain(
                workbee_sandbox::env::WRITABLE_CACHE_ENV_SUBDIRS
                    .iter()
                    .map(|(key, _)| *key),
            );
        for key in cache_dir_keys {
            if let Some(dir) = env.get(key) {
                std::fs::create_dir_all(dir).map_err(|source| BrokerError::io(dir, source))?;
            }
        }

        if self.prewarm_deps {
            let report = prewarm_dep_trees(&repo, &path, self.dep_prewarm_fallback);
            self.record_prewarm(&path, &report);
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

    /// Records the pre-warm outcome report and the lockfile snapshot for the worktree at `path`
    /// in the `<sessionId>.dep-prewarm.json` sidecar next to the worktree (best effort).
    ///
    /// The snapshot is taken from the worktree itself, so later lockfile edits inside the
    /// session are detected against the installed state.
    pub fn record_prewarm(&self, path: &Path, report: &DepPrewarmReport) {
        let snapshot = DepLockfileSnapshot::capture(path);
        let lockfiles: Vec<serde_json::Value> = snapshot
            .present
            .iter()
            .map(|(rel, (len, modified_nanos))| {
                serde_json::json!({
                    "path": rel.to_string_lossy(),
                    "len": len,
                    "modifiedNanos": modified_nanos.to_string(),
                })
            })
            .collect();
        let trees: Vec<serde_json::Value> = report
            .entries
            .iter()
            .map(|entry| {
                let (outcome, reason) = match &entry.outcome {
                    DepPrewarmOutcome::Cloned => ("cloned", None),
                    DepPrewarmOutcome::Copied => ("copied", None),
                    DepPrewarmOutcome::Skipped { reason } => ("skipped", Some(reason.clone())),
                    DepPrewarmOutcome::Failed { reason } => ("failed", Some(reason.clone())),
                };
                serde_json::json!({
                    "path": entry.rel_path.to_string_lossy(),
                    "outcome": outcome,
                    "reason": reason,
                })
            })
            .collect();
        let payload = serde_json::json!({
            "trees": trees,
            "lockfiles": lockfiles,
        });
        if let Ok(text) = serde_json::to_string(&payload) {
            let _ = std::fs::write(dep_prewarm_marker(path), text);
        }
    }

    /// Removes the pre-warm sidecar recorded for the worktree at `path` (best effort).
    pub fn clear_prewarm_marker(&self, path: &Path) {
        let _ = std::fs::remove_file(dep_prewarm_marker(path));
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

        // `remove` and `prune` run as one locked unit: releasing the lock between them would
        // let a concurrent `add` register its admin entry only for this removal's `prune` (or
        // a concurrent `remove`) to race it. The filesystem fallback below stays outside the
        // lock so a large leftover tree is not deleted while holding it.
        let path_arg = path.to_string_lossy().into_owned();
        with_repo_worktree_lock(&repo, || {
            if path.exists() {
                run_git_locked_with_retry(&repo, &["worktree", "remove", "--force", &path_arg])?;
            }
            run_git_locked_with_retry(&repo, &["worktree", "prune"])?;
            Ok(())
        })?;

        if path.exists() {
            std::fs::remove_dir_all(path).map_err(|source| BrokerError::io(path, source))?;
        }
        let marker = workbee_core::worktree_keep_marker(path);
        match std::fs::remove_file(&marker) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(BrokerError::io(&marker, source)),
        }
        .map(|()| {
            self.clear_prewarm_marker(path);
        })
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
    /// Serialization against concurrent creates/removals of the same repository comes from
    /// [`Self::remove_path`], which takes the per-repository lock around `remove` + `prune`;
    /// `plan_stale` above only reads filesystem state and needs no lock.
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

/// Resolves the `completed_commit` for a finished session across both managed worktrees and
/// in-place / reused external linked worktrees.
///
/// Managed worktrees always inspect `worktree_path`. In-place and reused external linked
/// worktrees have `worktree_path == None` but record `base_commit`, so they inspect
/// `working_dir` against `base_commit`. Read-only sessions (`worktree_path == None` and
/// `base_commit == None`) always return `None`.
pub fn session_completed_commit(
    worktree_path: Option<&Path>,
    working_dir: &Path,
    base_commit: Option<&str>,
) -> Option<String> {
    let git_dir = worktree_path.or_else(|| base_commit.map(|_| working_dir))?;
    completed_commit(git_dir, base_commit)
}

/// Files changed between `base_commit` and the working tree, as `git diff --numstat` reports them.
///
/// Computed by the broker at finalization (never self-reported by the model). Binary files
/// report `-` in numstat and are recorded as `0`/`0`. Untracked files are not part of the diff,
/// exactly like the underlying git command. A missing directory or a git failure yields an
/// empty list instead of failing the session.
pub fn diff_numstat(worktree_path: &Path, base_commit: &str) -> Vec<crate::protocol::ChangedFile> {
    if !worktree_path.is_dir() {
        return Vec::new();
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(worktree_path)
        .args(["diff", "--numstat", base_commit])
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(parse_numstat_line)
        .collect()
}

fn parse_numstat_line(line: &str) -> Option<crate::protocol::ChangedFile> {
    let mut fields = line.splitn(3, '\t');
    let added = fields.next()?;
    let removed = fields.next()?;
    let path = fields.next()?.trim();
    if path.is_empty() {
        return None;
    }
    Some(crate::protocol::ChangedFile {
        path: path.to_string(),
        added: added.parse().unwrap_or(0),
        removed: removed.parse().unwrap_or(0),
    })
}

/// `git --version` of the host, parsed, or `None` when git does not answer.
pub fn git_version() -> Option<(u32, u32, u32)> {
    let output = Command::new("git").arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    workbee_core::parse_git_version(&String::from_utf8_lossy(&output.stdout))
}

/// Files that conflict when `branch_a` and `branch_b` are merged, without touching any
/// worktree or ref.
///
/// Runs `git merge-tree --write-tree <a> <b>` (git 2.38+, [`git_version`] tells callers whether
/// the host supports it): the command writes tree objects to the object database but checks
/// nothing out, updates no index and moves no ref. Exit code 1 means conflicts; their paths come
/// from the stage entries git prints after the tree id.
pub fn merge_tree_conflicts(
    repo_root: &Path,
    branch_a: &str,
    branch_b: &str,
) -> Result<Vec<String>, BrokerError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["merge-tree", "--write-tree", branch_a, branch_b])
        .output()
        .map_err(|source| BrokerError::io(repo_root, source))?;
    match output.status.code() {
        Some(0) => Ok(Vec::new()),
        Some(1) => Ok(parse_merge_tree_conflict_files(&String::from_utf8_lossy(
            &output.stdout,
        ))),
        _ => Err(BrokerError::Worktree(format!(
            "git merge-tree failed in {}: {}",
            repo_root.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
    }
}

fn parse_merge_tree_conflict_files(stdout: &str) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    for line in stdout.lines() {
        // Stage entries look like `<mode> <object> <stage>\t<path>`; the first line is a bare tree
        // id. The path is everything after the stage token, so it may contain spaces itself.
        let Some((mode, stage, path)) = split_stage_entry(line) else {
            continue;
        };
        if mode.len() != 6 || !mode.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if !matches!(stage, "1" | "2" | "3") {
            continue;
        }
        let path = path.trim();
        if !path.is_empty() && !files.iter().any(|known| known == path) {
            files.push(path.to_string());
        }
    }
    files
}

/// Splits one merge-tree stage line into `(mode, stage, rest)`, where `rest` starts at the path.
fn split_stage_entry(line: &str) -> Option<(&str, &str, &str)> {
    let mut fields = [""; 3];
    let mut rest = line;
    for slot in &mut fields {
        rest = rest.trim_start();
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        if end == 0 {
            return None;
        }
        *slot = &rest[..end];
        rest = &rest[end..];
    }
    let [mode, _object, stage] = fields;
    Some((mode, stage, rest))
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

/// Process-wide registry of per-repository worktree locks.
///
/// `git worktree add/remove/prune` all mutate the shared `.git/worktrees` admin area (and
/// `.git/config.lock`), so concurrent operations against one repository race each other: a
/// `prune` can delete a half-registered admin entry, and adds can fail on lock files. A single
/// broker process serves the whole swarm, so an in-process lock keyed by repository mutualizes
/// those operations without any cross-process file locking; distinct repositories get distinct
/// locks and never block each other.
static REPO_WORKTREE_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();

/// Retries granted to a git command refused on a lock file while the repository lock is held.
const GIT_LOCK_CONFLICT_MAX_RETRIES: usize = 5;

/// Unit of the bounded backoff between lock-conflict retries (multiplied by the attempt number).
const GIT_LOCK_CONFLICT_BACKOFF: Duration = Duration::from_millis(25);

/// Returns the canonical absolute `git rev-parse --git-common-dir` of `path`, when inside a repo.
///
/// Resolved from any worktree of the repository (primary checkout or linked worktree) this
/// always yields the main `.git` directory, which makes it the stable identity of a repository
/// for [`repo_worktree_lock`].
fn git_common_dir(path: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if raw.is_empty() {
        return None;
    }
    let candidate = PathBuf::from(&raw);
    let candidate = if candidate.is_absolute() {
        candidate
    } else {
        path.join(candidate)
    };
    candidate.canonicalize().ok().or_else(|| {
        std::env::current_dir().ok().map(|cwd| {
            if candidate.is_absolute() {
                candidate
            } else {
                cwd.join(candidate)
            }
        })
    })
}

/// Returns the shared lock serializing worktree admin mutations for `repo`'s repository.
///
/// The key is the canonical git common dir, so the primary checkout and every linked worktree
/// of one repository map to the same lock while unrelated repositories use different locks.
/// Falls back to the canonicalized `repo` path when the common dir cannot be resolved.
fn repo_worktree_lock(repo: &Path) -> Arc<Mutex<()>> {
    let key = git_common_dir(repo)
        .unwrap_or_else(|| repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf()));
    let registry = REPO_WORKTREE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut locks = registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    locks
        .entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Runs `operation` while holding `repo`'s worktree lock.
///
/// Callers must keep the locked section limited to the git commands that mutate the shared
/// admin area; anything slow (dependency pre-warming, copying or deleting whole trees) belongs
/// outside the lock so parallel sessions stay parallel. Operations performed under the lock
/// must not acquire it again (the mutex is not reentrant).
fn with_repo_worktree_lock<R>(
    repo: &Path,
    operation: impl FnOnce() -> Result<R, BrokerError>,
) -> Result<R, BrokerError> {
    let lock = repo_worktree_lock(repo);
    let _guard = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    operation()
}

/// `true` when a `git worktree` failure is a lock-file conflict worth retrying.
///
/// Git's wording around the failure is localized (`無法開啟 …/locked …`), but the file name
/// itself (`index.lock`, `config.lock`, or a worktree's `locked` marker) is not, so the token
/// check works in any locale. Every other failure is returned to the caller immediately.
fn is_git_lock_conflict(err: &BrokerError) -> bool {
    let BrokerError::Worktree(message) = err else {
        return false;
    };
    message.contains(".lock") || message.contains("/locked") || message.contains("\\locked")
}

/// Runs a git command expected to run under [`with_repo_worktree_lock`], retrying only
/// lock-file conflicts a bounded number of times with a short backoff.
///
/// The in-process lock already serializes this broker's own worktree operations; a conflict
/// here can therefore only come from a git process outside the broker, which is transient.
fn run_git_locked_with_retry(repo: &Path, args: &[&str]) -> Result<String, BrokerError> {
    let mut retries = 0usize;
    loop {
        match run_git(repo, args.iter().copied()) {
            Err(err) if retries < GIT_LOCK_CONFLICT_MAX_RETRIES && is_git_lock_conflict(&err) => {
                retries += 1;
                std::thread::sleep(GIT_LOCK_CONFLICT_BACKOFF * retries as u32);
            }
            result => return result,
        }
    }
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
    fn parallel_create_and_remove_on_same_repo_all_succeed() {
        let tmp = tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);
        let (manager, _layout) = manager(tmp.path());

        const COUNT: usize = 16;
        // Pre-create one set sequentially; its members are removed by remover threads
        // starting at the same barrier as the creator threads, so `git worktree add`,
        // `git worktree remove`, and `git worktree prune` all contend on the same
        // repository's `.git/worktrees` admin area at once.
        let mut precreated = Vec::new();
        for i in 0..COUNT {
            precreated.push(
                manager
                    .create(
                        &repo,
                        &format!("sess_PRE{i:02}"),
                        &format!("workbee/pre-{i}"),
                    )
                    .expect("pre-create worktree"),
            );
        }

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2 * COUNT));
        let mut handles = Vec::new();
        for i in 0..COUNT {
            let manager = manager.clone();
            let repo = repo.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || -> Result<(), String> {
                barrier.wait();
                let worktree = manager
                    .create(
                        &repo,
                        &format!("sess_PAR{i:02}"),
                        &format!("workbee/par-{i}"),
                    )
                    .map_err(|err| format!("create sess_PAR{i:02}: {err}"))?;
                manager
                    .remove(&worktree)
                    .map_err(|err| format!("remove sess_PAR{i:02}: {err}"))
            }));
        }
        for worktree in precreated {
            let manager = manager.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || -> Result<(), String> {
                barrier.wait();
                let session_id = worktree.session_id.clone();
                manager
                    .remove(&worktree)
                    .map_err(|err| format!("remove {session_id}: {err}"))
            }));
        }

        let mut failures = Vec::new();
        for handle in handles {
            match handle.join().expect("worker thread panicked") {
                Ok(()) => {}
                Err(err) => failures.push(err),
            }
        }
        assert!(
            failures.is_empty(),
            "parallel worktree operations must all succeed: {failures:?}"
        );

        let list = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .expect("list worktrees");
        assert!(list.status.success(), "git worktree list failed");
        let listed = String::from_utf8_lossy(&list.stdout);
        let remaining = listed
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .count();
        assert_eq!(
            remaining, 1,
            "only the primary worktree may remain: {listed}"
        );

        let admin_root = repo.join(".git/worktrees");
        if admin_root.exists() {
            let mut entries = std::fs::read_dir(&admin_root).expect("read admin dir");
            assert!(
                entries.next().is_none(),
                ".git/worktrees must have no residue"
            );
        }
    }

    #[test]
    fn repo_worktree_lock_keys_on_common_dir_and_scopes_per_repository() {
        let tmp = tempdir().expect("tmp");
        let repo_a = tmp.path().join("repo-a");
        let repo_b = tmp.path().join("repo-b");
        std::fs::create_dir_all(&repo_a).expect("mkdir repo-a");
        std::fs::create_dir_all(&repo_b).expect("mkdir repo-b");
        init_repo(&repo_a);
        init_repo(&repo_b);
        let (manager, _layout) = manager(tmp.path());
        let linked = manager
            .create(&repo_a, "sess_01JLOCKKEY", "workbee/lock-key")
            .expect("create linked worktree");

        // The primary checkout and a linked worktree of the same repository resolve to the
        // same common dir, hence the same lock.
        let common_a = git_common_dir(&repo_a).expect("common dir of repo-a");
        assert_eq!(common_a.file_name().expect("common dir name"), ".git");
        assert_eq!(
            git_common_dir(&linked.path).expect("common dir of linked worktree"),
            common_a
        );
        let lock_a = repo_worktree_lock(&repo_a);
        assert!(Arc::ptr_eq(&lock_a, &repo_worktree_lock(&linked.path)));

        // A different repository gets a different lock.
        let lock_b = repo_worktree_lock(&repo_b);
        assert!(!Arc::ptr_eq(&lock_a, &lock_b));
        assert_ne!(
            git_common_dir(&repo_b).expect("common dir of repo-b"),
            common_a
        );

        // While repo-a's lock is held, repo-b's lock is still granted immediately (no
        // cross-repository blocking), and repo-a itself reports the lock as taken.
        let _guard_a = lock_a
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        let linked_path = linked.path.clone();
        std::thread::spawn(move || {
            let other_repo_granted = repo_worktree_lock(&repo_b).try_lock().is_ok();
            let same_repo_granted = repo_worktree_lock(&linked_path).try_lock().is_ok();
            let _ = tx.send(other_repo_granted && !same_repo_granted);
        });
        let scoped_right = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("lock probe thread must report back");
        assert!(
            scoped_right,
            "repo-b lock must be free while repo-a is held, and repo-a (via its linked \
             worktree) must be taken"
        );
    }

    #[test]
    fn git_lock_conflict_detection_only_matches_lock_files() {
        let conflict =
            |message: &str| is_git_lock_conflict(&BrokerError::Worktree(message.to_string()));
        assert!(conflict(
            "git command failed in /repo: fatal: Unable to create '/repo/.git/config.lock': File exists."
        ));
        assert!(conflict(
            "git command failed in /repo: fatal: Unable to create '/repo/.git/worktrees/sess_X/index.lock': File exists."
        ));
        // Localized git output still names the `locked` marker file.
        assert!(conflict(
            "git command failed in /repo: 無法開啟「.git/worktrees/sess_X/locked」進行寫入"
        ));
        // Ordinary failures are never retried.
        assert!(!conflict(
            "git command failed in /repo: fatal: a branch named 'workbee/x' already exists"
        ));
        assert!(!conflict(
            "git command failed in /repo: fatal: '/somewhere/else' is not a working tree"
        ));
        assert!(!is_git_lock_conflict(&BrokerError::InvalidRequest(
            "mentions .lock but is not a git failure".to_string()
        )));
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
    fn shared_build_cache_env_redirects_swiftpm_and_clang_caches() {
        let tmp = tempdir().expect("tmp");
        let (manager, layout) = manager(tmp.path());
        let cache_root = layout.data_dir().join(BUILD_CACHE_DIR_NAME);
        let env = manager.build_cache_env();
        for (key, subdir) in [
            ("CLANG_MODULE_CACHE_PATH", "clang-module-cache"),
            ("SWIFTPM_MODULECACHE_OVERRIDE", "swiftpm-module-cache"),
            ("XDG_CACHE_HOME", "xdg-cache"),
        ] {
            let expected = cache_root.join(subdir);
            assert_eq!(
                env.get(key).map(String::as_str),
                Some(expected.to_string_lossy().as_ref()),
                "{key} must be redirected into the shared build cache"
            );
            assert!(
                env.get(key)
                    .is_some_and(|value| value.starts_with(cache_root.to_string_lossy().as_ref())),
                "{key} must stay inside the build cache root"
            );
        }
    }

    #[test]
    fn shared_cargo_home_is_redirected_only_after_seeding() {
        let tmp = tempdir().expect("tmp");
        let (manager, layout) = manager(tmp.path());
        let shared = manager.shared_cargo_home();
        assert_eq!(
            shared,
            layout
                .data_dir()
                .join(BUILD_CACHE_DIR_NAME)
                .join(CARGO_HOME_DIR_NAME)
        );
        assert!(
            !manager.build_cache_env().contains_key("CARGO_HOME"),
            "cargo must stay on the readable host registry until the shared home is seeded"
        );

        let host = tmp.path().join("host-cargo-home");
        let crate_file = host
            .join("registry/cache/index.crates.io-demo")
            .join("demo-1.0.0.crate");
        let index_file = host
            .join("registry/index/index.crates.io-demo/.cache/de/mo")
            .join("demo");
        std::fs::create_dir_all(crate_file.parent().expect("cache dir")).expect("mkdir cache");
        std::fs::write(&crate_file, b"crate bytes").expect("write crate");
        std::fs::create_dir_all(index_file.parent().expect("index dir")).expect("mkdir index");
        std::fs::write(&index_file, b"index cache").expect("write index");

        assert!(
            manager.seed_shared_cargo_home_from(&host),
            "seeding must report a populated shared registry"
        );
        assert_eq!(
            std::fs::read(shared.join("registry/cache/index.crates.io-demo/demo-1.0.0.crate"))
                .expect("shared crate"),
            b"crate bytes".to_vec()
        );
        assert_eq!(
            std::fs::read(shared.join("registry/index/index.crates.io-demo/.cache/de/mo/demo"))
                .expect("shared index"),
            b"index cache".to_vec()
        );
        assert_eq!(
            manager
                .build_cache_env()
                .get("CARGO_HOME")
                .map(String::as_str),
            Some(shared.to_string_lossy().as_ref()),
            "a seeded shared cargo home becomes the sandbox-writable CARGO_HOME"
        );

        // Seeding again is a no-op: it neither recopies nor overwrites the shared registry.
        std::fs::write(
            shared.join("registry/cache/index.crates.io-demo/demo-1.0.0.crate"),
            b"shared state",
        )
        .expect("rewrite shared crate");
        assert!(manager.seed_shared_cargo_home_from(&host));
        assert_eq!(
            std::fs::read(shared.join("registry/cache/index.crates.io-demo/demo-1.0.0.crate"))
                .expect("shared crate"),
            b"shared state".to_vec()
        );
    }

    #[test]
    fn shared_cargo_home_is_not_seeded_from_a_configured_cargo_home() {
        let tmp = tempdir().expect("tmp");
        let (manager, _layout) = manager(tmp.path());
        let host = tmp.path().join("configured-cargo-home");
        std::fs::create_dir_all(host.join("registry/cache/index.crates.io-demo")).expect("mkdir");
        std::fs::write(host.join("config.toml"), b"[source.crates-io]\n").expect("write config");

        assert!(!manager.seed_shared_cargo_home_from(&host));
        assert!(
            !manager.build_cache_env().contains_key("CARGO_HOME"),
            "a configured host cargo home keeps cargo on the cache the sandbox can still read"
        );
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

    fn seed_dep_trees(repo: &Path) {
        std::fs::create_dir_all(repo.join("node_modules/foo")).expect("mkdir node_modules");
        std::fs::write(
            repo.join("node_modules/foo/index.js"),
            "module.exports = 1;\n",
        )
        .expect("write module");
        std::fs::create_dir_all(repo.join(".venv/lib")).expect("mkdir .venv");
        std::fs::write(repo.join(".venv/pyvenv.cfg"), "home = /usr/local/bin\n")
            .expect("write pyvenv.cfg");
        std::fs::write(repo.join("package-lock.json"), "{\"lockfileVersion\": 3}\n")
            .expect("write lockfile");
    }

    #[test]
    fn create_prewarms_independent_dep_copies() {
        let tmp = tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);
        seed_dep_trees(&repo);

        let (_manager, layout) = manager(tmp.path());
        // The copy fallback keeps the trees present on filesystems without reflink support;
        // this test proves independence of the copies, not the clone strategy.
        let manager = WorktreeManager::with_prewarm(
            &layout,
            true,
            workbee_core::WorktreeConfig {
                dep_prewarm_fallback: workbee_core::DepPrewarmFallback::Copy,
                ..workbee_core::WorktreeConfig::default()
            },
        );
        let worktree = manager
            .create(&repo, "sess_01JPREWARM", "workbee/prewarm")
            .expect("create worktree");

        assert!(worktree.path.join("node_modules").exists());
        assert!(worktree.path.join(".venv/pyvenv.cfg").exists());
        assert_eq!(
            std::fs::read_to_string(worktree.path.join("node_modules/foo/index.js"))
                .expect("read module"),
            "module.exports = 1;\n"
        );

        // The pre-warmed trees are independent copies, never shared symlinks.
        for rel in ["node_modules", ".venv"] {
            let metadata =
                std::fs::symlink_metadata(worktree.path.join(rel)).expect("symlink metadata");
            assert!(
                !metadata.file_type().is_symlink(),
                "{rel} must not be a symlink"
            );
        }

        // Editing the worktree copy must not leak into the source checkout.
        std::fs::write(worktree.path.join("node_modules/foo/index.js"), "edited\n")
            .expect("edit module");
        assert_eq!(
            std::fs::read_to_string(repo.join("node_modules/foo/index.js"))
                .expect("read source module"),
            "module.exports = 1;\n"
        );

        let marker = dep_prewarm_marker(&worktree.path);
        assert!(marker.exists(), "pre-warm sidecar recorded");
        let text = std::fs::read_to_string(&marker).expect("read sidecar");
        assert!(text.contains("node_modules"), "sidecar lists trees: {text}");
    }

    #[test]
    fn prewarm_fallback_skips_or_copies_when_clone_unavailable() {
        let tmp = tempdir().expect("tmp");
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        std::fs::create_dir_all(src_root.join("node_modules")).expect("mkdir src modules");
        std::fs::write(src_root.join("node_modules/index.js"), "x\n").expect("write module");
        std::fs::create_dir_all(&dst_root).expect("mkdir dst");

        let skipped = prewarm_dep_trees_with(
            &src_root,
            &dst_root,
            workbee_core::DepPrewarmFallback::Skip,
            true,
        );
        assert!(skipped.all_unavailable());
        assert!(!dst_root.join("node_modules").exists());
        let notice = skipped.unavailable_notice().expect("skip notice");
        assert!(notice.contains("node_modules"), "{notice}");

        let copied = prewarm_dep_trees_with(
            &src_root,
            &dst_root,
            workbee_core::DepPrewarmFallback::Copy,
            true,
        );
        assert_eq!(copied.entries.len(), 1);
        assert!(matches!(
            copied.entries[0].outcome,
            DepPrewarmOutcome::Copied
        ));
        assert!(dst_root.join("node_modules/index.js").exists());
        std::fs::write(dst_root.join("node_modules/index.js"), "edited\n").expect("edit copy");
        assert_eq!(
            std::fs::read_to_string(src_root.join("node_modules/index.js")).expect("read source"),
            "x\n"
        );
    }

    #[test]
    fn lockfile_changes_are_flagged_for_reinstall() {
        let tmp = tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);
        seed_dep_trees(&repo);
        // package-lock.json is written after the initial commit, so the worktree receives it
        // from the checkout's working tree state only if it is committed; add it explicitly
        // through an extra commit so the snapshot sees it as a tracked file.
        let status = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["add", "package-lock.json"])
            .status()
            .expect("git add lockfile");
        assert!(status.success(), "git add package-lock.json failed");
        let status = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["commit", "--quiet", "-m", "lockfile"])
            .status()
            .expect("git commit lockfile");
        assert!(status.success(), "git commit lockfile failed");

        let (manager, _layout) = manager(tmp.path());
        let worktree = manager
            .create(&repo, "sess_01JLOCK", "workbee/lock")
            .expect("create worktree");

        let snapshot = DepLockfileSnapshot::capture(&worktree.path);
        assert!(
            snapshot
                .present
                .contains_key(&PathBuf::from("package-lock.json"))
        );
        assert_eq!(
            changed_lockfiles(&snapshot, &worktree.path),
            Vec::<PathBuf>::new()
        );
        assert!(lockfile_stale_notice(&snapshot, &worktree.path).is_none());

        std::fs::write(
            worktree.path.join("package-lock.json"),
            "{\"lockfileVersion\": 3, \"name\": \"edited\"}\n",
        )
        .expect("edit lockfile");
        let changed = changed_lockfiles(&snapshot, &worktree.path);
        assert!(
            changed.contains(&PathBuf::from("package-lock.json")),
            "changed: {changed:?}"
        );
        let notice = lockfile_stale_notice(&snapshot, &worktree.path).expect("stale notice");
        assert!(notice.contains("reinstall"), "{notice}");
    }

    #[test]
    fn find_dep_trees_bounds_depth_and_skips_symlinks() {
        let tmp = tempdir().expect("tmp");
        let root = tmp.path().join("root");
        std::fs::create_dir_all(root.join("packages/web/node_modules"))
            .expect("mkdir nested modules");
        std::fs::create_dir_all(root.join("a/b/c/d/node_modules")).expect("mkdir deep modules");
        std::fs::create_dir_all(root.join("real/node_modules")).expect("mkdir real modules");
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("real"), root.join("linked")).expect("symlink");

        let trees = find_dep_trees(&root);
        assert!(
            trees.contains(&PathBuf::from("packages/web/node_modules")),
            "{trees:?}"
        );
        assert!(
            trees.contains(&PathBuf::from("real/node_modules")),
            "{trees:?}"
        );
        assert!(
            !trees.iter().any(|rel| rel.starts_with("linked")),
            "symlinked trees excluded: {trees:?}"
        );
        assert!(
            !trees.iter().any(|rel| rel.components().count() > 3),
            "depth bounded: {trees:?}"
        );
    }

    #[test]
    fn merge_tree_stage_lines_are_parsed_including_paths_with_spaces() {
        let stdout = "3d99730c7714019110396e3b908eb574c466a5d3\n\
                      100644 ce013625030ba8dba906f756967f9e9ca394464a 1\tREADME.md\n\
                      100644 b82b88d50b6cd5ecf6cdeba9b5c12f1a7580e7f9 2\tREADME.md\n\
                      100644 ad96a1273b6e8bc1836be441c0c2642776242c92 3\tREADME.md\n\
                      100644 1111111111111111111111111111111111111111 1\tdocs/my file.md\n\
                      100644 2222222222222222222222222222222222222222 2\tdocs/my file.md\n\
                      \n自動合併 README.md\n衝突（內容）：合併衝突於 README.md\n";
        assert_eq!(
            parse_merge_tree_conflict_files(stdout),
            vec!["README.md".to_string(), "docs/my file.md".to_string()]
        );
        assert!(parse_merge_tree_conflict_files("tree-id-only\n").is_empty());
    }

    #[test]
    fn merge_tree_conflicts_reports_conflicted_files_without_writing_refs() {
        let tmp = tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        let head = String::from_utf8(
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["rev-parse", "HEAD"])
                .output()
                .expect("rev-parse")
                .stdout,
        )
        .expect("utf8")
        .trim()
        .to_string();

        run(&["checkout", "-q", "-b", "left"]);
        std::fs::write(repo.join("README.md"), "left\n").expect("write left");
        run(&["commit", "-qam", "left"]);
        run(&["checkout", "-q", "-b", "right", "main"]);
        std::fs::write(repo.join("README.md"), "right\n").expect("write right");
        run(&["commit", "-qam", "right"]);
        run(&["checkout", "-q", "main"]);

        assert_eq!(
            merge_tree_conflicts(&repo, "left", "right").expect("dry run"),
            vec!["README.md".to_string()]
        );
        assert_eq!(
            merge_tree_conflicts(&repo, "left", "main").expect("dry run"),
            Vec::<String>::new()
        );
        // A dry run never moves the checked-out branch or writes a merge ref.
        let after = String::from_utf8(
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["rev-parse", "HEAD"])
                .output()
                .expect("rev-parse")
                .stdout,
        )
        .expect("utf8")
        .trim()
        .to_string();
        assert_eq!(after, head);
        assert!(!repo.join(".git/MERGE_HEAD").exists());
    }
}
