//! `workbee` (no arguments): the ACP v1 stdio shim, plus `workbee mcp`.
//!
//! Both modes are thin protocol faces over the local broker. They build an explicit
//! [`workbee_broker::BrokerLauncher`] whose spawner re-executes *this* executable, so a single
//! installed binary can start the daemon it talks to.

use std::process::ExitCode;

use workbee_acp::{AcpAgent, AcpDefaults, AcpOverrides, StdioShim};
use workbee_mcp::OrchestratorMcpServer;

/// Serves ACP v1 over stdin/stdout until the client disconnects.
///
/// Launch defaults come from the `[acp]` section of config.toml, with `overrides` (launch flags
/// and their environment variables) taking precedence.
pub async fn run_acp(overrides: AcpOverrides) -> ExitCode {
    let context = match crate::context::RuntimeContext::load(None) {
        Ok(context) => context,
        Err(err) => return config_failure(err),
    };
    let defaults = match AcpDefaults::resolve(&context.config().acp, overrides) {
        Ok(defaults) => defaults,
        Err(err) => {
            eprintln!("workbee: {err}");
            return ExitCode::FAILURE;
        }
    };
    let launcher = match context.launcher() {
        Ok(launcher) => launcher,
        Err(err) => return self_exec_failure(err),
    };
    let agent = AcpAgent::with_launcher(context.config().clone(), launcher).with_defaults(defaults);
    match StdioShim::new(agent).run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("workbee: ACP session failed: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Serves the Orchestrator MCP server over stdin/stdout until the client disconnects.
pub async fn run_mcp() -> ExitCode {
    let context = match crate::context::RuntimeContext::load(None) {
        Ok(context) => context,
        Err(err) => return config_failure(err),
    };
    let launcher = match context.launcher() {
        Ok(launcher) => launcher,
        Err(err) => return self_exec_failure(err),
    };
    let server = OrchestratorMcpServer::new(launcher, context.config().clone());
    match server.serve_stdio().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("workbee: MCP server failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn config_failure(err: workbee_core::CoreError) -> ExitCode {
    eprintln!("workbee: configuration error: {err}");
    ExitCode::FAILURE
}

fn self_exec_failure(err: std::io::Error) -> ExitCode {
    eprintln!("workbee: cannot resolve the current executable to start the broker: {err}");
    ExitCode::FAILURE
}
