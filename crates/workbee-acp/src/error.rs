//! Errors raised by the ACP agent, its broker link, and the stdio shim.

use agent_client_protocol::v1::schema::Error as SchemaError;
use agent_client_protocol::{Error as ProtocolError, schema};
use thiserror::Error;

use workbee_broker::BrokerError;

/// Failure modes of the ACP entry point.
#[derive(Debug, Error)]
pub enum AcpError {
    /// The broker IPC layer failed.
    #[error(transparent)]
    Broker(#[from] BrokerError),

    /// The ACP connection itself reported an error.
    #[error("ACP protocol error: {0}")]
    Protocol(#[from] ProtocolError),

    /// `_meta.workbee` carried a value the agent refuses to accept.
    #[error("invalid `_meta.workbee` options: {0}")]
    Options(String),

    /// The process launch flags (`--default-profile`, `--max-profile`) contradict each other.
    #[error("invalid ACP launch flags: {0}")]
    LaunchFlags(String),

    /// A request named a session this connection does not own.
    #[error("unknown session: {0}")]
    UnknownSession(String),

    /// A prompt is already running for the session.
    #[error("prompt already in progress for session {0}")]
    PromptInProgress(String),

    /// A persisted session could not be restored from `data_dir`.
    ///
    /// Fail-closed: an unreadable, corrupt, or newer-schema record is reported instead of being
    /// silently replaced by an empty session, which would lose the conversation the client
    /// believes it is continuing.
    #[error("session {0} state cannot be restored: {1}")]
    UnreadableSession(String, String),

    /// The connection is closed; new prompts are refused.
    #[error("connection is closed")]
    Closed,

    /// The broker stopped while a prompt was streaming.
    ///
    /// The message is the operator-facing reason (which broker, why it stopped); it reaches the
    /// client as the JSON-RPC `message` itself, because a harness that shows only `message` would
    /// otherwise print a bare "Internal error".
    #[error("{0}")]
    Link(String),

    /// No LLM endpoint is configured, so no session can run yet.
    ///
    /// Answered with the ACP `auth_required` code (`-32000`) and the setup instruction in the
    /// `message`, so a client that only surfaces `message` still tells the user to run the
    /// terminal-auth setup (`workbee init`) instead of reporting a generic failure.
    #[error("{0}")]
    AuthRequired(String),

    /// Filesystem or process I/O failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),

    /// A persisted session record could not be encoded or decoded.
    #[error("session state is not valid JSON: {0}")]
    SessionJson(#[from] serde_json::Error),

    /// The local configuration could not be loaded.
    #[error(transparent)]
    Config(#[from] workbee_core::CoreError),
}

impl AcpError {
    /// Converts a failure into the JSON-RPC error a v1 client receives.
    ///
    /// Broker-side failures keep the `internal_error` code but carry their reason in the `message`:
    /// an ACP client that surfaces only `message` would otherwise report every one of them as a bare
    /// "Internal error", which is what made a stopped broker look like an LLM provider fault.
    pub fn into_protocol_error(self) -> ProtocolError {
        match self {
            Self::Options(message) => {
                ProtocolError::invalid_params().data(serde_json::Value::from(message))
            }
            Self::LaunchFlags(message) => {
                ProtocolError::invalid_params().data(serde_json::Value::from(message))
            }
            Self::UnknownSession(id) => ProtocolError::from(SchemaError::session_not_found(id)),
            Self::PromptInProgress(id) => ProtocolError::invalid_request().data(
                serde_json::Value::from(format!("a prompt is already running for session {id}")),
            ),
            Self::UnreadableSession(id, reason) => {
                internal_error_naming(format!("session {id} state cannot be restored: {reason}"))
            }
            Self::Closed => ProtocolError::invalid_request()
                .data(serde_json::Value::from("the ACP connection is closed")),
            Self::Broker(err) => internal_error_naming(format!("broker error: {err}")),
            Self::Protocol(err) => err,
            Self::Link(message) => internal_error_naming(message),
            Self::AuthRequired(message) => auth_required_naming(message),
            Self::Io(err) => ProtocolError::into_internal_error(err),
            Self::SessionJson(err) => {
                internal_error_naming(format!("session state is not valid JSON: {err}"))
            }
            Self::Config(err) => internal_error_naming(format!("configuration error: {err}")),
        }
    }
}

impl From<AcpError> for ProtocolError {
    fn from(error: AcpError) -> Self {
        error.into_protocol_error()
    }
}

/// Builds an `internal_error` whose `message` is `reason` itself.
///
/// The same text is repeated in `data` so clients that read the structured field keep working.
fn internal_error_naming(reason: impl Into<String>) -> ProtocolError {
    let reason = reason.into();
    ProtocolError::new(ProtocolError::internal_error().code, reason.clone())
        .data(serde_json::Value::from(reason))
}

/// Builds an `auth_required` (`-32000`) error whose `message` names the missing setup.
///
/// Mirrors [`internal_error_naming`]: the reason is the `message` itself and is repeated in
/// `data`, because clients that surface only one of the two must still show the user how to
/// configure the LLM endpoint.
fn auth_required_naming(reason: impl Into<String>) -> ProtocolError {
    let reason = reason.into();
    ProtocolError::new(ProtocolError::auth_required().code, reason.clone())
        .data(serde_json::Value::from(reason))
}

/// Operator-facing instruction carried by every `auth_required` error.
pub(crate) fn auth_required_message() -> String {
    "WorkBee has no LLM endpoint configured; run `workbee init` in a terminal to set `[llm] \\
     base_url` (or set `WORKBEE_LLM_BASE_URL`) before creating a session"
        .to_string()
}

/// Version marker used when reporting protocol negotiation failures.
pub(crate) fn supported_protocol_versions() -> [schema::ProtocolVersion; 1] {
    [schema::ProtocolVersion::V1]
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::ErrorCode;

    #[test]
    fn a_lost_broker_names_the_reason_in_the_error_message() {
        let reason = "WorkBee broker stopped (signal) while session sess_1 was running";
        let error = AcpError::Link(reason.to_string()).into_protocol_error();
        assert_eq!(error.code, ErrorCode::INTERNAL_ERROR);
        assert_eq!(error.message, reason);
        assert_eq!(error.data, Some(serde_json::Value::from(reason)));
    }

    #[test]
    fn a_broker_transport_failure_names_the_reason_in_the_error_message() {
        let error = AcpError::Broker(workbee_broker::BrokerError::NotRunning).into_protocol_error();
        assert_eq!(error.code, ErrorCode::INTERNAL_ERROR);
        assert!(
            error.message.contains("no workbee broker is running"),
            "{}",
            error.message
        );
    }

    #[test]
    fn missing_llm_configuration_is_auth_required_naming_the_setup() {
        let reason = auth_required_message();
        let error = AcpError::AuthRequired(reason.clone()).into_protocol_error();
        assert_eq!(error.code, ErrorCode::AUTH_REQUIRED);
        assert_eq!(error.message, reason);
        assert_eq!(error.data, Some(serde_json::Value::from(reason)));
        assert!(error.message.contains("workbee init"), "{}", error.message);
    }
}
