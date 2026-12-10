//! External-volume mountpoint safety, storage layout, and retention GC.
//!
//! Enforces `.project-doc/workbee-v1-spec.md` §8:
//! - Strictly separates IPC `runtime_dir` (`/tmp/workbee-<uid>/`) from `data_dir`.
//! - On macOS, any `/Volumes/<Vol>/...` `data_dir` is validated via `libc::statfs` to ensure
//!   `f_mntonname != "/"` before any directory creation occurs.
//! - Never creates directories under `/Volumes/` when the external drive is unmounted.

use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};

use crate::config::{MissingDataDirPolicy, RetentionConfig};
use crate::error::CoreError;

/// Default ephemeral fallback directory when `on_missing_data_dir = "fallback_tmp"`.
pub const EPHEMERAL_FALLBACK_DIR: &str = "/tmp/workbee-ephemeral";

/// Abstraction for verifying whether a `/Volumes/<Vol>` path is a separate mounted filesystem.
///
/// Injectable so Linux CI and unit tests can deterministically verify unmounted external volume
/// handling without depending on host mounts.
pub trait MountChecker: std::fmt::Debug {
    /// Returns `Ok(true)` if `volume_mount_point` is mounted on a filesystem distinct from `/`.
    fn is_separate_mount(&self, volume_mount_point: &Path) -> Result<bool, CoreError>;
}

/// Real host mountpoint checker using `libc::statfs` on macOS.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemMountChecker;

impl MountChecker for SystemMountChecker {
    fn is_separate_mount(&self, volume_mount_point: &Path) -> Result<bool, CoreError> {
        #[cfg(target_os = "macos")]
        {
            is_separate_mount_macos(volume_mount_point)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = volume_mount_point;
            Ok(true)
        }
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn is_separate_mount_macos(volume_mount_point: &Path) -> Result<bool, CoreError> {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;

    let bytes = volume_mount_point.as_os_str().as_bytes();
    let Ok(c_path) = CString::new(bytes) else {
        return Ok(false);
    };

    let mut stat = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `c_path` is a valid NUL-terminated C string and `stat` is a properly aligned
    // writable `libc::statfs` buffer. We only read `stat` when `libc::statfs` returns 0.
    let rc = unsafe { libc::statfs(c_path.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return Ok(false);
    }

    // SAFETY: `libc::statfs` returned 0, so `stat` is initialized with a NUL-terminated
    // `f_mntonname` buffer.
    let stat = unsafe { stat.assume_init() };
    // SAFETY: `f_mntonname` is a fixed-size NUL-terminated C string populated by the kernel.
    let mntonname = unsafe { CStr::from_ptr(stat.f_mntonname.as_ptr()) };
    let mount_str = mntonname.to_string_lossy();
    Ok(mount_str != "/")
}

/// Extracts `/Volumes/<Vol>` if `path` resides under `/Volumes/`.
///
/// Returns `Some("/Volumes")` if `path` is `/Volumes` itself (also forbidden to mkdir into).
pub fn extract_macos_volume_root(path: &Path) -> Option<PathBuf> {
    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return None;
    }
    match components.next() {
        Some(Component::Normal(seg)) if seg == "Volumes" => {}
        _ => return None,
    }
    match components.next() {
        Some(Component::Normal(vol)) => Some(PathBuf::from("/Volumes").join(vol)),
        _ => Some(PathBuf::from("/Volumes")),
    }
}

/// Summary returned by garbage collection runs.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GcReport {
    pub removed_files: usize,
    pub reclaimed_bytes: u64,
    pub removed_paths: Vec<PathBuf>,
}

/// Root directory holding content-addressed inline image attachments.
pub const ATTACHMENTS_DIR_NAME: &str = "attachments";

/// Resolved storage layout rooted at a validated `data_dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageLayout {
    data_dir: PathBuf,
    is_ephemeral_fallback: bool,
    retention: RetentionConfig,
}

impl StorageLayout {
    /// Resolves and validates `data_dir` using the host [`SystemMountChecker`].
    pub fn resolve(
        raw_data_dir: PathBuf,
        on_missing: MissingDataDirPolicy,
        retention: RetentionConfig,
    ) -> Result<Self, CoreError> {
        Self::resolve_with_checker(
            raw_data_dir,
            on_missing,
            retention,
            &SystemMountChecker,
            Path::new(EPHEMERAL_FALLBACK_DIR),
        )
    }

