//! Local UDS broker, controlled Agent Loop runtime, dual semaphore scheduler, RAM gate, and
//! worktree lifecycle manager.
//!
//! The public IPC contract lives in [`protocol`] so the ACP shim and the MCP server can depend on
//! this crate without reaching into daemon internals.

pub mod agent;
pub mod broker;
pub mod cache;
pub mod client;
pub mod error;
pub mod llm;
pub mod protocol;
pub mod runtime;
pub mod scheduler;
pub mod session;
pub mod worktree;

pub use agent::{AgentLoopConfig, AgentLoopRunner};
pub use broker::{
    Broker, BrokerBuilder, BrokerConfig, DEFAULT_CANCEL_GRACE, DEFAULT_SESSION_RETENTION,
    DEFAULT_WORKTREE_GC_INTERVAL, ENV_WORKBEE_RUNTIME_DIR,
};
pub use cache::{CacheEntry, CacheKey, ReadCache, SnapshotStamp};
pub use client::{BrokerClient, BrokerLauncher, BrokerSpawner, ProcessSpawner};
pub use error::BrokerError;
pub use llm::{
    ApiKeyProvider, ChatCompletion, ChatMessage, EnvApiKeyProvider, LlmClient, LlmClientConfig,
    LlmError, LlmUsage, ToolCall, ToolFunction, WORKBEE_LLM_API_KEY_ENV, WORKBEE_LLM_BASE_URL_ENV,
    WORKBEE_LLM_MODEL_ENV,
};
pub use protocol::{Request, Response, ServerFrame};
pub use runtime::{
    RuntimePaths, SINGLE_INSTANCE_LOCK_FILE_NAME, SOCKET_FILE_NAME, SingleInstanceLock,
};
pub use scheduler::{
    ExecPermit, FixedMemoryProbe, IoPermit, MemoryProbe, RamGate, Scheduler, SysinfoProbe,
};
pub use session::{DynSessionRunner, SessionMeter, SessionRunner, SessionTask, resolve_limits};
pub use worktree::{ManagedWorktree, WorktreeManager};

/// Default maximum concurrent LLM/MCP I/O operations across the swarm.
pub const DEFAULT_MAX_IO_CONCURRENCY: usize = 20;

/// Default maximum concurrent local heavy execution commands (`run_preset`).
pub const DEFAULT_MAX_EXEC_CONCURRENCY: usize = 3;

/// Default minimum free RAM ratio before throttling heavy execution permits.
pub const DEFAULT_MIN_FREE_RAM_RATIO: f64 = 0.20;

/// Maximum in-memory broker read cache budget (64 MiB, RAM-only).
pub const BROKER_READ_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
