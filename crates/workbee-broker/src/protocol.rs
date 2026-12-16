//! Line-delimited JSON IPC contract shared by the broker daemon, the ACP stdio shim,
//! and the Orchestrator MCP server.
//!
//! Wire shape (one JSON object per line):
//!
//! ```text
//! client -> broker: {"id":1,"protocolVersion":1,"method":"spawn_session","params":{...}}
//! broker -> client: {"id":1,"protocolVersion":1,"ok":true,"result":{...}}
//! broker -> client: {"protocolVersion":1,"type":"sessionUpdate","sessionId":"sess_..."}
//! ```
//!
//! Every request, response, and pushed event carries [`PROTOCOL_VERSION`]. Field names are
//! `camelCase` and mirror the `bee_spawn` / `bee_status` / `bee_cancel` / `bee_broker_info`
//! contracts in `.project-doc/workbee-v1-spec.md` §3.2 so the MCP layer can forward them verbatim.

use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::de::{self, DeserializeOwned};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use workbee_core::{PolicyProfile, StopReason, Tags, TokenMetrics, format_blake3_hash};

use crate::error::BrokerError;

pub use crate::cost::BatchSpend;
pub use crate::llm::aimd::AimdBucketStatus;

/// Version of the broker IPC contract. Bumped on any breaking wire change.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum accepted line length for a single IPC frame (1 MiB).
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// Maximum characters of tool arguments, tool output, or model text carried by one event.
///
/// A sandboxed `execute_code` result can be megabytes; structured events carry a bounded preview
/// and the full text stays in the transcript, so one event can never approach
/// [`MAX_FRAME_BYTES`] on its own.
pub const MAX_PREVIEW_CHARS: usize = 480;

/// Canonical method names accepted by the broker.
pub mod method {
    /// Start one session and return its id immediately (non-blocking).
    pub const SPAWN_SESSION: &str = "spawn_session";
    /// Read session states, optionally waiting for them to settle.
    pub const GET_STATUS: &str = "get_status";
    /// Cancel sessions, optionally removing their worktrees.
    pub const CANCEL_SESSION: &str = "cancel_session";
    /// Subscribe the current connection to session lifecycle events.
    pub const SUBSCRIBE_EVENTS: &str = "subscribe_events";
    /// Read-only broker and host capacity snapshot.
    pub const BROKER_INFO: &str = "broker_info";
    /// Every retained session, for operator views (`workbee status`, `workbee ps`).
    pub const LIST_SESSIONS: &str = "list_sessions";
    /// Stop the daemon. Refused while sessions are active unless `force` is set.
    pub const SHUTDOWN: &str = "shutdown";
    /// Answer a [`Event::PublishPrConfirmationRequested`] confirmation ask.
    pub const RESPOND_PUBLISH_PR_CONFIRMATION: &str = "respond_publish_pr_confirmation";
}

/// Stable protocol error codes reported to IPC peers.
pub mod error_code {
    pub const INVALID_REQUEST: &str = "invalid_request";
    pub const UNKNOWN_METHOD: &str = "unknown_method";
    pub const PROTOCOL_VERSION_MISMATCH: &str = "protocol_version_mismatch";
    pub const ALREADY_RUNNING: &str = "already_running";
    pub const NOT_RUNNING: &str = "not_running";
    pub const STARTUP_TIMEOUT: &str = "startup_timeout";
    pub const SPAWN_FAILED: &str = "spawn_failed";
    pub const SESSION_NOT_FOUND: &str = "session_not_found";
    pub const SESSION_TABLE_FULL: &str = "session_table_full";
    pub const TOO_MANY_SKILLS: &str = "too_many_skills";
    pub const RUNNER_UNAVAILABLE: &str = "runner_unavailable";
    pub const RUNNER_PANIC: &str = "runner_panic";
    pub const WORKTREE: &str = "worktree_error";
    pub const POLICY_DENIED: &str = "policy_denied";
    pub const BUDGET_EXHAUSTED: &str = "budget_exhausted";
    pub const SESSIONS_ACTIVE: &str = "sessions_active";
    pub const INTERNAL: &str = "internal_error";
}

/// Request envelope: `{ id, protocolVersion, method, params }`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    /// Client-chosen correlation id echoed by the matching [`Response`].
    pub id: u64,
    /// Protocol version the client speaks.
    pub protocol_version: u32,
    /// Typed request body, flattened into `method` + `params`.
    #[serde(flatten)]
    pub body: RequestBody,
}

impl Request {
    /// Builds a request at the current [`PROTOCOL_VERSION`].
    pub fn new(id: u64, body: RequestBody) -> Self {
        Self {
            id,
            protocol_version: PROTOCOL_VERSION,
            body,
        }
    }

    /// Returns the canonical method name for this request.
    pub fn method(&self) -> &'static str {
        self.body.method()
    }
}

impl<'de> Deserialize<'de> for Request {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Raw {
            id: u64,
            protocol_version: u32,
            method: String,
            #[serde(default)]
            params: Value,
        }

        let raw = Raw::deserialize(deserializer)?;
        let body = RequestBody::from_method(&raw.method, raw.params).map_err(de::Error::custom)?;
        Ok(Self {
            id: raw.id,
            protocol_version: raw.protocol_version,
            body,
        })
    }
}

/// Typed request payloads keyed by [`method`] name.
#[derive(Debug, Clone, PartialEq)]
pub enum RequestBody {
    /// [`method::SPAWN_SESSION`]
    SpawnSession(Box<SpawnSessionParams>),
    /// [`method::GET_STATUS`]
    GetStatus(GetStatusParams),
    /// [`method::CANCEL_SESSION`]
    CancelSession(CancelSessionParams),
    /// [`method::SUBSCRIBE_EVENTS`]
    SubscribeEvents(SubscribeEventsParams),
    /// [`method::BROKER_INFO`]
    BrokerInfo(BrokerInfoParams),
    /// [`method::LIST_SESSIONS`]
    ListSessions(ListSessionsParams),
    /// [`method::SHUTDOWN`]
    Shutdown(ShutdownParams),
    /// [`method::RESPOND_PUBLISH_PR_CONFIRMATION`]
    RespondPublishPrConfirmation(RespondPublishPrConfirmationParams),
}

impl RequestBody {
    /// Returns the canonical method name.
    pub fn method(&self) -> &'static str {
        match self {
            Self::SpawnSession(_) => method::SPAWN_SESSION,
            Self::GetStatus(_) => method::GET_STATUS,
            Self::CancelSession(_) => method::CANCEL_SESSION,
            Self::SubscribeEvents(_) => method::SUBSCRIBE_EVENTS,
            Self::BrokerInfo(_) => method::BROKER_INFO,
            Self::ListSessions(_) => method::LIST_SESSIONS,
            Self::Shutdown(_) => method::SHUTDOWN,
            Self::RespondPublishPrConfirmation(_) => method::RESPOND_PUBLISH_PR_CONFIRMATION,
        }
    }

    /// Serializes the typed params into a JSON object.
    pub fn params(&self) -> Result<Value, BrokerError> {
        let value = match self {
            Self::SpawnSession(params) => serde_json::to_value(params)?,
            Self::GetStatus(params) => serde_json::to_value(params)?,
            Self::CancelSession(params) => serde_json::to_value(params)?,
            Self::SubscribeEvents(params) => serde_json::to_value(params)?,
            Self::BrokerInfo(params) => serde_json::to_value(params)?,
            Self::ListSessions(params) => serde_json::to_value(params)?,
            Self::Shutdown(params) => serde_json::to_value(params)?,
            Self::RespondPublishPrConfirmation(params) => serde_json::to_value(params)?,
        };
        Ok(value)
    }

    /// Parses `params` for `method_name`, rejecting unknown methods.
    pub fn from_method(method_name: &str, params: Value) -> Result<Self, BrokerError> {
        let parsed = match method_name {
            method::SPAWN_SESSION => {
                Self::SpawnSession(Box::new(serde_json::from_value(params).map_err(|err| {
                    BrokerError::Protocol(format!("invalid params for {method_name}: {err}"))
                })?))
            }
            method::GET_STATUS => {
                Self::GetStatus(serde_json::from_value(params).map_err(|err| {
                    BrokerError::Protocol(format!("invalid params for {method_name}: {err}"))
                })?)
            }
            method::CANCEL_SESSION => {
                Self::CancelSession(serde_json::from_value(params).map_err(|err| {
                    BrokerError::Protocol(format!("invalid params for {method_name}: {err}"))
                })?)
            }
            method::SUBSCRIBE_EVENTS => {
                Self::SubscribeEvents(serde_json::from_value(params).map_err(|err| {
                    BrokerError::Protocol(format!("invalid params for {method_name}: {err}"))
                })?)
            }
            method::BROKER_INFO => {
                Self::BrokerInfo(serde_json::from_value(params).map_err(|err| {
                    BrokerError::Protocol(format!("invalid params for {method_name}: {err}"))
                })?)
            }
            method::LIST_SESSIONS => {
                Self::ListSessions(serde_json::from_value(params).map_err(|err| {
                    BrokerError::Protocol(format!("invalid params for {method_name}: {err}"))
                })?)
            }
            method::SHUTDOWN => Self::Shutdown(serde_json::from_value(params).map_err(|err| {
                BrokerError::Protocol(format!("invalid params for {method_name}: {err}"))
            })?),
            method::RESPOND_PUBLISH_PR_CONFIRMATION => {
                Self::RespondPublishPrConfirmation(serde_json::from_value(params).map_err(
                    |err| BrokerError::Protocol(format!("invalid params for {method_name}: {err}")),
                )?)
            }
            other => {
                return Err(BrokerError::Protocol(format!("unknown method '{other}'")));
            }
        };
        Ok(parsed)
    }
}