    /// Resolves and validates `data_dir` using an injected [`MountChecker`] and fallback path.
    ///
    /// Guarantees that no directory is created under `/Volumes/` when unmounted.
    pub fn resolve_with_checker(
        raw_data_dir: PathBuf,
        on_missing: MissingDataDirPolicy,
        retention: RetentionConfig,
        checker: &dyn MountChecker,
        fallback_dir: &Path,
    ) -> Result<Self, CoreError> {
        // The `/Volumes/<Vol>` check below is lexical, so `..` segments could make a mounted
        // volume vouch for a sibling path on the system disk (e.g. `/Volumes/Ext/../Fake`).
        if !raw_data_dir.is_absolute()
            || raw_data_dir
                .components()
                .any(|c| matches!(c, Component::ParentDir))
        {
            return Err(CoreError::Config(format!(
                "data_dir must be an absolute path without '..' segments: {}",
                raw_data_dir.display()
            )));
        }

        if let Some(volume_root) = extract_macos_volume_root(&raw_data_dir) {
            let mounted = if volume_root == Path::new("/Volumes") {
                false
            } else {
                checker.is_separate_mount(&volume_root)?
            };

            if !mounted {
                return match on_missing {
                    MissingDataDirPolicy::Fail => Err(CoreError::UnmountedVolume {
                        volume: volume_root,
                        requested_data_dir: raw_data_dir,
                    }),
                    MissingDataDirPolicy::FallbackTmp => Ok(Self {
                        data_dir: fallback_dir.to_path_buf(),
                        is_ephemeral_fallback: true,
                        retention,
                    }),
                };
            }
        }

        Ok(Self {
            data_dir: raw_data_dir,
            is_ephemeral_fallback: false,
            retention,
        })
    }

    /// Returns the active `data_dir` root.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Returns `true` if `data_dir` fell back to `/tmp/workbee-ephemeral/`.
    pub fn is_ephemeral_fallback(&self) -> bool {
        self.is_ephemeral_fallback
    }

    /// Returns the retention configuration bound to this storage layout.
    pub fn retention(&self) -> &RetentionConfig {
        &self.retention
    }

    /// Returns `<data_dir>/worktrees`.
    pub fn worktrees_dir(&self) -> PathBuf {
        self.data_dir.join("worktrees")
    }

    /// Returns `<data_dir>/worktrees/<sessionId>`.
    pub fn worktree_path(&self, session_id: &str) -> PathBuf {
        self.worktrees_dir().join(session_id)
    }

    /// Returns `<data_dir>/attachments`, the only directory image references may resolve in.
    pub fn attachments_dir(&self) -> PathBuf {
        self.data_dir.join(ATTACHMENTS_DIR_NAME)
    }

    /// Returns `<data_dir>/spills`.
    pub fn spills_dir(&self) -> PathBuf {
        self.data_dir.join("spills")
    }

    /// Returns `<data_dir>/spills/<sessionId>`.
    pub fn session_spill_dir(&self, session_id: &str) -> PathBuf {
        self.spills_dir().join(session_id)
    }

    /// Returns `<data_dir>/transcripts`.
    pub fn transcripts_dir(&self) -> PathBuf {
        self.data_dir.join("transcripts")
    }

    /// Returns `<data_dir>/transcripts/<sessionId>.jsonl`.
    pub fn transcript_path(&self, session_id: &str) -> PathBuf {
        self.transcripts_dir().join(format!("{session_id}.jsonl"))
    }

    /// Returns `<data_dir>/logs`.
    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    /// Returns `<data_dir>/logs/broker.log`.
    pub fn broker_log_path(&self) -> PathBuf {
        self.logs_dir().join("broker.log")
    }

    /// Returns `<data_dir>/telemetry.jsonl`.
    pub fn telemetry_path(&self) -> PathBuf {
        self.data_dir.join("telemetry.jsonl")
    }

    /// Returns `<data_dir>/telemetry.jsonl.<index>` (1-indexed).
    pub fn telemetry_backup_path(&self, index: u32) -> PathBuf {
        self.data_dir.join(format!("telemetry.jsonl.{index}"))
    }

