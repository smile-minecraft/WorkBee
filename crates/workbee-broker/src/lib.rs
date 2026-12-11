//! Local UDS broker, controlled Agent Loop runtime, dual semaphore scheduler, RAM gate, and
//! worktree lifecycle manager.
//!
//! The public IPC contract lives in [`protocol`] so the ACP shim and the MCP server can depend on
//! this crate without reaching into daemon internals.

pub mod agent;
pub mod attachments;
pub mod broker;
pub mod cache;
pub mod client;
pub mod cost;
pub mod error;
pub mod llm;
pub mod protocol;
pub mod runtime;
pub mod scheduler;
pub mod session;
pub mod worktree;

pub use agent::confirmations::PublishConfirmations;
pub use agent::{AgentLoopConfig, AgentLoopRunner};
pub use attachments::AttachmentError;
pub use broker::{
    Broker, BrokerBuilder, BrokerConfig, DEFAULT_CANCEL_GRACE, DEFAULT_SESSION_RETENTION,
    DEFAULT_WORKTREE_GC_INTERVAL, ENV_WORKBEE_RUNTIME_DIR,
};
pub use cache::{CacheEntry, CacheKey, ReadCache, SnapshotStamp};
pub use client::{BrokerClient, BrokerLauncher, BrokerSpawner, ProcessSpawner, local_caller};
pub use error::BrokerError;
pub use llm::{
    ApiKeyFuture, ApiKeyProvider, ChatCompletion, ChatMessage, ImagePart, LlmClient,
    LlmClientConfig, LlmError, LlmUsage, ProbeReport, SourceApiKeyProvider, ToolCall, ToolFunction,
    WORKBEE_LLM_API_KEY_ENV,
};
pub use protocol::{ImageRef, Request, Response, ServerFrame};
pub use runtime::{
    RuntimePaths, SINGLE_INSTANCE_LOCK_FILE_NAME, SOCKET_FILE_NAME, SingleInstanceLock,
};
pub use scheduler::{
    ExecPermit, FixedMemoryProbe, IoPermit, MemoryProbe, RamGate, Scheduler, SysinfoProbe,
};
pub use session::{DynSessionRunner, SessionMeter, SessionRunner, SessionTask, resolve_limits};
pub use worktree::{
    GitCheckoutState, LinkedWorktree, ManagedWorktree, WorktreeManager, external_linked_worktree,
    inspect_git_checkout, linked_repo_root,
};

/// Default maximum concurrent LLM/MCP I/O operations across the swarm.
pub const DEFAULT_MAX_IO_CONCURRENCY: usize = 32;

/// Default maximum concurrent local heavy execution commands (`run_preset`).
pub const DEFAULT_MAX_EXEC_CONCURRENCY: usize = 8;

/// Default minimum free RAM ratio before throttling heavy execution permits.
pub const DEFAULT_MIN_FREE_RAM_RATIO: f64 = 0.20;

/// Maximum in-memory broker read cache budget (64 MiB, RAM-only).
pub const BROKER_READ_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
