//! `workbee gc`: reclaim stale worktrees, spilled output, oversized transcripts, and telemetry.
//!
//! The command runs the same bounded collectors the daemon runs in the background, but on demand
//! and with a printed receipt, so an operator can see what the retention policy actually reclaimed.
//! It never touches anything outside `<data_dir>`: worktree reclamation only considers registered
//! linked worktrees older than `stale_worktree_ttl_mins`.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::ExitCode;

use chrono::Utc;
use workbee_broker::{BrokerError, WorktreeManager};
use workbee_core::{CoreError, StorageLayout};

use crate::context::RuntimeContext;

/// Totals reported by one `workbee gc` run.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GcSummary {
    /// `true` when nothing was removed and the totals are what a real run would reclaim.
    pub dry_run: bool,
    /// Live sessions whose worktrees and spills were left alone.
    pub protected_sessions: usize,
    /// Stale worktrees removed.
    pub worktrees_removed: usize,
    /// Bytes reclaimed from worktrees.
    pub worktree_bytes: u64,
    /// Session spill directories removed.
    pub spill_dirs_removed: usize,
    /// Bytes reclaimed from spills.
    pub spill_bytes: u64,
    /// Transcript files removed.
    pub transcripts_removed: usize,
    /// Bytes reclaimed from transcripts.
    pub transcript_bytes: u64,
    /// Age of the active `telemetry.jsonl`, when one exists.
    pub telemetry_age_secs: Option<u64>,
    /// Size of the active `telemetry.jsonl`, when one exists.
    pub telemetry_bytes: Option<u64>,
    /// Telemetry rotation files present (`telemetry.jsonl.<n>`).
    pub telemetry_backups: usize,
    /// Configured rotation ceiling in bytes.
    pub telemetry_max_bytes: u64,
}

impl GcSummary {
    /// Returns the total number of files and directories removed.
    pub fn removed_entries(&self) -> usize {
        self.worktrees_removed + self.spill_dirs_removed + self.transcripts_removed
    }

    /// Returns the total number of bytes reclaimed.
    pub fn reclaimed_bytes(&self) -> u64 {
        self.worktree_bytes + self.spill_bytes + self.transcript_bytes
    }
}