impl Serialize for RequestBody {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let params = self.params().map_err(serde::ser::Error::custom)?;
        let mut state = serializer.serialize_struct("RequestBody", 2)?;
        state.serialize_field("method", self.method())?;
        state.serialize_field("params", &params)?;
        state.end()
    }
}

/// Response envelope: `{ id, protocolVersion, ok, result | error }`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Response {
    /// Correlation id copied from the [`Request`].
    pub id: u64,
    /// Protocol version the broker speaks.
    pub protocol_version: u32,
    /// `true` when `result` is present.
    pub ok: bool,
    /// Serialized success payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// Serialized failure payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ProtocolError>,
}

impl Response {
    /// Builds a success response carrying `result` (response id is patched by the caller).
    pub fn success(id: u64, result: impl Serialize) -> Result<Self, BrokerError> {
        Ok(Self {
            id,
            protocol_version: PROTOCOL_VERSION,
            ok: true,
            result: Some(serde_json::to_value(result)?),
            error: None,
        })
    }

    /// Builds a failure response from a [`BrokerError`].
    pub fn failure(id: u64, error: &BrokerError) -> Self {
        Self {
            id,
            protocol_version: PROTOCOL_VERSION,
            ok: false,
            result: None,
            error: Some(ProtocolError {
                code: error.protocol_code().to_string(),
                message: error.to_string(),
            }),
        }
    }

    /// Builds a failure response from a raw protocol code and message.
    pub fn protocol_failure(id: u64, code: &str, message: impl Into<String>) -> Self {
        Self {
            id,
            protocol_version: PROTOCOL_VERSION,
            ok: false,
            result: None,
            error: Some(ProtocolError {
                code: code.to_string(),
                message: message.into(),
            }),
        }
    }

    /// Deserializes the success payload into `T`, propagating protocol failures.
    pub fn into_result<T: DeserializeOwned>(self) -> Result<T, BrokerError> {
        if !self.ok {
            let error = self.error.unwrap_or(ProtocolError {
                code: error_code::INTERNAL.to_string(),
                message: "broker returned an unspecified error".to_string(),
            });
            return Err(BrokerError::InvalidRequest(format!(
                "{}: {}",
                error.code, error.message
            )));
        }
        let result = self
            .result
            .ok_or_else(|| BrokerError::Protocol("success response without result".to_string()))?;
        serde_json::from_value(result).map_err(BrokerError::from)
    }
}

/// Machine-readable failure payload carried by [`Response::error`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolError {
    /// One of [`error_code`].
    pub code: String,
    /// Human-readable message without secrets.
    pub message: String,
}

/// Server-pushed frame `{ protocolVersion, type, ... }`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventFrame {
    /// Protocol version the broker speaks.
    pub protocol_version: u32,
    /// Event payload, internally tagged by `type`.
    #[serde(flatten)]
    pub event: Event,
}

impl EventFrame {
    /// Wraps `event` at the current protocol version.
    pub fn new(event: Event) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            event,
        }
    }
}

pub use workbee_codemode::{SandboxActionEvent, SandboxActionKind, SandboxActionPhase};

/// Session lifecycle events streamed to subscribers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Event {
    /// A session changed state (`queued` -> `running` -> `finished`).
    SessionUpdate(Box<SessionStatus>),
    /// One Agent Loop step produced progress for ACP/MCP consumers.
    AgentProgress(Box<AgentProgress>),
    /// A meta-tool call started; clients render it as a live tool card.
    ToolCallStarted(Box<ToolCallStarted>),
    /// A meta-tool call settled, successfully or not.
    ToolCallFinished(Box<ToolCallFinished>),
    /// The model produced reasoning or an intermediate message during a step.
    AgentThought(Box<AgentThought>),
    /// A side-channel action inside `execute_code`, rendered as a child tool card.
    SandboxAction(Box<BrokerSandboxAction>),
    /// Cumulative token usage and context fill after one LLM response.
    UsageUpdate(Box<TokenUsageUpdate>),
    /// The broker is shutting down; subscribers should reconnect or spawn a new broker.
    BrokerShutdown(BrokerShutdown),
    /// An ACP `editor` bee finished every local precheck for `tools.publishPr` and now waits
    /// for the owning ACP client to approve the push/PR before anything is sent.
    PublishPrConfirmationRequested(Box<PublishPrConfirmationRequest>),
}

impl Event {
    /// Session this event belongs to, or `None` for broker-wide events.
    ///
    /// Subscribers filter pushed frames by session; keeping the session lookup in one place means a
    /// new event variant can never be silently broadcast to every subscriber.
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::SessionUpdate(status) => Some(&status.session_id),
            Self::AgentProgress(progress) => Some(&progress.session_id),
            Self::ToolCallStarted(started) => Some(&started.session_id),
            Self::ToolCallFinished(finished) => Some(&finished.session_id),
            Self::AgentThought(thought) => Some(&thought.session_id),
            Self::SandboxAction(action) => Some(&action.session_id),
            Self::UsageUpdate(usage) => Some(&usage.session_id),
            Self::PublishPrConfirmationRequested(request) => Some(&request.session_id),
            Self::BrokerShutdown(_) => None,
        }
    }
}

/// Confirmation ask broadcast when an ACP `editor` bee is about to publish (see
/// `[acp] confirm_publish_pr`).
///
/// The broker has already passed every local precheck (scope, protected branch, sensitive
/// paths, commit message); the owning ACP client turns this into an ACP
/// `session/request_permission` and answers through
/// [`method::RESPOND_PUBLISH_PR_CONFIRMATION`]. Any failure to answer within `timeout_secs`
/// fails closed: nothing is pushed and no PR is created.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishPrConfirmationRequest {
    /// Session the publish belongs to.
    pub session_id: String,
    /// Correlation id echoed back in the confirmation response.
    pub confirmation_id: String,
    /// Feature branch that would be pushed.
    pub branch_name: String,
    /// Number of changed files in the pending commit.
    pub changed_file_count: usize,
    /// First line of the commit message that would be created.
    pub commit_message_title: String,
    /// Title of the PR that would be opened.
    pub pr_title: String,
    /// Seconds the broker waits for the answer before failing closed.
    pub timeout_secs: u64,
}

/// Answer to a [`PublishPrConfirmationRequest`]; `approved: false` never pushes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RespondPublishPrConfirmationParams {
    /// Correlation id from the confirmation request.
    pub confirmation_id: String,
    /// Whether the user approved pushing and opening the PR.
    pub approved: bool,
}

/// Per-step Agent Loop progress pushed through the broker event channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProgress {
    /// Session the step belongs to.
    pub session_id: String,
    /// Telemetry run id generated at session start.
    pub run_id: String,
    /// Tool steps completed when the event was produced (`0` before the first one settles).
    pub step: u32,
    /// Stable phase name (`llm_request`, `tool_result`, `compaction`, `finished`).
    pub phase: String,
    /// Short, secret-free progress message.
    pub message: String,
    /// Set only on the terminal event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
}

