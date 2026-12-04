//! Process-group (`process_group(0)`) lifecycle management, bounded stream capture,
//! and guaranteed `-pgid` `SIGKILL` cleanup on completion, timeout, cancellation, or drop.

use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

use crate::error::SandboxError;

/// Default maximum bytes captured per stream (`stdout` / `stderr`) to prevent memory exhaustion.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 1024 * 1024;

/// Final outcome of a sandboxed child process execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessRunResult {
    /// Exit code if the process exited normally; `None` if terminated by signal (including `SIGKILL`).
    pub exit_code: Option<i32>,
    /// Captured `stdout` bytes (bounded to `max_output_bytes`).
    pub stdout: Vec<u8>,
    /// Captured `stderr` bytes (bounded to `max_output_bytes`).
    pub stderr: Vec<u8>,
    /// Whether `stdout` exceeded `max_output_bytes` and was truncated.
    pub stdout_truncated: bool,
    /// Whether `stderr` exceeded `max_output_bytes` and was truncated.
    pub stderr_truncated: bool,
    /// `true` if the command hit its wall-clock timeout.
    pub timed_out: bool,
    /// `true` if the command was terminated due to [`CancellationToken`].
    pub cancelled: bool,
    /// Wall-clock duration of the execution.
    pub duration: Duration,
}

impl ProcessRunResult {
    /// Returns `true` if the process exited cleanly with status `0` and was neither timed out nor cancelled.
    pub fn success(&self) -> bool {
        !self.timed_out && !self.cancelled && self.exit_code == Some(0)
    }
}

/// Sends `SIGKILL` to the entire process group `-pgid`.
///
/// Refuses non-positive `pgid` values so the caller's own process group (`0`) or all processes (`-1`)
/// can never be targeted.
#[allow(unsafe_code)]
pub fn kill_process_group(pgid: i32) {
    if pgid <= 0 {
        return;
    }
    // SAFETY: `pgid` is strictly positive, so `-pgid` targets only the dedicated child process group
    // created via `process_group(0)`. `SIGKILL` cannot be caught or ignored; `ESRCH` if already dead
    // is harmless and ignored.
    let _ = unsafe { libc::kill(-pgid, libc::SIGKILL) };
}

/// Returns `true` if a process with `pid` currently exists (via `kill(pid, 0)`).
///
/// Returns `false` for `pid == 0`, out-of-range PIDs, or when `kill(pid, 0)` fails with `ESRCH`.
#[allow(unsafe_code)]
pub fn process_exists(pid: u32) -> bool {
    let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if raw_pid <= 0 {
        return false;
    }
    // SAFETY: `raw_pid` is strictly positive and signal `0` performs only existence/permission check
    // without delivering any signal.
    let rc = unsafe { libc::kill(raw_pid, 0) };
    if rc == 0 {
        return true;
    }
    let err = std::io::Error::last_os_error();
    err.raw_os_error() == Some(libc::EPERM)
}

/// RAII guard that ensures `-pgid` receives `SIGKILL` if the owning future is dropped mid-flight.
#[derive(Debug)]
struct ProcessGroupGuard {
    pgid: Option<i32>,
}

impl ProcessGroupGuard {
    fn new(pgid: i32) -> Self {
        Self { pgid: Some(pgid) }
    }

    fn kill_now(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            kill_process_group(pgid);
        }
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill_now();
    }
}

/// Spawns `cmd` in its own process group (`process_group(0)`), captures bounded `stdout`/`stderr`,
/// enforces `timeout` and `cancel`, and unconditionally kills `-pgid` and reaps the child.
pub async fn spawn_and_supervise(
    mut cmd: Command,
    program_label: &str,
    timeout: Duration,
    max_output_bytes: usize,
    cancel: CancellationToken,
) -> Result<ProcessRunResult, SandboxError> {
    let started = Instant::now();

    cmd.process_group(0)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let mut child: Child = cmd.spawn().map_err(|source| SandboxError::SpawnFailed {
        program: program_label.to_string(),
        source,
    })?;

    let raw_pid = child.id().ok_or_else(|| SandboxError::Io {
        context: "spawned child missing pid",
        source: std::io::Error::other("child exited before pid inspection"),
    })?;
    let pgid = i32::try_from(raw_pid).map_err(|_| SandboxError::Io {
        context: "child pid exceeds i32::MAX",
        source: std::io::Error::other("invalid pid"),
    })?;

    let mut guard = ProcessGroupGuard::new(pgid);

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_task = tokio::spawn(async move {
        match stdout_pipe {
            Some(pipe) => read_bounded(pipe, max_output_bytes).await,
            None => Ok((Vec::new(), false)),
        }
    });
    let stderr_task = tokio::spawn(async move {
        match stderr_pipe {
            Some(pipe) => read_bounded(pipe, max_output_bytes).await,
            None => Ok((Vec::new(), false)),
        }
    });

    let mut timed_out = false;
    let mut cancelled = false;

    let status = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            cancelled = true;
            guard.kill_now();
            child.wait().await.map_err(|source| SandboxError::Io {
                context: "wait after cancellation",
                source,
            })?
        }
        _ = tokio::time::sleep(timeout) => {
            timed_out = true;
            guard.kill_now();
            child.wait().await.map_err(|source| SandboxError::Io {
                context: "wait after timeout",
                source,
            })?
        }
        wait_res = child.wait() => {
            // Even after normal exit, kill the process group to eliminate any detached
            // background grandchildren left behind in the same pgid.
            guard.kill_now();
            wait_res.map_err(|source| SandboxError::Io {
                context: "wait on child",
                source,
            })?
        }
    };

    // Wait for pipe readers to finish after all members of `-pgid` are dead (EOF guaranteed).
    let (stdout, stdout_truncated) = match stdout_task.await {
        Ok(Ok(pair)) => pair,
        Ok(Err(source)) => {
            return Err(SandboxError::Io {
                context: "read child stdout",
                source,
            });
        }
        Err(join_err) => {
            return Err(SandboxError::Io {
                context: "join stdout reader task",
                source: std::io::Error::other(join_err.to_string()),
            });
        }
    };

    let (stderr, stderr_truncated) = match stderr_task.await {
        Ok(Ok(pair)) => pair,
        Ok(Err(source)) => {
            return Err(SandboxError::Io {
                context: "read child stderr",
                source,
            });
        }
        Err(join_err) => {
            return Err(SandboxError::Io {
                context: "join stderr reader task",
                source: std::io::Error::other(join_err.to_string()),
            });
        }
    };

    Ok(ProcessRunResult {
        exit_code: status.code(),
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
        timed_out,
        cancelled,
        duration: started.elapsed(),
    })
}

async fn read_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 8192];

    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        if out.len() < limit {
            let remaining = limit - out.len();
            let take = n.min(remaining);
            out.extend_from_slice(&buf[..take]);
            if take < n {
                truncated = true;
            }
        } else {
            truncated = true;
        }
    }

    Ok((out, truncated))
}