/// Runs `workbee gc` against the process environment.
///
/// Sessions a running broker still reports as live are protected, so `gc` is safe to run while
/// bees work.
pub fn run(dry_run: bool, json: bool) -> ExitCode {
    let context = match RuntimeContext::load(None) {
        Ok(context) => context,
        Err(err) => {
            eprintln!("workbee: configuration error: {err}");
            return ExitCode::FAILURE;
        }
    };
    let live = match crate::files::live_sessions(&context) {
        Ok(live) => live,
        Err(err) => return crate::files::live_sessions_unknown(&err),
    };
    match collect_with(context.layout(), Utc::now(), &live, dry_run) {
        Ok(summary) => {
            if json {
                match serde_json::to_string_pretty(&summary) {
                    Ok(text) => println!("{text}"),
                    Err(err) => {
                        eprintln!("workbee: {err}");
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                print_summary(&summary);
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("workbee: gc failed: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Collects every bounded garbage class and reports the totals (no live sessions protected).
#[cfg(test)]
pub fn collect(layout: &StorageLayout, now: chrono::DateTime<Utc>) -> Result<GcSummary, GcError> {
    collect_with(layout, now, &BTreeSet::new(), false)
}

/// Collects (or, with `dry_run`, only measures) every garbage class, skipping `live` sessions.
pub fn collect_with(
    layout: &StorageLayout,
    now: chrono::DateTime<Utc>,
    live: &BTreeSet<String>,
    dry_run: bool,
) -> Result<GcSummary, GcError> {
    // `share_build_caches` only shapes the environment injected into *new* worktrees, so it has no
    // effect on reclamation; keep the broker default. Pre-warmed dependency trees
    // (`node_modules`/`.venv` clones) live inside the worktree, so reclaiming the worktree
    // reclaims them too — `remove_path` also drops the `<sessionId>.dep-prewarm.json` sidecar.
    let manager = WorktreeManager::new(layout, true);
    let worktrees = if dry_run {
        let plan = manager
            .plan_stale(layout, now, live)
            .map_err(GcError::Broker)?;
        (plan.len(), plan.iter().map(|(_, _, bytes)| bytes).sum())
    } else {
        let report = manager
            .gc_stale(layout, now, live)
            .map_err(GcError::Broker)?;
        (report.removed_paths.len(), report.reclaimed_bytes)
    };

    let spills = collect_spills(layout, live, dry_run)?;
    let transcripts = if dry_run {
        layout.plan_transcript_gc(now)
    } else {
        layout.gc_transcripts(now)
    }
    .map_err(GcError::Core)?;
    let telemetry = telemetry_state(layout, now)?;

    Ok(GcSummary {
        dry_run,
        protected_sessions: live.len(),
        worktrees_removed: worktrees.0,
        worktree_bytes: worktrees.1,
        spill_dirs_removed: spills.0,
        spill_bytes: spills.1,
        transcripts_removed: transcripts.removed_files,
        transcript_bytes: transcripts.reclaimed_bytes,
        telemetry_age_secs: telemetry.0,
        telemetry_bytes: telemetry.1,
        telemetry_backups: telemetry.2,
        telemetry_max_bytes: layout
            .retention()
            .telemetry_max_mb
            .saturating_mul(1024 * 1024),
    })
}

/// Removes every `<data_dir>/spills/<sessionId>/` directory of a session that is not live and
/// totals their bytes.
///
/// Spills belong to a single session and are removed by their guard on a clean exit, so anything
/// still on disk after the owning session is gone is leaked by definition.
fn collect_spills(
    layout: &StorageLayout,
    live: &BTreeSet<String>,
    dry_run: bool,
) -> Result<(usize, u64), GcError> {
    let root = layout.spills_dir();
    if !root.exists() {
        return Ok((0, 0));
    }
    let entries = std::fs::read_dir(&root).map_err(|source| GcError::Io {
        path: root.clone(),
        source,
    })?;
    let mut removed = 0;
    let mut bytes = 0;
    for entry in entries {
        let entry = entry.map_err(|source| GcError::Io {
            path: root.clone(),
            source,
        })?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| live.contains(name))
        {
            continue;
        }
        let size = directory_size(&path);
        if !dry_run {
            std::fs::remove_dir_all(&path).map_err(|source| GcError::Io {
                path: path.clone(),
                source,
            })?;
        }
        removed += 1;
        bytes += size;
    }
    Ok((removed, bytes))
}

/// Returns `(age_secs, bytes, backups)` of the telemetry log.
fn telemetry_state(
    layout: &StorageLayout,
    now: chrono::DateTime<Utc>,
) -> Result<(Option<u64>, Option<u64>, usize), GcError> {
    let path = layout.telemetry_path();
    let (age, bytes) = match std::fs::metadata(&path) {
        Ok(metadata) => {
            let modified = metadata
                .modified()
                .ok()
                .map(chrono::DateTime::<Utc>::from)
                .map(|modified| (now - modified).num_seconds().max(0) as u64);
            (modified, Some(metadata.len()))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (None, None),
        Err(source) => {
            return Err(GcError::Io {
                path: path.clone(),
                source,
            });
        }
    };
    let parent = path.parent().unwrap_or(Path::new("."));
    let mut backups = 0;
    if let Ok(entries) = std::fs::read_dir(parent) {
        let prefix = "telemetry.jsonl.";
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if let Some(index) = name.strip_prefix(prefix)
                && index.chars().all(|c| c.is_ascii_digit())
                && !index.is_empty()
            {
                backups += 1;
            }
        }
    }
    Ok((age, bytes, backups))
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

fn print_summary(summary: &GcSummary) {
    let verb = if summary.dry_run {
        "would remove"
    } else {
        "removed"
    };
    if summary.protected_sessions > 0 {
        println!(
            "workbee gc: left {} live session(s) alone",
            summary.protected_sessions
        );
    }
    println!(
        "workbee gc: {verb} {} worktrees ({}), {} spill dirs ({}), {} transcripts ({})",
        summary.worktrees_removed,
        human_bytes(summary.worktree_bytes),
        summary.spill_dirs_removed,
        human_bytes(summary.spill_bytes),
        summary.transcripts_removed,
        human_bytes(summary.transcript_bytes),
    );
    println!(
        "workbee gc: {} {} across {} entries",
        if summary.dry_run {
            "would reclaim"
        } else {
            "reclaimed"
        },
        human_bytes(summary.reclaimed_bytes()),
        summary.removed_entries()
    );
    match (summary.telemetry_bytes, summary.telemetry_age_secs) {
        (Some(bytes), Some(age)) => println!(
            "workbee gc: telemetry.jsonl is {} ({}s old), {} rotation files, rotates at {}",
            human_bytes(bytes),
            age,
            summary.telemetry_backups,
            human_bytes(summary.telemetry_max_bytes)
        ),
        _ => println!(
            "workbee gc: telemetry.jsonl is absent, {} rotation files, rotates at {}",
            summary.telemetry_backups,
            human_bytes(summary.telemetry_max_bytes)
        ),
    }
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Failure modes of `workbee gc`.
#[derive(Debug)]
pub enum GcError {
    /// A storage or retention operation failed.
    Core(CoreError),
    /// A worktree reclamation failed.
    Broker(BrokerError),
    /// Filesystem I/O failed.
    Io {
        path: std::path::PathBuf,
        source: std::io::Error,
    },
}

impl std::fmt::Display for GcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Core(err) => write!(f, "{err}"),
            Self::Broker(err) => write!(f, "{err}"),
            Self::Io { path, source } => write!(f, "I/O error at {}: {source}", path.display()),
        }
    }
}

impl std::error::Error for GcError {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::tempdir;
    use workbee_core::{MissingDataDirPolicy, RetentionConfig};

    fn layout_at(root: &Path) -> StorageLayout {
        let layout = StorageLayout::resolve(
            root.join("data"),
            MissingDataDirPolicy::Fail,
            RetentionConfig::default(),
        )
        .expect("layout");
        layout.ensure_dirs().expect("dirs");
        layout
    }

    fn init_repo(dir: &Path) {
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "--quiet", "-b", "main"]);
        run(&["config", "user.email", "test@example.invalid"]);
        run(&["config", "user.name", "WorkBee Test"]);
        std::fs::write(dir.join("README.md"), "hello\n").expect("write readme");
        run(&["add", "."]);
        run(&["commit", "--quiet", "-m", "initial"]);
    }

    #[test]
    fn empty_layout_is_a_clean_no_op() {
        let tmp = tempdir().expect("tmp");
        let layout = layout_at(tmp.path());
        let summary = collect(&layout, Utc::now()).expect("gc");
        assert_eq!(summary.removed_entries(), 0);
        assert_eq!(summary.reclaimed_bytes(), 0);
        assert_eq!(summary.telemetry_bytes, None);
        assert_eq!(summary.telemetry_backups, 0);
    }

    #[test]
    fn leaked_spill_directories_are_removed() {
        let tmp = tempdir().expect("tmp");
        let layout = layout_at(tmp.path());
        let spill = layout.session_spill_dir("sess_01JLEAK");
        std::fs::create_dir_all(&spill).expect("mkdir spill");
        std::fs::write(spill.join("0001-output.txt"), vec![b'x'; 2048]).expect("write");

        let summary = collect(&layout, Utc::now()).expect("gc");
        assert_eq!(summary.spill_dirs_removed, 1);
        assert_eq!(summary.spill_bytes, 2048);
        assert!(!spill.exists());
    }

    #[test]
    fn stale_registered_worktrees_are_reclaimed_and_live_ones_survive() {
        let tmp = tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);
        let layout = layout_at(tmp.path());

        let manager = WorktreeManager::new(&layout, true);
        let stale = manager
            .create(&repo, "sess_01JGCOLD", "workbee/gc-cold")
            .expect("create stale");
        let old = (Utc::now() - chrono::Duration::hours(3)).format("%Y%m%d%H%M.%S");
        assert!(
            Command::new("touch")
                .arg("-t")
                .arg(old.to_string())
                .arg(&stale.path)
                .status()
                .expect("touch")
                .success()
        );

        let summary = collect(&layout, Utc::now()).expect("gc");
        assert_eq!(summary.worktrees_removed, 1, "{summary:?}");
        assert!(!stale.path.exists());

        // An unrelated directory under worktrees/ is never touched.
        let unrelated = layout.worktrees_dir().join("sess_not_a_worktree");
        std::fs::create_dir_all(&unrelated).expect("mkdir unrelated");
        let summary = collect(&layout, Utc::now()).expect("gc");
        assert_eq!(summary.worktrees_removed, 0);
        assert!(unrelated.is_dir());
    }

    #[test]
    fn oversized_transcripts_are_reclaimed_by_the_retention_limits() {
        let tmp = tempdir().expect("tmp");
        let retention = RetentionConfig {
            transcripts_max_days: 0,
            ..RetentionConfig::default()
        };
        let layout = StorageLayout::resolve(
            tmp.path().join("data"),
            MissingDataDirPolicy::Fail,
            retention,
        )
        .expect("layout");
        layout.ensure_dirs().expect("dirs");
        let transcript = layout.transcript_path("sess_01JOLD");
        std::fs::write(&transcript, b"{}\n").expect("write");

        // `transcripts_max_days = 0` makes every existing file stale.
        let summary = collect(&layout, Utc::now() + chrono::Duration::seconds(5)).expect("gc");
        assert_eq!(summary.transcripts_removed, 1);
        assert!(!transcript.exists());
    }

    #[test]
    fn telemetry_state_reports_size_age_and_rotation_files() {
        let tmp = tempdir().expect("tmp");
        let layout = layout_at(tmp.path());
        let body = b"{\"schemaVersion\":1}\n";
        std::fs::write(layout.telemetry_path(), body).expect("write");
        std::fs::write(layout.telemetry_backup_path(1), b"old\n").expect("write backup");
        std::fs::write(layout.telemetry_backup_path(2), b"older\n").expect("write backup");

        let summary = collect(&layout, Utc::now()).expect("gc");
        assert_eq!(summary.telemetry_bytes, Some(body.len() as u64));
        assert_eq!(summary.telemetry_backups, 2);
        assert_eq!(summary.telemetry_age_secs, Some(0));
        assert_eq!(summary.telemetry_max_bytes, 10 * 1024 * 1024);
        assert!(
            layout.telemetry_path().exists(),
            "gc must never delete the live telemetry log"
        );
    }

    #[test]
    fn gc_reclaims_prewarmed_dep_trees_with_their_worktree() {
        let tmp = tempdir().expect("tmp");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);
        std::fs::create_dir_all(repo.join("node_modules/foo")).expect("mkdir node_modules");
        std::fs::write(
            repo.join("node_modules/foo/index.js"),
            "module.exports = 1;\n",
        )
        .expect("write module");
        std::fs::create_dir_all(repo.join(".venv/lib")).expect("mkdir .venv");
        std::fs::write(repo.join(".venv/pyvenv.cfg"), "home = /usr/local/bin\n")
            .expect("write pyvenv.cfg");

        let layout = layout_at(tmp.path());
        // Force the copy fallback so the trees exist on filesystems without reflink support
        // (the CI runner's /tmp): this test proves gc reclaims them, not how they were cloned.
        let manager = WorktreeManager::with_prewarm(
            &layout,
            true,
            workbee_core::WorktreeConfig {
                dep_prewarm_fallback: workbee_core::DepPrewarmFallback::Copy,
                ..workbee_core::WorktreeConfig::default()
            },
        );
        let stale = manager
            .create(&repo, "sess_01JGCPRE", "workbee/gc-pre")
            .expect("create stale");
        assert!(stale.path.join("node_modules/foo/index.js").exists());
        assert!(stale.path.join(".venv/pyvenv.cfg").exists());

        let old = (Utc::now() - chrono::Duration::hours(3)).format("%Y%m%d%H%M.%S");
        assert!(
            Command::new("touch")
                .arg("-t")
                .arg(old.to_string())
                .arg(&stale.path)
                .status()
                .expect("touch")
                .success()
        );

        let summary = collect(&layout, Utc::now()).expect("gc");
        assert_eq!(summary.worktrees_removed, 1, "{summary:?}");
        assert!(!stale.path.join("node_modules").exists());
        assert!(!stale.path.join(".venv").exists());
        // The source checkout keeps its own installed trees.
        assert!(repo.join("node_modules/foo/index.js").exists());
        assert!(repo.join(".venv/pyvenv.cfg").exists());
    }

    #[test]
    fn human_bytes_uses_binary_units() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2048), "2.0 KiB");
        assert_eq!(human_bytes(3 * 1024 * 1024), "3.0 MiB");
    }
}
