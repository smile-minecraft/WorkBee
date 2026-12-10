//! Per-session sandbox temp directories under the data directory.
//!
//! The directory handed to sandboxed presets as TMPDIR must stay short: on macOS a Unix
//! socket path is limited to 104 bytes, and tests commonly create a socket a few components
//! below TMPDIR. The layout is therefore data_dir/t/<short-hash> -- the root name is a
//! single character and the leaf is the first eight hex characters of the session id's
//! blake3 digest -- instead of the former data_dir/session-tmp/<session_id>.
//!
//! SessionTmpDir owns the created directory and removes it on drop, including cancellation
//! and panic paths. Name collisions never reuse or delete another session's directory:
//! creation retries with a longer digest prefix (and eventually a salted digest).
//! Directories leaked by a broker that died without running drops are reclaimed by gc_stale
//! at broker startup.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use thiserror::Error;

/// Root directory name directly under data_dir holding per-session temp dirs.
pub(crate) const TEMP_ROOT_NAME: &str = "t";

/// Pre-shortening root name, kept only so startup GC can reclaim leftovers from older brokers.
pub(crate) const LEGACY_TEMP_ROOT_NAME: &str = "session-tmp";

/// Age after which a leaked session temp directory is considered stale by gc_stale.
pub(crate) const STALE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Digest prefix lengths tried, in order, when an earlier candidate already exists.
const PREFIX_LENGTHS: [usize; 6] = [8, 12, 16, 24, 32, 64];

/// Failures creating a per-session temp directory.
#[derive(Debug, Error)]
pub(crate) enum SessionTmpError {
    #[error("I/O error at {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
}

/// Returns data_dir/t, the root holding every per-session temp directory.
pub(crate) fn temp_root(data_dir: &Path) -> PathBuf {
    data_dir.join(TEMP_ROOT_NAME)
}

/// Returns data_dir/session-tmp, the pre-shortening root cleaned up by gc_stale.
pub(crate) fn legacy_temp_root(data_dir: &Path) -> PathBuf {
    data_dir.join(LEGACY_TEMP_ROOT_NAME)
}

/// Returns the digest hex string the candidate leaf names are derived from.
fn session_digest(session_id: &str) -> String {
    blake3::hash(session_id.as_bytes()).to_hex().to_string()
}

/// Returns the leaf name for creation attempt (0-based).
/// Attempts below PREFIX_LENGTHS length extend the digest prefix; later attempts hash a
/// salted id so an exhausted prefix still yields a fresh candidate.
fn candidate_name(session_id: &str, attempt: usize) -> String {
    if attempt < PREFIX_LENGTHS.len() {
        let hex = session_digest(session_id);
        hex[..PREFIX_LENGTHS[attempt]].to_string()
    } else {
        let salted = format!("{session_id}\0{attempt}");
        blake3::hash(salted.as_bytes()).to_hex()[..32].to_string()
    }
}

/// Returns the full candidate path for creation attempt (0-based) without touching
/// the filesystem.
pub(crate) fn candidate_for(data_dir: &Path, session_id: &str, attempt: usize) -> PathBuf {
    temp_root(data_dir).join(candidate_name(session_id, attempt))
}

/// Creates the per-session temp directory for session_id under data_dir/t.
/// The first candidate uses an 8-character digest prefix. If it already exists, longer
/// prefixes (then salted digests) are tried; an existing directory is never reused or
/// removed. The returned guard deletes the directory when dropped.
pub(crate) fn create_session_tmp(
    data_dir: &Path,
    session_id: &str,
) -> Result<SessionTmpDir, SessionTmpError> {
    let root = temp_root(data_dir);
    fs::create_dir_all(&root).map_err(|source| SessionTmpError::Io {
        path: root.clone(),
        source,
    })?;
    let mut last_err: Option<SessionTmpError> = None;
    for attempt in 0..64 {
        let candidate = candidate_for(data_dir, session_id, attempt);
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(SessionTmpDir { path: candidate }),
            Err(source) if source.kind() == io::ErrorKind::AlreadyExists => {
                last_err = Some(SessionTmpError::Io {
                    path: candidate,
                    source,
                });
            }
            Err(source) => {
                return Err(SessionTmpError::Io {
                    path: candidate,
                    source,
                });
            }
        }
    }
    Err(last_err.unwrap_or_else(|| SessionTmpError::Io {
        path: temp_root(data_dir),
        source: io::Error::new(io::ErrorKind::AlreadyExists, "no free session tmp name"),
    }))
}

/// Reclaims leaked session temp directories older than STALE_TTL under both the current
/// (t/) and legacy (session-tmp/) roots. Returns how many entries were removed.
/// Intended to run once at broker startup, while the single-instance lock guarantees no
/// live session owns these directories. Symlinks are unlinked themselves, never followed.
/// Removal is best-effort: unreadable roots and entries are skipped.
pub(crate) fn gc_stale(data_dir: &Path) -> usize {
    gc_stale_at(data_dir, SystemTime::now())
}

