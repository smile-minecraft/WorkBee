//! Log destinations.
//!
//! Client modes log to stderr, which never shares a stream with ACP or MCP frames. The broker
//! daemon is started detached with stdio pointed at `/dev/null`, so it writes to a size-rotated
//! `<data_dir>/logs/broker.log` instead; without it, every daemon error and panic was lost.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

/// Installs the stderr subscriber used by every client mode and operator command.
pub fn init_stderr() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_writer(io::stderr)
        .try_init();
}

/// Installs the daemon subscriber writing to `path`, rotating at `max_bytes` into `<path>.1`.
///
/// `RUST_LOG` wins over `default_filter` (`[broker] log_level`). Also routes panics into the log.
pub fn init_file(path: &Path, max_bytes: u64, default_filter: &str) -> io::Result<()> {
    let log = RotatingLog::open(path, max_bytes)?;
    let filter = EnvFilter::try_from_default_env()
        .or_else(|_| EnvFilter::try_new(default_filter))
        .unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(log)
        .try_init();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!(panic = %info, "broker panicked");
        previous(info);
    }));
    Ok(())
}

/// Append-only log file that renames itself to `<path>.1` once it grows past `max_bytes`.
#[derive(Debug, Clone)]
pub struct RotatingLog {
    inner: Arc<Mutex<LogState>>,
}

#[derive(Debug)]
struct LogState {
    path: PathBuf,
    max_bytes: u64,
    file: File,
    written: u64,
}

impl RotatingLog {
    /// Opens (creating parents) and rotates first when the existing file is already too large.
    pub fn open(path: &Path, max_bytes: u64) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let max_bytes = max_bytes.max(64 * 1024);
        if std::fs::metadata(path).is_ok_and(|meta| meta.len() >= max_bytes) {
            std::fs::rename(path, backup_path(path))?;
        }
        let file = open_append(path)?;
        let written = file.metadata()?.len();
        Ok(Self {
            inner: Arc::new(Mutex::new(LogState {
                path: path.to_path_buf(),
                max_bytes,
                file,
                written,
            })),
        })
    }
}

fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

impl LogState {
    fn rotate(&mut self) -> io::Result<()> {
        self.file.flush()?;
        std::fs::rename(&self.path, backup_path(&self.path))?;
        self.file = open_append(&self.path)?;
        self.written = 0;
        Ok(())
    }
}

impl Write for RotatingLog {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.written + buf.len() as u64 > state.max_bytes && state.written > 0 {
            // A failed rotation must not stop logging; keep appending to the current file.
            let _ = state.rotate();
        }
        let written = state.file.write(buf)?;
        state.written += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .file
            .flush()
    }
}

impl<'a> MakeWriter<'a> for RotatingLog {
    type Writer = RotatingLog;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_rotates_into_a_single_backup() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("logs").join("broker.log");
        let mut log = RotatingLog::open(&path, 64 * 1024).expect("open");
        let line = vec![b'x'; 40 * 1024];
        log.write_all(&line).expect("first");
        log.write_all(&line).expect("second rotates");
        log.flush().expect("flush");
        assert_eq!(std::fs::metadata(&path).expect("current").len(), 40 * 1024);
        assert_eq!(
            std::fs::metadata(backup_path(&path)).expect("backup").len(),
            40 * 1024
        );
    }
}