/// Payload of [`Event::ToolCallStarted`].
///
/// Emitted before a meta-tool runs so a client can open a tool card immediately instead of
/// waiting for the result. Arguments are a bounded preview, never the full payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallStarted {
    /// Session the call belongs to.
    pub session_id: String,
    /// Telemetry run id generated at session start.
    pub run_id: String,
    /// Tool steps completed when the call was issued (`0` for a session's first call).
    pub step: u32,
    /// Provider tool call id, stable across the matching [`ToolCallFinished`].
    pub call_id: String,
    /// Meta-tool name (`search_tools` or `execute_code`).
    pub tool_name: String,
    /// JSON arguments preview, truncated to [`MAX_PREVIEW_CHARS`].
    pub arguments: String,
    /// Set when `arguments` is a prefix of the real arguments.
    pub truncated: bool,
}

/// Payload of [`Event::ToolCallFinished`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallFinished {
    /// Session the call belongs to.
    pub session_id: String,
    /// Telemetry run id generated at session start.
    pub run_id: String,
    /// Tool steps completed when the call settled; matches the [`ToolCallStarted`] step.
    pub step: u32,
    /// Provider tool call id copied from the matching [`ToolCallStarted`].
    pub call_id: String,
    /// Meta-tool name (`search_tools` or `execute_code`).
    pub tool_name: String,
    /// Whether the call produced a result or failed.
    pub status: ToolCallOutcome,
    /// Output preview on success, truncated to [`MAX_PREVIEW_CHARS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// Failure message (policy denial, rejection, cancellation, tool error).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Set when `output` or `error` is a prefix of the real text.
    pub truncated: bool,
    /// Number of read-only sandbox host calls observed while this meta-tool ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_calls: Option<u32>,
    /// Number of successful file-changing sandbox host calls (edit, delete, move).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_files: Option<u32>,
    /// Number of sandbox commands executed, successful or not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commands: Option<u32>,
}

/// Terminal status of one meta-tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallOutcome {
    /// The tool ran and produced a result.
    Completed,
    /// The tool was denied, rejected, cancelled, or raised an error.
    Failed,
}

/// Wraps one sandbox action with the session context required for broker filtering.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrokerSandboxAction {
    pub session_id: String,
    pub run_id: String,
    /// Call id of the outer `execute_code` meta-tool.
    pub parent_call_id: String,
    /// Absolute workspace root used to resolve relative action paths.
    pub workspace_root: PathBuf,
    pub action: workbee_codemode::SandboxActionEvent,
}

/// Payload of [`Event::AgentThought`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentThought {
    /// Session the text belongs to.
    pub session_id: String,
    /// Telemetry run id generated at session start.
    pub run_id: String,
    /// Tool steps completed when the text was produced.
    pub step: u32,
    /// Short source label (`reasoning`, `intermediate_text`).
    pub phase: String,
    /// Thinking or intermediate model text, truncated to [`MAX_PREVIEW_CHARS`].
    pub text: String,
    /// Set when `text` is a prefix of the real text.
    pub truncated: bool,
}

/// Payload of [`Event::UsageUpdate`]; mirrors one ACP v1 `UsageUpdate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsageUpdate {
    /// Session the usage belongs to.
    pub session_id: String,
    /// Tool steps completed when the response arrived.
    pub step: u32,
    /// Prompt tokens of this response.
    pub input_tokens: u64,
    /// Prompt tokens served from cache.
    pub cache_read_tokens: u64,
    /// Prompt tokens written into cache.
    pub cache_write_tokens: u64,
    /// Completion tokens of this response.
    pub output_tokens: u64,
    /// `input_tokens + output_tokens` for this response.
    pub total_tokens: u64,
    /// Tokens currently in context.
    pub context_used_tokens: u64,
    /// Configured context ceiling in tokens.
    pub context_size_tokens: u64,
}

/// Payload of [`Event::BrokerShutdown`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrokerShutdown {
    /// Why the broker exited.
    pub reason: ShutdownReason,
}

/// Reasons the broker stops accepting requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShutdownReason {
    /// No active sessions and no connected clients for `idle_timeout`.
    Idle,
    /// An operator (`SIGTERM`/`SIGINT` handler) asked the broker to stop.
    Signal,
    /// A fatal broker error.
    Error,
}

/// Frame a server may push to a client.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum ServerFrame {
    /// Direct response to a [`Request`].
    Response(Response),
    /// Asynchronous push event.
    Event(EventFrame),
}

/// Parameters of [`method::SPAWN_SESSION`]; mirrors one `bee_spawn.tasks[]` entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpawnSessionParams {
    /// Task definition.
    pub task: SpawnTask,
}

/// Content-addressed reference to one accepted inline image.
///
/// Only a digest and metadata cross IPC; the bytes stay in the broker's attachment directory.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImageRef {
    /// Lowercase SHA-256 hex digest of the decoded bytes.
    pub sha256: String,
    /// Accepted image MIME type.
    pub mime: String,
    /// Decoded byte count.
    pub bytes: usize,
}

/// One session request. Mirrors the `bee_spawn` task object in the v1 spec.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpawnTask {
    /// Optional SmileWork project id forwarded to telemetry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Optional SmileWork work id forwarded to telemetry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    /// Absolute repository root the session operates on.
    pub cwd: PathBuf,
    /// Unified permission switch: `true` keeps the workspace read-only (no writes, no
    /// worktree, no publish), `false` runs the full read-write loop. Absent and unpaired with
    /// `profile` means fail-closed read-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    /// Deprecated alias of `read_only`; `scout`/`verifier` mean read-only, `editor` means
    /// read-write. Naming both with contradictory values is an `invalid_request`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<PolicyProfile>,
    /// Glob allowlist restricting editor writes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope_paths: Vec<String>,
    /// Task objective handed to the agent loop.
    pub prompt: String,
    /// Inline images accepted by an ACP client, staged under the broker's data directory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageRef>,
    /// Optional model override resolved by the agent loop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Explicit skills injected into the dynamic tail.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    /// Acceptance criteria injected into the dynamic `User #1` tail.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acceptance: Vec<String>,
    /// Whether an `editor` session runs inside an isolated git worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_worktree: Option<bool>,
    /// Whether the worktree survives session completion for `verify_run`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_worktree: Option<bool>,
    /// Requested step ceiling, clamped to the profile ceiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps: Option<u32>,
    /// Requested wall-clock timeout, clamped to `limits.default_timeout_secs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Requested context budget, clamped to `limits.max_context_tokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_context_tokens: Option<usize>,
    /// Optional git branch name; derived from ids when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_name: Option<String>,
    /// Opaque orchestration tags forwarded verbatim to telemetry and `bee_status`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tags: Tags,
    /// Batch id grouping related bees; the broker generates one when the caller omits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    /// Who asked for this session. Filled by the ACP agent, the MCP server or the CLI, never by
    /// the model, so operators can see which orchestrator a bee works for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<CallerInfo>,
    /// Optional per-session instructions supplied by an ACP client (`systemPrompt`), injected
    /// into the dynamic task tail so the shared frozen prefix stays stable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt_append: Option<String>,
    /// Additional workspace roots permitted for read-only access (e.g. ACP `additionalDirectories`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_directories: Vec<PathBuf>,
    /// Whether this session may commit, push, and open a PR through `tools.publishPr`.
    ///
    /// `None` means the caller omitted it: the broker then applies the transport default for
    /// the caller's face (MCP off, ACP on, CLI/direct on) under the
    /// `[permissions] allow_publish_pr` ceiling. Transports that resolve the field themselves
    /// send `Some(effective)`; the broker still clamps to the ceiling, so no request can
    /// widen past `config.toml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_publish_pr: Option<bool>,
    /// Optional JSON Schema the session's final summary turn must satisfy.
    ///
    /// Bounded by `workbee_core::MAX_OUTPUT_SCHEMA_BYTES` / `MAX_OUTPUT_SCHEMA_DEPTH`; the
    /// validated JSON is reported as `structuredOutput` in the status, and an answer that still
    /// does not match after one retry is reported as `structuredOutputError` without failing
    /// the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
}

