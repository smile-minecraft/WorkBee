//! Local Unix Domain Socket resource broker, dual semaphore scheduler, RAM gate, and worktree lifecycle manager.

/// Default maximum concurrent LLM/MCP I/O operations across the swarm.
pub const DEFAULT_MAX_IO_CONCURRENCY: usize = 20;

/// Default maximum concurrent local heavy execution commands (`run_preset`).
pub const DEFAULT_MAX_EXEC_CONCURRENCY: usize = 3;

/// Default minimum free RAM ratio before throttling heavy execution permits.
pub const DEFAULT_MIN_FREE_RAM_RATIO: f64 = 0.20;

/// Maximum in-memory broker read cache budget (64 MiB, RAM-only).
pub const BROKER_READ_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