    /// `telemetry.jsonl` and its rotated backups (`.1`, `.2`, …) that exist, newest first.
    ///
    /// Rotation shifts backups up by one, so they are contiguous from `.1`; the scan stops at the
    /// first missing index.
    pub fn telemetry_files(&self) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = Some(self.telemetry_path())
            .filter(|path| path.is_file())
            .into_iter()
            .collect();
        files.extend(
            (1..=1000)
                .map(|index| self.telemetry_backup_path(index))
                .take_while(|path| path.is_file()),
        );
        files
    }

    /// Returns the local IPC runtime directory (`/tmp/workbee-<uid>` on Unix).
    ///
    /// Always kept off external drives to avoid macOS 104-byte Unix socket path limits and exFAT issues.
    pub fn runtime_dir_for_uid(uid: u32) -> PathBuf {
        PathBuf::from(format!("/tmp/workbee-{uid}"))
    }

    /// Creates the standard subdirectories (`worktrees/`, `spills/`, `transcripts/`, `logs/`)
    /// under `data_dir`.
    pub fn ensure_dirs(&self) -> Result<(), CoreError> {
        for dir in [
            self.data_dir.clone(),
            self.worktrees_dir(),
            self.spills_dir(),
            self.transcripts_dir(),
            self.logs_dir(),
        ] {
            std::fs::create_dir_all(&dir).map_err(|source| CoreError::Io { path: dir, source })?;
        }
        Ok(())
    }

    /// Runs transcript GC using the configured `transcripts_max_mb` and `transcripts_max_days`.
    pub fn gc_transcripts(&self, now: DateTime<Utc>) -> Result<GcReport, CoreError> {
        let (max_bytes, max_age) = self.transcript_limits();
        self.gc_transcripts_with_limits(max_bytes, max_age, now)
    }

    /// Reports what [`Self::gc_transcripts`] would remove, without removing anything.
    pub fn plan_transcript_gc(&self, now: DateTime<Utc>) -> Result<GcReport, CoreError> {
        let (max_bytes, max_age) = self.transcript_limits();
        self.transcript_gc(max_bytes, max_age, now, false)
    }

    fn transcript_limits(&self) -> (u64, Duration) {
        (
            self.retention
                .transcripts_max_mb
                .saturating_mul(1024 * 1024),
            Duration::from_secs(
                self.retention
                    .transcripts_max_days
                    .saturating_mul(24 * 60 * 60),
            ),
        )
    }

    /// Runs transcript GC with explicit byte and age ceilings (useful for tests).
    pub fn gc_transcripts_with_limits(
        &self,
        max_bytes: u64,
        max_age: Duration,
        now: DateTime<Utc>,
    ) -> Result<GcReport, CoreError> {
        self.transcript_gc(max_bytes, max_age, now, true)
    }

    fn transcript_gc(
        &self,
        max_bytes: u64,
        max_age: Duration,
        now: DateTime<Utc>,
        delete: bool,
    ) -> Result<GcReport, CoreError> {
        let dir = self.transcripts_dir();
        if !dir.exists() {
            return Ok(GcReport::default());
        }

        let now_sys: SystemTime = now.into();
        let mut entries: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        let read_dir = std::fs::read_dir(&dir).map_err(|source| CoreError::Io {
            path: dir.clone(),
            source,
        })?;

        for entry_res in read_dir {
            let entry = entry_res.map_err(|source| CoreError::Io {
                path: dir.clone(),
                source,
            })?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let meta = entry.metadata().map_err(|source| CoreError::Io {
                path: path.clone(),
                source,
            })?;
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            entries.push((path, meta.len(), modified));
        }

        let mut report = GcReport::default();
        let mut survivors: Vec<(PathBuf, u64, SystemTime)> = Vec::new();

        // Phase 1: remove files older than max_age.
        for (path, size, modified) in entries {
            let age = now_sys.duration_since(modified).unwrap_or(Duration::ZERO);
            if age > max_age {
                if delete {
                    std::fs::remove_file(&path).map_err(|source| CoreError::Io {
                        path: path.clone(),
                        source,
                    })?;
                }
                report.removed_files += 1;
                report.reclaimed_bytes += size;
                report.removed_paths.push(path);
            } else {
                survivors.push((path, size, modified));
            }
        }

        // Phase 2: enforce max_bytes ceiling by removing oldest files first.
        survivors.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
        let mut total_bytes: u64 = survivors.iter().map(|(_, sz, _)| *sz).sum();

        for (path, size, _) in survivors {
            if total_bytes <= max_bytes {
                break;
            }
            if delete {
                std::fs::remove_file(&path).map_err(|source| CoreError::Io {
                    path: path.clone(),
                    source,
                })?;
            }
            total_bytes = total_bytes.saturating_sub(size);
            report.removed_files += 1;
            report.reclaimed_bytes += size;
            report.removed_paths.push(path);
        }

        Ok(report)
    }

    /// Lists worktree directories under `<data_dir>/worktrees/` past their TTL:
    /// `kept_worktree_ttl_mins` when a [`worktree_keep_marker`] exists (`0` never expires), and
    /// `stale_worktree_ttl_mins` otherwise.
    pub fn list_stale_worktrees(&self, now: DateTime<Utc>) -> Result<Vec<PathBuf>, CoreError> {
        let dir = self.worktrees_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }

        let now_sys: SystemTime = now.into();
        let mins = |m: u64| Duration::from_secs(m.saturating_mul(60));
        let mut stale = Vec::new();

        let read_dir = std::fs::read_dir(&dir).map_err(|source| CoreError::Io {
            path: dir.clone(),
            source,
        })?;
        for entry_res in read_dir {
            let entry = entry_res.map_err(|source| CoreError::Io {
                path: dir.clone(),
                source,
            })?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let meta = entry.metadata().map_err(|source| CoreError::Io {
                path: path.clone(),
                source,
            })?;
            let ttl = if worktree_keep_marker(&path).exists() {
                match self.retention.kept_worktree_ttl_mins {
                    0 => continue,
                    kept => mins(kept),
                }
            } else {
                mins(self.retention.stale_worktree_ttl_mins)
            };
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let age = now_sys.duration_since(modified).unwrap_or(Duration::ZERO);
            if age > ttl {
                stale.push(path);
            }
        }
        stale.sort();
        Ok(stale)
    }
}