impl SpawnTask {
    /// Resolves the unified `read_only` switch, folding the deprecated `profile` alias.
    ///
    /// Naming both with contradictory values is rejected instead of silently picking one, so a
    /// caller can never widen a session by sending two disagreeing fields.
    pub fn resolved_read_only(&self) -> Result<bool, String> {
        match (self.read_only, self.profile) {
            (Some(read_only), Some(profile)) if read_only != profile.is_read_only() => {
                Err(format!(
                    "readOnly={read_only} contradicts profile=\"{}\" ({})",
                    profile.as_str(),
                    if profile.is_read_only() {
                        "read-only"
                    } else {
                        "read-write"
                    }
                ))
            }
            (Some(read_only), _) => Ok(read_only),
            (None, Some(profile)) => Ok(profile.is_read_only()),
            // Absent means fail-closed read-only, exactly like the former `scout` default.
            (None, None) => Ok(PolicyProfile::default().is_read_only()),
        }
    }

    /// The compatibility [`PolicyProfile`] of [`Self::resolved_read_only`].
    pub fn resolved_profile(&self) -> Result<PolicyProfile, String> {
        self.resolved_read_only().map(PolicyProfile::from_read_only)
    }
}

/// Protocol face a session was requested through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallerKind {
    /// ACP v1 agent (`workbee`), e.g. T3 Code.
    Acp,
    /// Orchestrator MCP server (`workbee mcp`), e.g. Claude Code or Codex.
    Mcp,
    /// Operator command line (`workbee run`).
    Cli,
}

/// Identity of the client that spawned a session.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallerInfo {
    /// Protocol face used.
    pub kind: CallerKind,
    /// Name the client announced in its protocol handshake (`clientInfo.name`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    /// Version the client announced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_version: Option<String>,
    /// Process id of the `workbee` client process (ACP agent or MCP server).
    pub pid: u32,
    /// Process that launched that client (the orchestrator itself).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_pid: Option<u32>,
    /// Executable name of [`Self::parent_pid`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_name: Option<String>,
    /// Optional free-form label the orchestrator chose (`caller` in `bee_spawn`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl CallerInfo {
    /// Human-readable name: label, else client name, else parent process, else the face.
    pub fn display_name(&self) -> String {
        self.label
            .clone()
            .or_else(|| self.client_name.clone())
            .or_else(|| self.parent_name.clone())
            .unwrap_or_else(|| {
                match self.kind {
                    CallerKind::Acp => "acp client",
                    CallerKind::Mcp => "mcp client",
                    CallerKind::Cli => "workbee run",
                }
                .to_string()
            })
    }
}

/// Result of [`method::SPAWN_SESSION`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpawnSessionResult {
    /// Canonical `sess_<ULID>` identifier.
    pub session_id: String,
    /// Echoed SmileWork work id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    /// Worktree path when one was created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<PathBuf>,
    /// Git branch checked out in the worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_name: Option<String>,
    /// Batch the session was admitted under (generated when the caller omitted one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    /// State right after admission (always `queued` or `running`).
    pub state: SessionState,
    /// Values actually used after clamping to configuration ceilings.
    pub effective_limits: EffectiveLimits,
}

/// Session limits after admission-time clamping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectiveLimits {
    /// Effective policy profile.
    pub profile: PolicyProfile,
    /// Effective step ceiling.
    pub max_steps: u32,
    /// Effective wall-clock timeout in seconds.
    pub timeout_secs: u64,
    /// Effective context token budget.
    pub max_context_tokens: usize,
    /// Explicit skills accepted after the count ceiling.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    /// Whether an isolated worktree is used.
    pub use_worktree: bool,
    /// Whether the worktree is retained after completion.
    pub keep_worktree: bool,
    /// Whether the session may call `tools.publishPr` after ceiling clamping.
    #[serde(default)]
    pub allow_publish_pr: bool,
}

/// Parameters of [`method::GET_STATUS`]; mirrors `bee_status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetStatusParams {
    /// Sessions to report. May be empty when `batch_id` selects the batch instead.
    #[serde(default)]
    pub session_ids: Vec<String>,
    /// Batch whose retained sessions are reported. Mutually exclusive with `session_ids`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    /// How much prose each session carries. `None` uses [`Self::resolved_detail`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<DetailLevel>,
    /// Block until the wait condition is met or the timeout elapses.
    #[serde(default)]
    pub wait: bool,
    /// Wait for every session (`all`) or the first settled one (`any`).
    #[serde(default)]
    pub wait_mode: WaitMode,
    /// Optional wait timeout; capped by `limits.default_timeout_secs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_timeout_secs: Option<u64>,
}

impl GetStatusParams {
    /// Detail level this request resolves to.
    ///
    /// Batch fan-in (`batch_id` set) defaults to [`DetailLevel::Compact`]: the orchestrator is
    /// collecting ten bees at once and wants one line each. A legacy `sessionIds`-only call
    /// keeps [`DetailLevel::Full`], so no existing caller's output shrinks.
    pub fn resolved_detail(&self) -> DetailLevel {
        self.detail.unwrap_or(if self.batch_id.is_some() {
            DetailLevel::Compact
        } else {
            DetailLevel::Full
        })
    }
}

/// Amount of prose `bee_status` returns per session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetailLevel {
    /// One-line summary plus deterministic fields; long text is trimmed.
    Compact,
    /// Everything: the full summary, telemetry, prompt preview, and dependency notes.
    #[default]
    Full,
}

/// Wait condition used by [`method::GET_STATUS`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitMode {
    /// Wait until every requested session is finished.
    #[default]
    All,
    /// Wait until at least one requested session is finished.
    Any,
}

/// Result of [`method::GET_STATUS`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetStatusResult {
    /// Requested sessions in request order (unknown ids are omitted).
    pub sessions: Vec<SessionStatus>,
    /// Live broker queue state so the caller can judge host load.
    pub queue: QueueStatus,
    /// Detail level this response was rendered with.
    #[serde(default)]
    pub detail: DetailLevel,
    /// Pairwise branch dry-runs for the reported editor sessions.
    ///
    /// `None` when git is too old for `merge-tree --write-tree` (or the dry run itself could
    /// not run); `merge_conflicts_note` then carries the reason. `Some([])` means every pair
    /// merges cleanly (or there were fewer than two comparable editor branches).
    #[serde(default)]
    pub merge_conflicts: Option<Vec<MergeConflict>>,
    /// Why `merge_conflicts` is `None`, or a partial-failure note when it is `Some`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_conflicts_note: Option<String>,
}

/// One pair of sessions whose branches conflict when merged in a dry run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeConflict {
    /// The two session ids of the pair, in report order.
    pub sessions: [String; 2],
    /// Files both branches changed in conflicting ways.
    pub files: Vec<String>,
}

/// One file changed by a session, as `git diff --numstat` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangedFile {
    /// Repository-relative path.
    pub path: String,
    /// Added lines (`0` for binary files).
    pub added: u64,
    /// Removed lines (`0` for binary files).
    pub removed: u64,
}

/// One `tools.runPreset` execution recorded for a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PresetRun {
    /// Preset name exactly as the model requested it.
    pub preset: String,
    /// Process exit code.
    pub exit_code: i32,
}

/// Machine-readable detail attached to a non-happy stop reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopDetail {
    /// Short cause tag (`loop_breaker`, `policy_denied`, ...).
    pub cause: String,
    /// Human-readable reason.
    pub reason: String,
    /// Last failure output that triggered the stop, bounded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_summary: Option<String>,
}

