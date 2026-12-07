//! `workbee` (no arguments): the ACP v1 stdio shim, plus `workbee mcp`.
//!
//! Both modes are thin protocol faces over the local broker. They build an explicit
//! [`workbee_broker::BrokerLauncher`] whose spawner re-executes *this* executable, so a single
//! installed binary can start the daemon it talks to.

use std::process::ExitCode;

use workbee_acp::{AcpAgent, AcpDefaults, AcpOverrides, StdioShim};
use workbee_broker::BrokerLauncher;
use workbee_broker::broker::runtime_paths_from_env;
use workbee_core::{EnvOverrides, WorkbeeConfig};
use workbee_mcp::OrchestratorMcpServer;

/// Serves ACP v1 over stdin/stdout until the client disconnects.
///
/// Launch defaults come from the `[acp]` section of config.toml, with `overrides` (launch flags
/// and their environment variables) taking precedence.
///
/// A configuration or storage failure must not stop the handshake: on a fresh host (no
/// config file, no data directory yet) `initialize` has to succeed so the client can offer the
/// terminal-auth setup (`workbee init`). The ACP mode therefore falls back to the default
/// configuration (still honouring `WORKBEE_LLM_*` overrides) and warns on stderr; the broker
/// daemon loads the real configuration itself when the first prompt needs it.
pub async fn run_acp(overrides: AcpOverrides) -> ExitCode {
    let (config, launcher) = match crate::context::RuntimeContext::load(None) {
        Ok(context) => match context.launcher() {
            Ok(launcher) => (context.config().clone(), launcher),
            Err(err) => return self_exec_failure(err),
        },
        Err(err) => {
            eprintln!(
                "workbee: configuration error: {err}; serving ACP with default configuration"
            );
            fallback_acp_parts()
        }
    };
    let defaults = match AcpDefaults::resolve(&config.acp, overrides) {
        Ok(defaults) => defaults,
        Err(err) => {
            eprintln!("workbee: {err}");
            return ExitCode::FAILURE;
        }
    };
    let agent = AcpAgent::with_launcher(config, launcher).with_defaults(defaults);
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

/// Default ACP parts for hosts whose configuration/storage cannot be loaded.
///
/// The parsed file wins when only the storage layout failed (for example an unmounted
/// `/Volumes/...` data directory on macOS); otherwise built-in defaults apply, with the
/// `WORKBEE_LLM_BASE_URL`/`WORKBEE_LLM_MODEL` overrides still folded in so an env-configured
/// endpoint keeps working. The launcher keeps the self-exec spawner; if even that cannot be
/// resolved, the stock launcher remains and the first prompt reports the broker failure by
/// name instead of the handshake failing here.
fn fallback_acp_parts() -> (WorkbeeConfig, BrokerLauncher) {
    let env = EnvOverrides::from_process_env();
    let config = match WorkbeeConfig::load_with_env(&env) {
        Ok(loaded) => loaded.config,
        Err(_) => {
            let mut config = WorkbeeConfig::default();
            if let Some(url) = env.llm_base_url.clone() {
                config.llm.base_url = Some(url);
            }
            if let Some(model) = env.llm_model.clone() {
                config.llm.model = model;
            }
            config
        }
    };
    let runtime = runtime_paths_from_env();
    let launcher = match crate::context::self_spawner() {
        Ok(spawner) => BrokerLauncher::new(runtime).with_spawner(spawner),
        Err(err) => {
            tracing::warn!(error = %err, "cannot resolve the current executable for the broker spawner");
            BrokerLauncher::new(runtime)
        }
    };
    (config, launcher)
}

fn self_exec_failure(err: std::io::Error) -> ExitCode {
    eprintln!("workbee: cannot resolve the current executable to start the broker: {err}");
    ExitCode::FAILURE
}
