//! Stable ACP v1 agent entrypoint, thin stdio shim, and optional v2 router hook.
//!
//! The crate has three layers:
//!
//! - [`options`] is the safety boundary: it parses `_meta.workbee`, applies the launch defaults
//!   (`[acp]` in `config.toml`, overridden by `--default-profile`, `--max-profile`,
//!   `--scope-to-cwd`, `--keep-worktree`), rejects values the client may not request, and clamps
//!   every ceiling to the local `config.toml`.
//! - [`config_options`] exposes `profile` and `budget` through standard
//!   `session/set_config_option`; [`directive`] parses the narrowing-only
//!   `<!-- workbee: {...} -->` prompt directive; [`delivery`] tells the client in plain text where
//!   an `editor` turn left its changes.
//! - [`agent`] is the protocol face: it answers `initialize` (advertising the `workbee init`
//!   terminal auth method), `authenticate`, `session/new`, `session/prompt` and
//!   `session/cancel` by driving one broker session per prompt turn.
//! - [`shim`] is the process entry point: it starts the broker when needed and serves ACP over
//!   stdin/stdout, cancelling this connection's sessions when the peer disappears.

pub use agent_client_protocol as protocol;

pub mod agent;
pub mod config_options;
pub mod delivery;
pub mod directive;
pub mod error;
pub mod mapping;
pub mod options;
pub mod shim;
pub mod state;

pub use agent::{AcpAgent, TERMINAL_AUTH_METHOD_ID, terminal_auth_method};
pub use error::AcpError;
pub use options::{
    AcpDefaults, AcpOverrides, META_KEY, ResolvedSession, SessionOptions, SessionSettings,
};
pub use shim::StdioShim;
pub use state::ConnectionState;

/// Agent name reported during ACP `initialize`.
pub const AGENT_NAME: &str = "workbee";

/// Agent version reported during ACP `initialize`.
pub const AGENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    #[test]
    fn agent_identity_matches_the_crate_metadata() {
        assert_eq!(super::AGENT_NAME, "workbee");
        assert!(!super::AGENT_VERSION.is_empty());
    }
}