/// Point-in-time session snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStatus {
    /// Canonical `sess_<ULID>` identifier.
    pub session_id: String,
    /// Lifecycle phase.
    pub state: SessionState,
    /// Why the session stopped, once finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
    /// Cause and failure summary behind `stop_reason`, when one was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_detail: Option<StopDetail>,
    /// Effective policy profile.
    pub profile: PolicyProfile,
    /// Steps consumed so far.
    pub steps: u32,
    /// Effective step ceiling.
    pub max_steps: u32,
    /// Admission timestamp.
    pub created_at: DateTime<Utc>,
    /// Timestamp the runner started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    /// Timestamp the session settled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<DateTime<Utc>>,
    /// Wall-clock milliseconds since admission (frozen at `ended_at`).
    pub elapsed_ms: u64,
    /// Milliseconds spent waiting for a schedule slot.
    pub queue_wait_ms: u64,
    /// Echoed SmileWork work id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    /// Echoed SmileWork project id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Worktree path when one was created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<PathBuf>,
    /// Git branch checked out in the worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_name: Option<String>,
    /// `HEAD` recorded when the worktree was created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    /// `HEAD` observed when the session ended; absent when it still equals `baseCommit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_commit: Option<String>,
    /// Pull request URL published by this session, when `tools.publishPr` succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    /// Files the session changed, computed by the broker from git (`git diff --numstat`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_files: Vec<ChangedFile>,
    /// Presets the session actually executed, with their exit codes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preset_runs: Vec<PresetRun>,
    /// Validated JSON answer when `outputSchema` was requested and satisfied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<Value>,
    /// Why no valid `structuredOutput` exists, after the one allowed retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output_error: Option<String>,
    /// Hand-off notes about dependency pre-warming: trees that could not be pre-warmed and
    /// lockfiles changed since the worktree was created.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependency_notes: Vec<String>,
    /// Opaque orchestration tags echoed back from the spawn request.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tags: Tags,
    /// Condensed final answer from the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Who spawned the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<CallerInfo>,
    /// Repository the session works on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_root: Option<PathBuf>,
    /// First line of the task prompt, shortened, so operator views can say what a bee is doing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_preview: Option<String>,
    /// Model the session talks to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Batch this session belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    /// Estimated LLM cost so far in USD; absent until the first priced turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// Condensed telemetry for the caller instead of raw logs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry_summary: Option<SessionTelemetrySummary>,
    /// Whether cancellation was requested.
    pub cancel_requested: bool,
}

impl SessionStatus {
    /// Bounded fan-in view of this snapshot.
    ///
    /// Keeps every deterministic field (state, stop reason and detail, diff stats, preset runs,
    /// structured output) and reduces the prose to one line: the summary is collapsed and cut,
    /// and the prompt preview, caller, tags, telemetry, dependency notes, model and repo root
    /// are dropped. Used by `bee_status` with `detail: "compact"`.
    pub fn into_compact(mut self) -> Self {
        self.summary = self.summary.as_deref().and_then(one_line_summary);
        self.prompt_preview = None;
        self.caller = None;
        self.tags.clear();
        self.telemetry_summary = None;
        self.dependency_notes.clear();
        self.repo_root = None;
        self.model = None;
        self
    }
}

/// Longest summary kept per session by [`SessionStatus::into_compact`].
pub const COMPACT_SUMMARY_CHARS: usize = 160;

fn one_line_summary(text: &str) -> Option<String> {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let mut summary: String = collapsed.chars().take(COMPACT_SUMMARY_CHARS).collect();
    if collapsed.chars().count() > COMPACT_SUMMARY_CHARS {
        summary.push('…');
    }
    Some(summary)
}

/// Lifecycle phase of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    /// Admitted but still waiting for a scheduler slot.
    Queued,
    /// Runner is executing.
    Running,
    /// Runner settled; see `stopReason`.
    Finished,
}

impl SessionState {
    /// Returns `true` once the session reached [`SessionState::Finished`].
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Finished)
    }
}

/// Condensed telemetry attached to a finished session.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTelemetrySummary {
    /// Steps consumed.
    pub steps: u32,
    /// Effective step ceiling.
    pub max_steps: u32,
    /// Wall-clock duration in milliseconds.
    pub duration_ms: u64,
    /// Cumulative exec queue wait in milliseconds.
    pub exec_queue_wait_ms: u64,
    /// Cumulative RAM throttle time in milliseconds.
    pub ram_throttle_ms: u64,
    /// Broker read cache hits observed by the session.
    pub broker_read_cache_hits: u64,
    /// Broker read cache misses observed by the session.
    pub broker_read_cache_misses: u64,
    /// Cumulative LLM token accounting for the session.
    #[serde(default)]
    pub tokens: TokenMetrics,
}

/// Outcome returned by a [`crate::session::SessionRunner`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionOutcome {
    /// Canonical v1 stop reason.
    pub stop_reason: StopReason,
    /// Steps consumed by the run.
    pub steps: u32,
    /// Condensed final answer for the orchestrator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Optional telemetry summary; the broker fills gaps from live counters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry_summary: Option<SessionTelemetrySummary>,
    /// Pull request URL published by this session, when `tools.publishPr` succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    /// Validated JSON answer produced for the requested `outputSchema`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<Value>,
    /// Why no valid `structured_output` exists, after the one allowed retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output_error: Option<String>,
    /// Cause and failure summary behind a non-happy `stop_reason`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_detail: Option<StopDetail>,
}

impl SessionOutcome {
    /// Builds a `completed` outcome with the given step count and summary.
    pub fn completed(steps: u32, summary: impl Into<String>) -> Self {
        Self {
            stop_reason: StopReason::Completed,
            steps,
            summary: Some(summary.into()),
            telemetry_summary: None,
            pr_url: None,
            structured_output: None,
            structured_output_error: None,
            stop_detail: None,
        }
    }
}

/// Live scheduler state included in [`GetStatusResult`] and [`BrokerInfoResult`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueStatus {
    /// Remote I/O pool state.
    pub io: PoolStatus,
    /// Local heavy execution pool state.
    pub exec: PoolStatus,
    /// `true` while the RAM gate withholds exec permits.
    pub ram_throttled: bool,
    /// Last observed free RAM ratio (`0.0`-`1.0`).
    pub ram_free_ratio: f64,
}

/// Capacity snapshot for one semaphore pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolStatus {
    /// Configured concurrency ceiling.
    pub limit: usize,
    /// Permits currently held.
    pub in_use: usize,
    /// Permits immediately available.
    pub available: usize,
}

/// Parameters of [`method::CANCEL_SESSION`]; mirrors `bee_cancel`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelSessionParams {
    /// Sessions to cancel.
    #[serde(default)]
    pub session_ids: Vec<String>,
    /// Batches whose live sessions are all cancelled (whole-batch braking).
    #[serde(default)]
    pub batch_ids: Vec<String>,
    /// Remove the session worktrees synchronously.
    #[serde(default)]
    pub cleanup_worktrees: bool,
}

/// Result of [`method::CANCEL_SESSION`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelSessionResult {
    /// One outcome per requested session id.
    pub cancellations: Vec<CancellationOutcome>,
}

/// Per-session cancellation outcome.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancellationOutcome {
    /// Requested session id.
    pub session_id: String,
    /// `true` when the session was live and cancellation was signalled.
    pub cancelled: bool,
    /// State observed after cancellation handling.
    pub state: SessionState,
    /// Whether a worktree was removed when `cleanupWorktrees` was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_removed: Option<bool>,
    /// Non-fatal cleanup problem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Parameters of [`method::SUBSCRIBE_EVENTS`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeEventsParams {
    /// Session ids to filter on; empty subscribes to every session.
    #[serde(default)]
    pub session_ids: Vec<String>,
    /// Opt in to sandbox action child cards. Defaults to false so old subscribers keep working.
    #[serde(default)]
    pub include_sandbox_actions: bool,
}

/// Result of [`method::SUBSCRIBE_EVENTS`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeEventsResult {
    /// Sessions the connection is now subscribed to; empty means all.
    pub session_ids: Vec<String>,
}

/// Parameters of [`method::BROKER_INFO`]; intentionally empty and read-only.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrokerInfoParams {}

/// Result of [`method::BROKER_INFO`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrokerInfoResult {
    /// Broker IPC protocol version.
    pub protocol_version: u32,
    /// Broker process id.
    pub pid: u32,
    /// Absolute path of the active data directory.
    pub data_dir: PathBuf,
    /// Whether `data_dir` is readable/writable and mounted where configured.
    pub data_dir_status: DataDirStatus,
    /// `true` when `data_dir` fell back to `/tmp/workbee-ephemeral/`.
    pub data_dir_ephemeral: bool,
    /// Last observed free RAM ratio.
    pub ram_free_ratio: f64,
    /// Configured throttling threshold.
    pub min_free_ram_ratio: f64,
    /// `true` while exec permits are withheld.
    pub ram_throttled: bool,
    /// Live scheduler state.
    pub queue: QueueStatus,
    /// Sessions currently queued or running.
    pub active_sessions: usize,
    /// Sessions retained for status lookups.
    pub retained_sessions: usize,
    /// Profiles the broker accepts.
    pub allowed_profiles: Vec<PolicyProfile>,
    /// Preset allowlist per profile.
    pub allowed_presets: Vec<ProfilePresets>,
    /// Read cache statistics.
    pub cache: CacheStatus,
    /// Worktree lifecycle settings.
    pub worktrees: WorktreeStatus,
    /// Idle-exit timeout in seconds; `None` when the broker never idles out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
    /// Broker start timestamp.
    pub started_at: DateTime<Utc>,
    /// `workbee` version of the daemon.
    #[serde(default)]
    pub version: String,
    /// Fingerprint of the effective configuration the daemon loaded (see
    /// `LoadedConfig::fingerprint`). Clients compare it with their own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_fingerprint: Option<String>,
    /// Endpoint summary; `None` when no `[llm]` endpoint is configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm: Option<LlmInfo>,
    /// Daemon log file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_file: Option<PathBuf>,
    /// Tokens spent today (UTC) and the configured daily budget.
    #[serde(default)]
    pub daily_tokens: DailyTokens,
    /// Live AIMD windows, one per endpoint/model/key bucket.
    #[serde(default)]
    pub aimd_buckets: Vec<AimdBucketStatus>,
    /// Spending per batch seen today.
    #[serde(default)]
    pub batches: Vec<BatchSpend>,
}

