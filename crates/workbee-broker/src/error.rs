//! Structured errors returned by the broker, its client, and its protocol layer.

use std::path::PathBuf;
use std::time::Duration;

use thiserror::Error;

use workbee_core::CoreError;

/// Errors raised by broker startup, scheduling, session management, and IPC.
#[derive(Debug, Error)]
pub enum BrokerError {
    /// Another broker already owns the single-instance lock.
    #[error("another workbee broker is already running")]
    AlreadyRunning,

    /// No broker is listening on the expected endpoint.
    #[error("no workbee broker is running")]
    NotRunning,

    /// Broker startup did not become reachable within the configured budget.
    #[error("broker did not become reachable within {0:?}")]
    StartupTimeout(Duration),

    /// The injected spawner failed to launch the daemon.
    #[error("failed to spawn workbee broker: {0}")]
    SpawnFailed(String),

    /// A peer violated the line-delimited JSON protocol.
    #[error("protocol error: {0}")]
    Protocol(String),

    /// The requested operation is invalid for the current broker state.
    #[error("invalid request: {0}")]
    InvalidRequest(String),

    /// A session id was not known to this broker instance.
    #[error("session not found: {0}")]
    SessionNotFound(String),

    /// The broker refuses to admit more sessions until existing ones finish.
    #[error("broker session table is full ({capacity} sessions retained)")]
    SessionTableFull { capacity: usize },

    /// More explicit skills were requested than `rules.max_explicit_skills` allows.
    #[error("requested {requested} explicit skills, exceeding max_explicit_skills ({max})")]
    TooManySkills { requested: usize, max: usize },

    /// No session runner was configured on this broker instance.
    #[error("session runner is not configured: set [llm] base_url in config.toml")]
    RunnerUnavailable,

    /// `[limits] daily_token_budget` is spent for today (UTC), counting an estimate for the bees
    /// still running.
    #[error(
        "daily token budget exhausted: {used} tokens used today (UTC) plus about {reserved} \
         estimated for {running} running bee(s) and this one, of {budget}"
    )]
    BudgetExhausted {
        used: u64,
        reserved: u64,
        running: usize,
        budget: u64,
    },

    /// `shutdown` without `force` while sessions are still active.
    #[error("{0} session(s) still active; retry with force to cancel them")]
    SessionsActive(usize),

    /// A git worktree operation failed.
    #[error("git worktree error: {0}")]
    Worktree(String),

    /// A session runner task panicked.
    #[error("session runner panicked: {0}")]
    RunnerPanic(String),

    /// Background tasks could not be joined.
    #[error("background task failed: {0}")]
    TaskJoin(String),

    /// A core policy, storage, or contract operation failed.
    #[error(transparent)]
    Core(#[from] CoreError),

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

impl BrokerError {
    /// Builds a [`BrokerError::Io`] from a path and source error.
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }

    /// Returns the stable protocol error code reported to IPC peers.
    pub fn protocol_code(&self) -> &'static str {
        use crate::protocol::error_code as code;
        match self {
            Self::AlreadyRunning => code::ALREADY_RUNNING,
            Self::NotRunning => code::NOT_RUNNING,
            Self::StartupTimeout(_) => code::STARTUP_TIMEOUT,
            Self::SpawnFailed(_) => code::SPAWN_FAILED,
            Self::Protocol(_) => code::INVALID_REQUEST,
            Self::InvalidRequest(_) => code::INVALID_REQUEST,
            Self::SessionNotFound(_) => code::SESSION_NOT_FOUND,
            Self::SessionTableFull { .. } => code::SESSION_TABLE_FULL,
            Self::TooManySkills { .. } => code::TOO_MANY_SKILLS,
            Self::RunnerUnavailable => code::RUNNER_UNAVAILABLE,
            Self::BudgetExhausted { .. } => code::BUDGET_EXHAUSTED,
            Self::SessionsActive(_) => code::SESSIONS_ACTIVE,
            Self::Worktree(_) => code::WORKTREE,
            Self::RunnerPanic(_) => code::RUNNER_PANIC,
            Self::TaskJoin(_) => code::INTERNAL,
            Self::Core(CoreError::PolicyDenied { .. })
            | Self::Core(CoreError::PathOutsideRoot { .. })
            | Self::Core(CoreError::OutsideScopePaths { .. })
            | Self::Core(CoreError::SensitivePathBlocked { .. }) => code::POLICY_DENIED,
            Self::Core(_) => code::INTERNAL,
            Self::Io { .. } => code::INTERNAL,
            Self::Json(_) => code::INVALID_REQUEST,
        }
    }
}