fn gc_stale_at(data_dir: &Path, now: SystemTime) -> usize {
    let mut removed = 0;
    for root in [temp_root(data_dir), legacy_temp_root(data_dir)] {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            let Ok(modified) = metadata.modified() else {
                continue;
            };
            let Ok(age) = now.duration_since(modified) else {
                continue;
            };
            if age <= STALE_TTL {
                continue;
            }
            let outcome = remove_path(&path);
            if outcome.is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// Removes the entry at path itself: directories recursively, everything else (including
/// symlinks, whose targets are never followed) with remove_file.
fn remove_path(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Owned per-session temp directory, removed recursively on drop.
#[derive(Debug)]
pub(crate) struct SessionTmpDir {
    path: PathBuf,
}

impl SessionTmpDir {
    /// Returns the directory path handed to the sandbox as TMPDIR.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SessionTmpDir {
    fn drop(&mut self) {
        let _ = remove_path(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set_modified(path: &Path, when: SystemTime) {
        let file = fs::File::open(path).expect("open for set_times");
        file.set_times(fs::FileTimes::new().set_modified(when))
            .expect("set modified time");
    }

    #[test]
    fn candidate_path_stays_short_under_real_data_dir() {
        let data_dir = Path::new("/Volumes/Smile-Data/agent-data/workbee");
        let session_id = "sess_01J9XK2QW7V4T8M3N5P6R7S8T9";
        let path = candidate_for(data_dir, session_id, 0);
        let rendered = path.to_str().expect("utf8 path");
        assert_eq!(rendered.len(), 49);
        assert!(rendered.len() <= 50, "TMPDIR too long");
        assert!(rendered.starts_with("/Volumes/Smile-Data/agent-data/workbee/t/"));
        let leaf = path.file_name().expect("leaf").to_str().expect("leaf utf8");
        assert_eq!(leaf.len(), 8);
        assert!(leaf.chars().all(|c| c.is_ascii_hexdigit()));
        let hex = blake3::hash(session_id.as_bytes()).to_hex();
        assert!(hex.starts_with(leaf));
    }

    #[test]
    fn candidate_is_deterministic_per_session() {
        let data_dir = Path::new("/data");
        assert_eq!(
            candidate_for(data_dir, "sess_a", 0),
            candidate_for(data_dir, "sess_a", 0)
        );
        assert_ne!(
            candidate_for(data_dir, "sess_a", 0),
            candidate_for(data_dir, "sess_b", 0)
        );
        let first = candidate_for(data_dir, "sess_a", 0);
        let second = candidate_for(data_dir, "sess_a", 1);
        let first_leaf = first.file_name().expect("leaf").to_str().expect("leaf");
        let second_leaf = second.file_name().expect("leaf").to_str().expect("leaf");
        assert!(second_leaf.starts_with(first_leaf));
        assert_eq!(second_leaf.len(), 12);
    }

    #[test]
    fn create_then_drop_removes_directory() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let guard = create_session_tmp(tmp.path(), "sess_drop").expect("create");
        let dir = guard.path().to_path_buf();
        assert!(dir.is_dir());
        fs::write(dir.join("scratch.txt"), b"x").expect("write scratch");
        drop(guard);
        assert!(!dir.exists(), "drop must remove the session tmp dir");
    }

    #[test]
    fn collision_retries_with_longer_name_without_touching_existing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let first_candidate = candidate_for(tmp.path(), "sess_collide", 0);
        fs::create_dir_all(&first_candidate).expect("pre-create colliding dir");
        let guard = create_session_tmp(tmp.path(), "sess_collide").expect("create after collision");
        assert_eq!(guard.path(), candidate_for(tmp.path(), "sess_collide", 1));
        assert_ne!(guard.path(), first_candidate);
        let created = guard.path().to_path_buf();
        drop(guard);
        assert!(!created.exists(), "owned dir removed on drop");
        assert!(
            first_candidate.is_dir(),
            "pre-existing colliding dir must survive"
        );
    }

    #[test]
    fn gc_removes_only_stale_entries_in_both_roots() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path();
        let now = SystemTime::now();
        let stale = now - STALE_TTL - Duration::from_secs(60);
        let fresh = now - Duration::from_secs(60);
        let stale_new = temp_root(data_dir).join("oldnew");
        let fresh_new = temp_root(data_dir).join("freshnew");
        let stale_legacy = legacy_temp_root(data_dir).join("sess_old");
        let fresh_legacy = legacy_temp_root(data_dir).join("sess_fresh");
        for dir in [&stale_new, &fresh_new, &stale_legacy, &fresh_legacy] {
            fs::create_dir_all(dir).expect("mkdir");
        }
        fs::write(stale_new.join("junk.txt"), b"x").expect("junk");
        set_modified(&stale_new, stale);
        set_modified(&fresh_new, fresh);
        set_modified(&stale_legacy, stale);
        set_modified(&fresh_legacy, fresh);
        set_modified(&temp_root(data_dir), stale);
        let removed = gc_stale_at(data_dir, now);
        assert_eq!(removed, 2);
        assert!(!stale_new.exists());
        assert!(!stale_legacy.exists());
        assert!(fresh_new.is_dir());
        assert!(fresh_legacy.is_dir());
        assert!(temp_root(data_dir).is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn remove_path_unlinks_symlink_without_following_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path();
        let sentinel = tmp.path().join("sentinel");
        fs::create_dir_all(&sentinel).expect("sentinel dir");
        fs::write(sentinel.join("keep.txt"), b"keep").expect("sentinel file");
        let root = temp_root(data_dir);
        fs::create_dir_all(&root).expect("root");
        let link = root.join("linked");
        std::os::unix::fs::symlink(&sentinel, &link).expect("symlink");
        remove_path(&link).expect("unlink symlink");
        assert!(
            fs::symlink_metadata(&link).is_err(),
            "symlink itself removed"
        );
        assert!(
            sentinel.join("keep.txt").exists(),
            "symlink target untouched"
        );
    }
}