/// Secret-free view of the configured endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmInfo {
    /// Endpoint per profile; profiles without an endpoint are omitted.
    pub endpoints: Vec<LlmEndpointInfo>,
}

/// One profile's endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmEndpointInfo {
    pub profile: PolicyProfile,
    pub base_url: String,
    pub model: String,
    /// Key source description (`env:NAME`, `file:/path`, `command:prog`), never the key.
    pub api_key: String,
}

/// Daily token accounting.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DailyTokens {
    /// Input + output tokens spent today (UTC), including turns still running.
    pub used: u64,
    /// `[limits] daily_token_budget`, when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<u64>,
    /// Estimated USD spent today.
    #[serde(default)]
    pub usd_used: f64,
    /// `[limits] daily_usd_budget`, when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usd_budget: Option<f64>,
}

/// Parameters of [`method::LIST_SESSIONS`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListSessionsParams {
    /// Also return finished sessions still retained in memory.
    #[serde(default)]
    pub include_finished: bool,
}

/// Result of [`method::LIST_SESSIONS`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListSessionsResult {
    /// Sessions ordered by admission time.
    pub sessions: Vec<SessionStatus>,
    /// Live scheduler state.
    pub queue: QueueStatus,
}

/// Parameters of [`method::SHUTDOWN`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShutdownParams {
    /// Cancel active sessions instead of refusing.
    #[serde(default)]
    pub force: bool,
}

/// Result of [`method::SHUTDOWN`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShutdownResult {
    /// Daemon process id that is stopping.
    pub pid: u32,
    /// Sessions cancelled because `force` was set.
    pub cancelled: Vec<String>,
}

/// Preset allowlist of one profile, as reported by [`method::BROKER_INFO`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfilePresets {
    /// Profile these presets belong to.
    pub profile: PolicyProfile,
    /// Sorted allowed preset command names.
    pub presets: Vec<String>,
}

/// Availability of the configured data directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataDirStatus {
    /// Directory exists and is writable.
    Ready,
    /// Directory is missing; the broker only serves read-only status.
    Missing,
    /// Directory redirected to the ephemeral fallback.
    EphemeralFallback,
}

/// Read cache statistics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheStatus {
    /// Cached entries currently resident.
    pub entries: usize,
    /// Resident payload bytes.
    pub bytes: usize,
    /// Configured byte budget.
    pub capacity_bytes: usize,
    /// Cache hits since boot.
    pub hits: u64,
    /// Cache misses since boot.
    pub misses: u64,
    /// Entries evicted by the size budget.
    pub evictions: u64,
}

/// Worktree lifecycle settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeStatus {
    /// `<data_dir>/worktrees` root.
    pub root: PathBuf,
    /// Whether shared build cache directories are injected.
    pub share_build_caches: bool,
    /// TTL for retained worktrees.
    pub stale_ttl_mins: u64,
    /// Tracked worktrees currently retained.
    pub retained: usize,
}

/// Encodes `value` as one line-delimited JSON frame.
pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, BrokerError> {
    let mut line = serde_json::to_vec(value)?;
    if line.len() > MAX_FRAME_BYTES {
        return Err(BrokerError::Protocol(format!(
            "frame of {} bytes exceeds the {MAX_FRAME_BYTES}-byte limit",
            line.len()
        )));
    }
    line.push(b'\n');
    Ok(line)
}

/// Decodes one client request frame.
pub fn decode_request(line: &str) -> Result<Request, BrokerError> {
    serde_json::from_str(line).map_err(|err| BrokerError::Protocol(err.to_string()))
}

/// Decodes one server frame (response or pushed event).
pub fn decode_server_frame(line: &str) -> Result<ServerFrame, BrokerError> {
    serde_json::from_str(line).map_err(|err| BrokerError::Protocol(err.to_string()))
}

/// Best-effort extraction of a request id from an undecodable frame.
pub fn salvage_request_id(line: &str) -> Option<u64> {
    let value: Value = serde_json::from_str(line).ok()?;
    value.get("id")?.as_u64()
}

/// Derives a deterministic git branch name for a session worktree.
///
/// The branch is `workbee/<sessionId>` and deliberately carries no external work or project id:
/// it is pushed to a remote, where internal tracking identifiers do not belong.
pub fn worktree_branch_name(session_id: &str) -> String {
    format!("workbee/{session_id}")
}

/// Cuts `text` down to at most `max_chars` characters on a UTF-8 boundary.
///
/// Returns the preview plus whether anything was dropped, so an event can say it is incomplete
/// instead of silently shipping half a JSON document. Tool arguments and sandbox output are the
/// unbounded inputs here; transcripts keep the full text.
pub fn truncate_preview(text: &str, max_chars: usize) -> (String, bool) {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => (text[..end].to_string(), true),
        None => (text.to_string(), false),
    }
}

