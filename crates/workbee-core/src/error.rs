//! Structured error types for `workbee-core`.

use std::path::PathBuf;
use thiserror::Error;

/// Canonical error type returned by `workbee-core` operations.
#[derive(Debug, Error)]
pub enum CoreError {
    /// Failed to read or parse configuration.
    #[error("configuration error: {0}")]
    Config(String),

    /// Required home directory could not be determined.
    #[error("unable to determine user home directory")]
    MissingHomeDir,

    /// macOS `/Volumes/<Vol>` mountpoint is not mounted and policy is `fail`.
    #[error(
        "external volume mountpoint {volume} is not mounted for data_dir {requested_data_dir}; refusing to create directory on system disk"
    )]
    UnmountedVolume {
        volume: PathBuf,
        requested_data_dir: PathBuf,
    },

    /// Operation was denied by the active policy profile.
    #[error("policy denied ({profile}): {reason}")]
    PolicyDenied { profile: String, reason: String },

    /// Requested path matched a forbidden sensitive pattern (e.g. `.env*`, `.ssh`, `*secret*`, `*.pem`).
    #[error("sensitive path blocked: {path}")]
    SensitivePathBlocked { path: PathBuf },

    /// Requested path attempted directory traversal or escaped the allowed root.
    #[error("path escapes allowed root {root}: {path}")]
    PathOutsideRoot { root: PathBuf, path: PathBuf },

    /// Requested write path did not match any configured `scope_paths` glob.
    #[error("write path {path} is outside configured scope_paths")]
    OutsideScopePaths { path: PathBuf },

    /// Invalid glob pattern in `scope_paths`.
    #[error("invalid scope glob pattern '{pattern}': {source}")]
    InvalidScopeGlob {
        pattern: String,
        #[source]
        source: globset::Error,
    },

    /// Too many explicit skills requested.
    #[error("requested {requested} explicit skills, exceeding max_explicit_skills ({max})")]
    TooManySkills { requested: usize, max: usize },

    /// Invalid skill name (e.g. path traversal) or missing skill file.
    #[error("skill error for '{name}': {reason}")]
    Skill { name: String, reason: String },

    /// Shared v1 telemetry or transcript contract validation failed.
    #[error("invalid v1 contract: {0}")]
    InvalidContract(String),

    /// Opaque tracking tags failed validation (count, key shape, value length or control bytes).
    #[error("invalid tags: {0}")]
    InvalidTags(String),

    /// `bee_spawn.tasks[].outputSchema` is not a usable, bounded JSON Schema.
    #[error("invalid output schema: {0}")]
    InvalidOutputSchema(String),

    /// Underlying filesystem I/O error.
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// JSON serialization or deserialization error.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}
