//! Runtime IPC directory (`/tmp/workbee-<uid>/`) handling and the single-instance lock file.
//!
//! The runtime directory is deliberately independent of `data_dir`: Unix Domain Socket paths are
//! limited to 104 bytes on macOS and exFAT does not support sockets, so the socket never lives on
//! an external drive (`.project-doc/workbee-v1-spec.md` §8.2).

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use fs2::FileExt;

use workbee_core::StorageLayout;

use crate::error::BrokerError;

/// Permissions applied to the runtime directory (`0700`, user-only).
pub const RUNTIME_DIR_MODE: u32 = 0o700;

/// Permissions applied to the lock file (`0600`, user-only).
pub const LOCK_FILE_MODE: u32 = 0o600;

/// Canonical file names inside the runtime directory.
pub const SOCKET_FILE_NAME: &str = "broker.sock";
/// Single-instance lock file name inside the runtime directory.
pub const LOCK_FILE_NAME: &str = "broker.lock";
/// Alias kept for callers that spell out the lock's purpose.
pub const SINGLE_INSTANCE_LOCK_FILE_NAME: &str = LOCK_FILE_NAME;

/// Returns the real uid of the current process.
#[cfg(unix)]
pub fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// Runtime IPC directory and its well-known file names (`/tmp/workbee-<uid>/`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePaths {
    dir: PathBuf,
}

impl RuntimePaths {
    /// Uses an explicit runtime directory (tests, alternate prefixes).
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Uses the canonical `/tmp/workbee-<uid>/` directory.
    pub fn for_uid(uid: u32) -> Self {
        Self::new(StorageLayout::runtime_dir_for_uid(uid))
    }

    /// Uses the canonical `/tmp/workbee-<uid>/` directory of the current process.
    pub fn for_current_user() -> Self {
        Self::for_uid(current_uid())
    }

    /// Canonical file names inside the runtime directory.
    pub const FILES: [&'static str; 2] = [SOCKET_FILE_NAME, LOCK_FILE_NAME];

    /// Returns the runtime directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Returns `<runtime_dir>/broker.sock`.
    pub fn socket_path(&self) -> PathBuf {
        self.dir.join(SOCKET_FILE_NAME)
    }

    /// Returns `<runtime_dir>/broker.lock`.
    /// File where a daemon that failed before it could open its log writes the reason, so the
    /// client that launched it can report something better than a startup timeout.
    pub fn startup_error_path(&self) -> PathBuf {
        self.dir.join("broker-startup-error.txt")
    }

    pub fn lock_path(&self) -> PathBuf {
        self.dir.join(LOCK_FILE_NAME)
    }

    /// Creates the runtime directory with user-only permissions and tightens an existing directory.
    pub fn ensure_dir(&self) -> Result<(), BrokerError> {
        if !self.dir.exists() {
            std::fs::create_dir_all(&self.dir)
                .map_err(|source| BrokerError::io(&self.dir, source))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let metadata = std::fs::metadata(&self.dir)
                .map_err(|source| BrokerError::io(&self.dir, source))?;
            if !metadata.is_dir() {
                return Err(BrokerError::InvalidRequest(format!(
                    "runtime path {} is not a directory",
                    self.dir.display()
                )));
            }
            if metadata.permissions().mode() & 0o777 != RUNTIME_DIR_MODE {
                std::fs::set_permissions(
                    &self.dir,
                    std::fs::Permissions::from_mode(RUNTIME_DIR_MODE),
                )
                .map_err(|source| BrokerError::io(&self.dir, source))?;
            }
        }
        Ok(())
    }

    /// Returns `true` when a broker socket file is present on disk (it may be stale).
    pub fn socket_exists(&self) -> bool {
        std::fs::symlink_metadata(self.socket_path()).is_ok()
    }

    /// Removes the socket file if present, ignoring "already gone" races.
    pub fn remove_socket(&self) -> Result<(), BrokerError> {
        match std::fs::remove_file(self.socket_path()) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(BrokerError::io(self.socket_path(), source)),
        }
    }
}

/// Exclusive, non-blocking lock on `broker.lock` used to serialise broker spawn attempts.
///
/// The lock is advisory (`flock(2)`) and released automatically when dropped or when the process
/// exits, so a crashed shim can never wedge future spawns.
#[derive(Debug)]
pub struct SingleInstanceLock {
    file: File,
    path: PathBuf,
}

impl SingleInstanceLock {
    /// Tries to take the lock without blocking.
    ///
    /// Returns `Ok(None)` when another process currently holds it.
    pub fn try_acquire(path: impl Into<PathBuf>) -> Result<Option<Self>, BrokerError> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| BrokerError::io(parent, source))?;
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|source| BrokerError::io(&path, source))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            file.set_permissions(std::fs::Permissions::from_mode(LOCK_FILE_MODE))
                .map_err(|source| BrokerError::io(&path, source))?;
        }

        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(Self { file, path })),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(source) => Err(BrokerError::io(&path, source)),
        }
    }

    /// Returns the lock file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Explicitly releases the lock; dropping the value does the same.
    pub fn release(self) {
        let _ = self.file.unlock();
    }
}

impl Drop for SingleInstanceLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir_in;

    fn short_tempdir() -> std::io::Result<tempfile::TempDir> {
        match tempdir_in("/tmp") {
            Ok(dir) => Ok(dir),
            Err(_) => tempfile::tempdir(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn runtime_dir_is_user_only_and_socket_path_is_short() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = short_tempdir().expect("create runtime test dir");
        let runtime = RuntimePaths::new(tmp.path().join("runtime"));
        runtime.ensure_dir().expect("ensure runtime dir");

        let mode = std::fs::metadata(runtime.dir())
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, RUNTIME_DIR_MODE);
        assert_eq!(
            runtime.socket_path(),
            tmp.path().join("runtime/broker.sock")
        );
        assert_eq!(runtime.lock_path(), tmp.path().join("runtime/broker.lock"));
        assert!(runtime.socket_path().as_os_str().len() <= 104);
    }

    #[cfg(unix)]
    #[test]
    fn runtime_dir_tightens_loose_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = short_tempdir().expect("create runtime test dir");
        let dir = tmp.path().join("loose");
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).expect("chmod");

        RuntimePaths::new(&dir).ensure_dir().expect("ensure");
        let mode = std::fs::metadata(&dir)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, RUNTIME_DIR_MODE);
    }

    #[test]
    fn lock_is_exclusive_and_reacquirable_after_drop() {
        let tmp = short_tempdir().expect("create runtime test dir");
        let lock_path = tmp.path().join("broker.lock");

        let first = SingleInstanceLock::try_acquire(&lock_path)
            .expect("acquire first")
            .expect("lock must be free");
        assert!(
            SingleInstanceLock::try_acquire(&lock_path)
                .expect("acquire second")
                .is_none(),
            "second acquisition must observe the held lock"
        );

        drop(first);
        let again = SingleInstanceLock::try_acquire(&lock_path)
            .expect("acquire again")
            .expect("lock must be free after drop");
        again.release();
    }

    #[test]
    fn removing_a_missing_socket_is_not_an_error() {
        let tmp = short_tempdir().expect("create runtime test dir");
        let runtime = RuntimePaths::new(tmp.path().join("runtime"));
        runtime.ensure_dir().expect("ensure");
        runtime.remove_socket().expect("missing socket is fine");
        std::fs::write(runtime.socket_path(), b"stale").expect("write fake socket");
        assert!(runtime.socket_exists());
        runtime.remove_socket().expect("remove fake socket");
        assert!(!runtime.socket_exists());
    }
}