/// Hashes canonical tool arguments into the `canonical_args_hash` cache-key component.
pub fn canonical_args_hash(args: &Value) -> Result<String, BrokerError> {
    let canonical = workbee_core::canonicalize_json(args).map_err(BrokerError::from)?;
    Ok(format_blake3_hash(canonical.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn task() -> SpawnTask {
        SpawnTask {
            project_id: None,
            work_id: Some("W-1".to_string()),
            cwd: PathBuf::from("/repo"),
            read_only: None,
            profile: None,
            scope_paths: Vec::new(),
            prompt: "inspect".to_string(),
            images: Vec::new(),
            model: None,
            skills: Vec::new(),
            acceptance: Vec::new(),
            use_worktree: None,
            keep_worktree: None,
            max_steps: None,
            timeout_secs: None,
            max_context_tokens: None,
            branch_name: None,
            tags: Tags::new(),
            batch_id: None,
            caller: None,
            system_prompt_append: None,
            additional_directories: Vec::new(),
            allow_publish_pr: None,
            output_schema: None,
        }
    }

    #[test]
    fn request_roundtrips_camel_case_wire_shape() {
        let request = Request::new(
            7,
            RequestBody::SpawnSession(Box::new(SpawnSessionParams { task: task() })),
        );
        let line = serde_json::to_string(&request).expect("serialize request");
        assert!(line.contains("\"protocolVersion\":1"));
        assert!(line.contains("\"method\":\"spawn_session\""));
        assert!(line.contains("\"params\":{\"task\":"));

        let parsed: Request = serde_json::from_str(&line).expect("parse request");
        assert_eq!(parsed, request);
        assert_eq!(parsed.method(), method::SPAWN_SESSION);
    }

    #[test]
    fn unknown_method_and_bad_params_are_rejected() {
        let unknown = serde_json::json!({
            "id": 1,
            "protocolVersion": 1,
            "method": "set_config",
            "params": {}
        });
        let err = serde_json::from_value::<Request>(unknown).expect_err("unknown method");
        assert!(err.to_string().contains("unknown method"), "got {err}");

        let bad_params = serde_json::json!({
            "id": 2,
            "protocolVersion": 1,
            "method": "get_status",
            "params": {"sessionIds": 5}
        });
        let err = serde_json::from_value::<Request>(bad_params).expect_err("bad params");
        assert!(
            err.to_string().contains("invalid params for get_status"),
            "got {err}"
        );
    }

    #[test]
    fn response_failure_roundtrips_and_into_result_reports_code() {
        let response = Response::failure(3, &BrokerError::SessionNotFound("sess_x".to_string()));
        let line = serde_json::to_string(&response).expect("serialize response");
        let parsed: Response = serde_json::from_str(&line).expect("parse response");
        let err = parsed
            .into_result::<GetStatusResult>()
            .expect_err("must fail");
        assert!(err.to_string().contains(error_code::SESSION_NOT_FOUND));
    }

    fn sample_status() -> SessionStatus {
        SessionStatus {
            session_id: "sess_01J".to_string(),
            state: SessionState::Running,
            stop_reason: Some(StopReason::MaxSteps),
            stop_detail: Some(StopDetail {
                cause: "max_steps".to_string(),
                reason: "step ceiling reached".to_string(),
                failure_summary: None,
            }),
            profile: PolicyProfile::Scout,
            steps: 1,
            max_steps: 10,
            created_at: Utc::now(),
            started_at: None,
            ended_at: None,
            elapsed_ms: 5,
            queue_wait_ms: 0,
            work_id: Some("W-1".to_string()),
            project_id: None,
            worktree_path: None,
            branch_name: None,
            base_commit: None,
            completed_commit: None,
            pr_url: None,
            changed_files: vec![ChangedFile {
                path: "src/lib.rs".to_string(),
                added: 2,
                removed: 1,
            }],
            preset_runs: vec![PresetRun {
                preset: "cargo check".to_string(),
                exit_code: 0,
            }],
            structured_output: None,
            structured_output_error: None,
            dependency_notes: vec!["dependencies need reinstalling".to_string()],
            tags: Tags::from([("pr".to_string(), "42".to_string())]),
            summary: Some(format!("first line\n{}", "x".repeat(400))),
            telemetry_summary: Some(SessionTelemetrySummary::default()),
            cancel_requested: false,
            caller: None,
            repo_root: None,
            prompt_preview: Some("do the thing".to_string()),
            model: Some("mock-model".to_string()),
            batch_id: Some("batch_01J".to_string()),
            cost_usd: Some(0.01),
        }
    }

    #[test]
    fn event_frame_is_distinguishable_from_response() {
        let status = sample_status();
        let frame = EventFrame::new(Event::SessionUpdate(Box::new(status)));
        let line = serde_json::to_string(&frame).expect("serialize event");
        match decode_server_frame(&line).expect("decode frame") {
            ServerFrame::Event(decoded) => assert_eq!(decoded, frame),
            ServerFrame::Response(other) => panic!("expected event, got {other:?}"),
        }

        let response = serde_json::to_string(&Response::success(1, BrokerInfoParams {}).unwrap())
            .expect("serialize response");
        match decode_server_frame(&response).expect("decode response") {
            ServerFrame::Response(_) => {}
            ServerFrame::Event(other) => panic!("expected response, got {other:?}"),
        }
    }

    #[test]
    fn batch_status_defaults_to_compact_and_legacy_ids_stay_full() {
        let mut params = GetStatusParams::default();
        assert_eq!(params.resolved_detail(), DetailLevel::Full);
        params.batch_id = Some("batch_01J".to_string());
        assert_eq!(params.resolved_detail(), DetailLevel::Compact);
        params.detail = Some(DetailLevel::Full);
        assert_eq!(params.resolved_detail(), DetailLevel::Full);

        // Omitting the new fields keeps the legacy wire shape decodable.
        let legacy: GetStatusParams =
            serde_json::from_value(json!({ "sessionIds": ["sess_1"] })).expect("legacy params");
        assert_eq!(legacy.session_ids, vec!["sess_1".to_string()]);
        assert_eq!(legacy.batch_id, None);
        assert_eq!(legacy.detail, None);
    }

    #[test]
    fn compact_status_keeps_deterministic_fields_and_one_summary_line() {
        let compact = sample_status().into_compact();
        let summary = compact.summary.as_deref().expect("summary kept");
        assert!(!summary.contains('\n'), "{summary}");
        assert!(
            summary.chars().count() <= COMPACT_SUMMARY_CHARS + 1,
            "{summary}"
        );
        assert_eq!(compact.prompt_preview, None);
        assert_eq!(compact.caller, None);
        assert!(compact.tags.is_empty());
        assert_eq!(compact.telemetry_summary, None);
        assert!(compact.dependency_notes.is_empty());
        assert_eq!(compact.model, None);
        assert_eq!(compact.stop_reason, Some(StopReason::MaxSteps));
        assert!(compact.stop_detail.is_some());
        assert_eq!(compact.changed_files.len(), 1);
        assert_eq!(compact.preset_runs.len(), 1);
        assert_eq!(compact.batch_id.as_deref(), Some("batch_01J"));
    }

    fn tool_call_started() -> ToolCallStarted {
        ToolCallStarted {
            session_id: "sess_01J".to_string(),
            run_id: "run_01J".to_string(),
            step: 2,
            call_id: "call_1".to_string(),
            tool_name: "execute_code".to_string(),
            arguments: "{\"code\":\"return 1;\"}".to_string(),
            truncated: false,
        }
    }

    fn tool_call_finished() -> ToolCallFinished {
        ToolCallFinished {
            session_id: "sess_01J".to_string(),
            run_id: "run_01J".to_string(),
            step: 2,
            call_id: "call_1".to_string(),
            tool_name: "execute_code".to_string(),
            status: ToolCallOutcome::Failed,
            output: None,
            error: Some("policy denied".to_string()),
            truncated: false,
            read_only_calls: None,
            changed_files: None,
            commands: None,
        }
    }

    #[test]
    fn tool_call_lifecycle_events_roundtrip_with_camel_case_fields() {
        let started = EventFrame::new(Event::ToolCallStarted(Box::new(tool_call_started())));
        let line = serde_json::to_string(&started).expect("serialize tool call start");
        let value: Value = serde_json::from_str(&line).expect("parse frame");
        assert_eq!(value["type"], json!("toolCallStarted"));
        assert_eq!(value["protocolVersion"], json!(PROTOCOL_VERSION));
        assert_eq!(value["sessionId"], json!("sess_01J"));
        assert_eq!(value["runId"], json!("run_01J"));
        assert_eq!(value["step"], json!(2));
        assert_eq!(value["callId"], json!("call_1"));
        assert_eq!(value["toolName"], json!("execute_code"));
        assert_eq!(value["arguments"], json!("{\"code\":\"return 1;\"}"));
        assert_eq!(value["truncated"], json!(false));
        match decode_server_frame(&line).expect("decode tool call start") {
            ServerFrame::Event(decoded) => assert_eq!(decoded, started),
            ServerFrame::Response(other) => panic!("expected event, got {other:?}"),
        }

        let finished = EventFrame::new(Event::ToolCallFinished(Box::new(tool_call_finished())));
        let line = serde_json::to_string(&finished).expect("serialize tool call finish");
        let value: Value = serde_json::from_str(&line).expect("parse frame");
        assert_eq!(value["type"], json!("toolCallFinished"));
        assert_eq!(value["callId"], json!("call_1"));
        assert_eq!(value["toolName"], json!("execute_code"));
        assert_eq!(value["status"], json!("failed"));
        assert_eq!(value["error"], json!("policy denied"));
        assert!(
            value.get("output").is_none(),
            "an absent output must not be serialized: {value}"
        );
        match decode_server_frame(&line).expect("decode tool call finish") {
            ServerFrame::Event(decoded) => assert_eq!(decoded, finished),
            ServerFrame::Response(other) => panic!("expected event, got {other:?}"),
        }
    }

    #[test]
    fn tool_call_finished_counts_are_optional_on_the_wire() {
        // A broker from before the counters existed sends no fields at all.
        let legacy = json!({
            "type": "toolCallFinished",
            "protocolVersion": PROTOCOL_VERSION,
            "sessionId": "sess_01J",
            "runId": "run_01J",
            "step": 2,
            "callId": "call_1",
            "toolName": "execute_code",
            "status": "completed",
            "output": "ok",
            "truncated": false,
        });
        let line = serde_json::to_string(&legacy).expect("serialize legacy frame");
        let ServerFrame::Event(frame) = decode_server_frame(&line).expect("decode legacy frame")
        else {
            panic!("expected a tool call finish event");
        };
        let Event::ToolCallFinished(finished) = frame.event else {
            panic!("expected a tool call finish event");
        };
        assert_eq!(finished.read_only_calls, None);
        assert_eq!(finished.changed_files, None);
        assert_eq!(finished.commands, None);

        let mut counted = tool_call_finished();
        counted.read_only_calls = Some(5);
        counted.changed_files = Some(2);
        counted.commands = Some(1);
        let line = serde_json::to_string(&EventFrame::new(Event::ToolCallFinished(Box::new(
            counted.clone(),
        ))))
        .expect("serialize counted frame");
        let value: Value = serde_json::from_str(&line).expect("parse frame");
        assert_eq!(value["readOnlyCalls"], json!(5));
        assert_eq!(value["changedFiles"], json!(2));
        assert_eq!(value["commands"], json!(1));
        let ServerFrame::Event(frame) = decode_server_frame(&line).expect("decode counted frame")
        else {
            panic!("expected a tool call finish event");
        };
        let Event::ToolCallFinished(decoded) = frame.event else {
            panic!("expected a tool call finish event");
        };
        assert_eq!(*decoded, counted);
    }

    #[test]
    fn thought_and_usage_events_roundtrip_with_camel_case_fields() {
        let thought = EventFrame::new(Event::AgentThought(Box::new(AgentThought {
            session_id: "sess_01J".to_string(),
            run_id: "run_01J".to_string(),
            step: 3,
            phase: "reasoning".to_string(),
            text: "checking the policy".to_string(),
            truncated: false,
        })));
        let line = serde_json::to_string(&thought).expect("serialize thought");
        let value: Value = serde_json::from_str(&line).expect("parse frame");
        assert_eq!(value["type"], json!("agentThought"));
        assert_eq!(value["phase"], json!("reasoning"));
        assert_eq!(value["text"], json!("checking the policy"));
        match decode_server_frame(&line).expect("decode thought") {
            ServerFrame::Event(decoded) => assert_eq!(decoded, thought),
            ServerFrame::Response(other) => panic!("expected event, got {other:?}"),
        }

        let usage = EventFrame::new(Event::UsageUpdate(Box::new(TokenUsageUpdate {
            session_id: "sess_01J".to_string(),
            step: 3,
            input_tokens: 1_200,
            cache_read_tokens: 800,
            cache_write_tokens: 100,
            output_tokens: 42,
            total_tokens: 1_242,
            context_used_tokens: 1_242,
            context_size_tokens: 8_192,
        })));
        let line = serde_json::to_string(&usage).expect("serialize usage");
        let value: Value = serde_json::from_str(&line).expect("parse frame");
        assert_eq!(value["type"], json!("usageUpdate"));
        assert_eq!(value["inputTokens"], json!(1_200));
        assert_eq!(value["cacheReadTokens"], json!(800));
        assert_eq!(value["totalTokens"], json!(1_242));
        assert_eq!(value["contextUsedTokens"], json!(1_242));
        assert_eq!(value["contextSizeTokens"], json!(8_192));
        match decode_server_frame(&line).expect("decode usage") {
            ServerFrame::Event(decoded) => assert_eq!(decoded, usage),
            ServerFrame::Response(other) => panic!("expected event, got {other:?}"),
        }
    }

    #[test]
    fn every_event_reports_the_session_it_belongs_to() {
        let started = Event::ToolCallStarted(Box::new(tool_call_started()));
        assert_eq!(started.session_id(), Some("sess_01J"));

        let finished = Event::ToolCallFinished(Box::new(tool_call_finished()));
        assert_eq!(finished.session_id(), Some("sess_01J"));

        let thought = Event::AgentThought(Box::new(AgentThought {
            session_id: "sess_02K".to_string(),
            run_id: "run_02K".to_string(),
            step: 0,
            phase: "reasoning".to_string(),
            text: "thinking".to_string(),
            truncated: false,
        }));
        assert_eq!(thought.session_id(), Some("sess_02K"));

        let shutdown = Event::BrokerShutdown(BrokerShutdown {
            reason: ShutdownReason::Signal,
        });
        assert_eq!(
            shutdown.session_id(),
            None,
            "broker-wide events have no session"
        );
    }

    #[test]
    fn truncate_preview_cuts_on_a_char_boundary_and_reports_the_loss() {
        let (short, truncated) = truncate_preview("search_tools", 64);
        assert_eq!(short, "search_tools");
        assert!(!truncated);

        let (exact, truncated) = truncate_preview("abcd", 4);
        assert_eq!(exact, "abcd");
        assert!(!truncated, "text at the limit is not truncated");

        let (cut, truncated) = truncate_preview("abcdef", 4);
        assert_eq!(cut, "abcd");
        assert!(truncated);

        let (multibyte, truncated) = truncate_preview("工作蜂工作蜂", 3);
        assert_eq!(
            multibyte, "工作蜂",
            "a multi-byte cut lands on a char boundary"
        );
        assert!(truncated);
    }

    #[test]
    fn branch_names_are_derived_from_the_session_only() {
        assert_eq!(worktree_branch_name("sess_01J"), "workbee/sess_01J");
        // External work ids never leak into a branch name that is pushed to a remote.
        let name = worktree_branch_name("sess_01J");
        assert!(!name.contains("W-123"));
        assert!(!name.contains("work-"));
    }

    #[test]
    fn canonical_args_hash_is_order_insensitive() {
        let a = serde_json::json!({"b": 2, "a": [1, {"y": true, "x": null}]});
        let b = serde_json::json!({"a": [1, {"x": null, "y": true}], "b": 2});
        assert_eq!(
            canonical_args_hash(&a).expect("hash a"),
            canonical_args_hash(&b).expect("hash b")
        );
        assert!(
            canonical_args_hash(&a)
                .expect("hash")
                .starts_with("blake3:")
        );
    }

    #[test]
    fn publish_confirmation_question_and_answer_roundtrip() {
        let request = PublishPrConfirmationRequest {
            session_id: "sess-1".to_string(),
            confirmation_id: "conf-1".to_string(),
            branch_name: "feat/thing".to_string(),
            changed_file_count: 3,
            commit_message_title: "feat: thing".to_string(),
            pr_title: "feat: thing".to_string(),
            timeout_secs: 300,
        };
        let frame = EventFrame::new(Event::PublishPrConfirmationRequested(Box::new(request)));
        let wire = serde_json::to_string(&frame).expect("event serializes");
        assert!(wire.contains("publishPrConfirmationRequested"), "{wire}");
        assert!(wire.contains("\"changedFileCount\":3"), "{wire}");
        let decoded: EventFrame = serde_json::from_str(&wire).expect("event parses");
        assert_eq!(decoded.event.session_id(), Some("sess-1"));

        let body = RequestBody::RespondPublishPrConfirmation(RespondPublishPrConfirmationParams {
            confirmation_id: "conf-1".to_string(),
            approved: true,
        });
        assert_eq!(body.method(), method::RESPOND_PUBLISH_PR_CONFIRMATION);
        let value = body.params().expect("request serializes");
        let parsed = RequestBody::from_method(method::RESPOND_PUBLISH_PR_CONFIRMATION, value)
            .expect("request parses");
        assert_eq!(parsed, body);
    }

    #[test]
    fn frame_encoder_rejects_oversized_payloads() {
        let huge = "x".repeat(MAX_FRAME_BYTES + 1);
        let err = encode_frame(&huge).expect_err("oversized frame");
        assert!(matches!(err, BrokerError::Protocol(_)));
    }

    #[test]
    fn spawn_task_carries_only_image_references() {
        let mut task = task();
        let wire = serde_json::to_string(&task).expect("task serializes");
        assert!(!wire.contains("images"), "{wire}");

        task.images.push(ImageRef {
            sha256: "a".repeat(64),
            mime: "image/png".to_string(),
            bytes: 12,
        });
        let wire = serde_json::to_string(&task).expect("task serializes");
        assert!(wire.contains("\"images\":[{\"sha256\":\""), "{wire}");
        assert!(!wire.contains("base64"), "{wire}");
        let decoded: SpawnTask = serde_json::from_str(&wire).expect("task parses");
        assert_eq!(decoded.images, task.images);
        assert!(
            serde_json::from_str::<ImageRef>(
                r#"{"sha256":"../etc/passwd","mime":"image/png","bytes":1}"#
            )
            .is_ok(),
            "validation belongs to the broker, not serde"
        );
        assert!(
            serde_json::from_str::<SpawnTask>(r#"{"cwd":"/","prompt":"x","images":[{}]}"#).is_err()
        );
    }
}