/// Sidecar marking a session worktree as kept: `<worktree>.keep`, a sibling outside the work tree
/// so it never shows up in `git status` and survives broker restarts.
pub fn worktree_keep_marker(worktree_path: &Path) -> PathBuf {
    let mut name = worktree_path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_default();
    name.push(".keep");
    worktree_path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[derive(Debug)]
    struct FakeMountChecker {
        mounted: bool,
    }

    impl MountChecker for FakeMountChecker {
        fn is_separate_mount(&self, _volume_mount_point: &Path) -> Result<bool, CoreError> {
            Ok(self.mounted)
        }
    }

    #[test]
    fn extract_macos_volume_root_detects_volumes_prefix() {
        assert_eq!(
            extract_macos_volume_root(Path::new("/Volumes/ExternalSSD/WorkBeeData")),
            Some(PathBuf::from("/Volumes/ExternalSSD"))
        );
        assert_eq!(
            extract_macos_volume_root(Path::new("/Volumes/ExternalSSD")),
            Some(PathBuf::from("/Volumes/ExternalSSD"))
        );
        assert_eq!(
            extract_macos_volume_root(Path::new("/Volumes")),
            Some(PathBuf::from("/Volumes"))
        );
        assert_eq!(
            extract_macos_volume_root(Path::new("/Users/smile/.workbee")),
            None
        );
    }

    #[test]
    fn data_dir_with_dot_segments_or_relative_path_is_rejected() {
        let fallback = tempdir().expect("fallback");
        for raw in [
            "/Volumes/MountedExt/../WorkBeeFakeSibling/data",
            "relative/workbee-data",
        ] {
            let err = StorageLayout::resolve_with_checker(
                PathBuf::from(raw),
                MissingDataDirPolicy::FallbackTmp,
                RetentionConfig::default(),
                &FakeMountChecker { mounted: true },
                fallback.path(),
            )
            .expect_err("`..` segments and relative paths must be rejected");
            assert!(
                matches!(err, CoreError::Config(_)),
                "unexpected error for {raw}: {err:?}"
            );
        }
        assert!(!Path::new("/Volumes/WorkBeeFakeSibling").exists());
    }

    #[test]
    fn unmounted_volume_fail_policy_errors_without_creating_directory() {
        let unmounted = PathBuf::from("/Volumes/WorkBeeFakeUnmounted-Fail/WorkBeeData");
        let fallback = tempdir().expect("fallback");
        let err = StorageLayout::resolve_with_checker(
            unmounted.clone(),
            MissingDataDirPolicy::Fail,
            RetentionConfig::default(),
            &FakeMountChecker { mounted: false },
            fallback.path(),
        )
        .expect_err("must fail on unmounted volume");

        assert!(matches!(err, CoreError::UnmountedVolume { .. }));
        assert!(!unmounted.exists());
    }

    #[test]
    fn unmounted_volume_fallback_tmp_redirects_without_touching_volumes() {
        let unmounted = PathBuf::from("/Volumes/WorkBeeFakeUnmounted-Fallback/WorkBeeData");
        let fallback = tempdir().expect("fallback");
        let layout = StorageLayout::resolve_with_checker(
            unmounted.clone(),
            MissingDataDirPolicy::FallbackTmp,
            RetentionConfig::default(),
            &FakeMountChecker { mounted: false },
            fallback.path(),
        )
        .expect("must fallback cleanly");

        assert!(layout.is_ephemeral_fallback());
        assert_eq!(layout.data_dir(), fallback.path());
        assert!(!unmounted.exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn real_macos_statfs_rejects_nonexistent_volume() {
        let missing = PathBuf::from("/Volumes/WorkBeeNoSuchVolume-9f86d081/WorkBeeData");
        let err = StorageLayout::resolve(
            missing.clone(),
            MissingDataDirPolicy::Fail,
            RetentionConfig::default(),
        )
        .expect_err("real statfs must reject nonexistent volume");
        assert!(matches!(err, CoreError::UnmountedVolume { .. }));
        assert!(!missing.exists());
        assert!(!Path::new("/Volumes/WorkBeeNoSuchVolume-9f86d081").exists());
    }
}
