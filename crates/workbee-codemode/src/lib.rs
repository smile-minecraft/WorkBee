//! Embedded QuickJS-NG (`rquickjs`) Code Mode execution engine, pre-flight validation, and MCP bridge.

/// Hard memory cap per `execute_code` sandbox context (16 MiB).
pub const SANDBOX_MEMORY_LIMIT_BYTES: usize = 16 * 1024 * 1024;

/// Hard script size limit accepted by pre-flight validation (16 KiB).
pub const MAX_SCRIPT_BYTES: usize = 16 * 1024;

/// Maximum host tool/MCP calls allowed within a single `execute_code` invocation.
pub const MAX_HOST_CALLS: usize = 12;

/// Maximum execution time per `execute_code` invocation in seconds.
pub const SANDBOX_TIMEOUT_SECS: u64 = 10;
