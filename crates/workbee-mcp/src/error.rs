//! Error types for the thin Orchestrator MCP server.

use rmcp::ErrorData as McpError;
use thiserror::Error;
use workbee_broker::BrokerError;
use workbee_broker::protocol::error_code;
use workbee_core::CoreError;

/// Errors produced while validating MCP requests or communicating with the local broker.
#[derive(Debug, Error)]
pub enum McpServerError {
    /// Caller supplied malformed or missing tool parameters.
    #[error("invalid parameters: {0}")]
    InvalidInput(String),

    /// Caller attempted to exceed `config.toml` safety ceilings or request forbidden capabilities.
    #[error("safety ceiling violation: {0}")]
    CeilingViolation(String),

    /// Caller invoked a tool outside the fixed 4-tool orchestrator surface.
    #[error("unknown or forbidden tool '{0}'")]
    UnknownTool(String),

    /// Local broker IPC error.
    #[error("broker error: {0}")]
    Broker(#[from] BrokerError),

    /// Core configuration or policy error.
    #[error("core error: {0}")]
    Core(#[from] CoreError),

    /// JSON serialization/deserialization error.
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    /// MCP stdio or transport failure.
    #[error("MCP transport error: {0}")]
    Transport(String),
}

impl From<McpServerError> for McpError {
    fn from(err: McpServerError) -> Self {
        match err {
            McpServerError::InvalidInput(msg)
            | McpServerError::CeilingViolation(msg)
            | McpServerError::UnknownTool(msg) => McpError::invalid_params(msg, None),
            McpServerError::Broker(broker_err) => {
                if is_caller_fault(&broker_err) {
                    McpError::invalid_params(broker_err.to_string(), None)
                } else if matches!(broker_err, BrokerError::NotRunning) {
                    // The broker stopped while this call was in flight: the shared daemon exits on
                    // idle timeout or on an operator signal, and the transport then closes. Saying
                    // so is the difference between "the swarm is gone" and an unattributed
                    // transport failure.
                    McpError::internal_error(
                        format!(
                            "WorkBee broker stopped while this call was in flight ({broker_err}); \
                             retry to let a client start it again, or run `workbee broker start`"
                        ),
                        None,
                    )
                } else {
                    McpError::internal_error(broker_err.to_string(), None)
                }
            }
            McpServerError::Core(core_err) => McpError::internal_error(core_err.to_string(), None),
            McpServerError::Serialization(ser_err) => {
                McpError::internal_error(ser_err.to_string(), None)
            }
            McpServerError::Transport(msg) => McpError::internal_error(msg, None),
        }
    }
}

/// Returns `true` when a broker failure was caused by the caller's request rather than the broker.
///
/// Failures reported by a remote broker reach the client as
/// `BrokerError::InvalidRequest("<protocol code>: <message>")` (see
/// `workbee_broker::protocol::Response::into_result`), so the stable protocol code prefix is the
/// only reliable discriminator for those.
fn is_caller_fault(err: &BrokerError) -> bool {
    match err {
        BrokerError::TooManySkills { .. } | BrokerError::SessionNotFound(_) => true,
        BrokerError::Core(
            CoreError::PolicyDenied { .. }
            | CoreError::PathOutsideRoot { .. }
            | CoreError::OutsideScopePaths { .. }
            | CoreError::SensitivePathBlocked { .. },
        ) => true,
        BrokerError::InvalidRequest(message) => {
            let code = message.split_once(':').map_or("", |(code, _)| code.trim());
            matches!(
                code,
                error_code::INVALID_REQUEST
                    | error_code::TOO_MANY_SKILLS
                    | error_code::POLICY_DENIED
                    | error_code::SESSION_NOT_FOUND
            )
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stopped_broker_names_the_reason_in_the_tool_error() {
        let error = McpError::from(McpServerError::Broker(BrokerError::NotRunning));
        assert_eq!(error.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
        assert!(
            error.message.contains("WorkBee broker stopped"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("no workbee broker"),
            "{}",
            error.message
        );
    }

    #[test]
    fn a_caller_fault_stays_an_invalid_request_instead_of_a_broker_failure() {
        let error = McpError::from(McpServerError::Broker(BrokerError::SessionNotFound(
            "sess_1".to_string(),
        )));
        assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    }
}
