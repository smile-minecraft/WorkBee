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

    /// Filesystem or process I/O failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),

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
            Self::Closed => ProtocolError::invalid_request()
                .data(serde_json::Value::from("the ACP connection is closed")),
            Self::Broker(err) => internal_error_naming(format!("broker error: {err}")),
            Self::Protocol(err) => err,
            Self::Link(message) => internal_error_naming(message),
            Self::Io(err) => ProtocolError::into_internal_error(err),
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
}
