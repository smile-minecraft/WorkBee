//! Structured error and pre-flight rejection types for `workbee-codemode`.

use serde::{Deserialize, Serialize};
use thiserror::Error;
use workbee_core::CoreError;

/// Category of a zero-side-effect pre-flight rejection.
///
/// Pre-flight rejections never consume a step from `max_steps`, but always increment
/// `RunTelemetry.codeMode.preflightRejects`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreflightRejectionKind {
    /// Script was empty or whitespace-only.
    EmptyScript,
    /// Script exceeded the 16 KiB byte limit.
    ScriptTooLarge {
        actual_bytes: usize,
        max_bytes: usize,
    },
    /// QuickJS `compile` rejected the script due to invalid JavaScript syntax.
    SyntaxError,
    /// Script referenced a forbidden dynamic escape or disallowed global/construct
    /// (e.g. `globalThis[...]`, `Function(...)`, `eval`, `constructor`, dynamic `tools[...]`).
    ForbiddenConstruct,
    /// Script invoked a `tools.*` or `mcp.<server>.<tool>` symbol that is not registered.
    UnknownTool,
    /// Script invoked a tool that exists but is forbidden under the active `PolicyProfile`.
    ProfileDenied,
}

/// Detailed pre-flight rejection returned before any sandbox execution or host side effect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightRejection {
    /// Machine-readable rejection category.
    pub kind: PreflightRejectionKind,
    /// Human-readable explanation suitable for feeding back to the model.
    pub message: String,
    /// 1-based line number in the original script, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// Offending tool or identifier symbol, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Always `false`: callers must not decrement `max_steps` for pre-flight rejections.
    pub consumes_step: bool,
}

impl PreflightRejection {
    /// Constructs a new rejection with `consumes_step = false`.
    pub fn new(
        kind: PreflightRejectionKind,
        message: impl Into<String>,
        line: Option<usize>,
        symbol: Option<String>,
    ) -> Self {
        Self {
            kind,
            message: message.into(),
            line,
            symbol,
            consumes_step: false,
        }
    }
}

/// Canonical error type returned by `workbee-codemode` operations.
#[derive(Debug, Error)]
pub enum CodeModeError {
    /// Zero-side-effect pre-flight rejected the script prior to execution.
    #[error("pre-flight rejected ({kind:?}): {message}", kind = .0.kind, message = .0.message)]
    PreflightRejected(PreflightRejection),

    /// QuickJS sandbox exceeded its hard memory cap (16 MiB).
    #[error("sandbox memory limit exceeded ({limit_bytes} bytes): {detail}")]
    MemoryLimitExceeded { limit_bytes: usize, detail: String },

    /// QuickJS sandbox or an awaited host call exceeded the wall-clock timeout (10 s).
    #[error("sandbox execution timed out after {timeout_secs}s")]
    Timeout { timeout_secs: u64 },

    /// Execution was cancelled via the external `CancellationToken`.
    #[error("sandbox execution cancelled")]
    Cancelled,

    /// Script attempted more than `max_host_calls` host tool / MCP invocations in one turn.
    #[error("host call limit exceeded (max {max_calls} calls per execute_code)")]
    HostCallLimitExceeded { max_calls: usize },

    /// Rust host-layer policy engine denied the tool call (second line of defense).
    #[error("policy denied for '{tool}': {reason}")]
    PolicyDenied { tool: String, reason: String },

    /// `tools.runPreset` named a preset outside the profile allowlist. Unlike
    /// [`Self::PolicyDenied`] this crosses no security boundary: the model guessed a name and can
    /// retry with one from `allowed`.
    #[error(
        "tools.runPreset: preset '{preset}' is not allowed for the {profile} profile; allowed presets: {allowed}"
    )]
    PresetNotAllowed {
        preset: String,
        profile: String,
        allowed: String,
    },

    /// A host tool callback returned an execution error.
    #[error("host tool '{tool}' failed: {message}")]
    HostToolError { tool: String, message: String },

    /// Unhandled JavaScript exception thrown during script execution.
    #[error("JavaScript exception: {0}")]
    JsException(String),

    /// Failed to initialize the embedded QuickJS runtime or context.
    #[error("sandbox runtime initialization failed: {0}")]
    RuntimeInit(String),

    /// Downstream MCP bridge error.
    #[error("downstream MCP error: {0}")]
    Mcp(String),

    /// Underlying `workbee-core` error (e.g. spill file I/O).
    #[error(transparent)]
    Core(#[from] CoreError),
}

impl CodeModeError {
    /// Returns `false` for pre-flight rejections (which must not consume `max_steps`),
    /// and `true` for all execution-phase failures.
    pub fn consumes_step(&self) -> bool {
        !matches!(self, Self::PreflightRejected(_))
    }
}
