//! Structured error types for `workbee-sandbox`.

use std::path::PathBuf;

use thiserror::Error;
use workbee_core::{CoreError, PolicyProfile};

/// Canonical error type returned by `workbee-sandbox` operations.
#[derive(Debug, Error)]
pub enum SandboxError {
    /// Error propagated from `workbee-core` policy or path validation.
    #[error(transparent)]
    Core(#[from] CoreError),

    /// Requested preset is not permitted under the active preset allowlist.
    #[error("preset '{preset}' is denied under profile '{profile:?}'")]
    PresetDenied {
        profile: PolicyProfile,
        preset: String,
    },

    /// Requested preset modifies the workspace and is refused to a read-only worker.
    #[error("preset '{preset}' modifies the workspace and is forbidden in read-only mode")]
    MutatingPresetDenied { preset: String },

    /// Preset definition is empty, malformed, or attempts to invoke a shell.
    #[error("invalid preset '{0}': shell execution and shell metacharacters are forbidden")]
    InvalidPreset(String),

    /// Command argument failed defense-in-depth validation (e.g. traversal, symlink escape, dangerous flag).
    #[error("invalid command argument '{arg}': {reason}")]
    InvalidArgument { arg: String, reason: String },

    /// A preset's executable is not installed or not on `PATH`.
    #[error("preset '{preset}' cannot run: executable '{program}' was not found on PATH")]
    ExecutableNotFound { preset: String, program: String },

    /// Sandbox root or temporary directory path is invalid or contains unsafe characters.
    #[error("invalid sandbox {label} path {path}: {reason}")]
    InvalidSandboxPath {
        label: &'static str,
        path: PathBuf,
        reason: String,
    },

    /// Network isolation was strictly required but the host OS/kernel does not support it.
    #[error("OS network isolation is unavailable: {reason}")]
    NetworkIsolationUnavailable { reason: String },

    /// Current operating system is not supported by `workbee-sandbox`.
    #[error("unsupported sandbox platform: {0}")]
    UnsupportedPlatform(&'static str),

    /// Platform sandbox configuration (Seatbelt, Landlock, rlimit, cgroup) failed.
    #[error("platform sandbox setup failed: {0}")]
    PlatformSandbox(String),

    /// Failed to spawn the sandboxed child process.
    #[error("failed to spawn sandboxed process '{program}': {source}")]
    SpawnFailed {
        program: String,
        #[source]
        source: std::io::Error,
    },

    /// Generic I/O failure while communicating with or cleaning up a child process.
    #[error("sandbox I/O error ({context}): {source}")]
    Io {
        context: &'static str,
        #[source]
        source: std::io::Error,
    },
}
