//! Stable ACP v1 agent entrypoint, thin stdio shim, and optional v2 router hook.

pub use agent_client_protocol as protocol;

/// Agent name reported during ACP `initialize`.
pub const AGENT_NAME: &str = "workbee";

/// Agent version reported during ACP `initialize`.
pub const AGENT_VERSION: &str = env!("CARGO_PKG_VERSION");
