//! Thin stdio shim: serve ACP over a transport, starting the broker on demand.
//!
//! The shim deliberately owns no protocol logic. It reuses the broker's single-instance lock
//! through [`BrokerLauncher`] so a second shim never starts a second daemon, and it cancels every
//! session of this connection when the client goes away (`stdin` EOF or `SIGTERM`).
//!
//! The broker is *not* started before serving: `initialize` (and the `auth_required` answer to
//! `session/new` on an unconfigured host) must succeed even when no configuration file exists,
//! the default data directory has never been created, or the broker cannot start. The first
//! prompt starts the daemon through the same `connect_or_spawn` path every other client uses.

use std::future::Future;
use std::sync::Arc;

use agent_client_protocol::{Agent, ConnectTo, Stdio};

use crate::agent::AcpAgent;
use crate::error::AcpError;

/// ACP stdio entry point used by the `workbee` binary.
#[derive(Debug)]
pub struct StdioShim {
    agent: AcpAgent,
}

impl StdioShim {
    /// Wraps an agent in the stdio shim.
    pub fn new(agent: AcpAgent) -> Self {
        Self { agent }
    }

    /// Loads configuration from the environment and serves ACP over stdin/stdout.
    pub async fn from_env() -> Result<(), AcpError> {
        let agent = AcpAgent::from_env()?;
        Self::new(agent).run().await
    }

    /// Serves ACP over stdin/stdout until EOF, `SIGTERM` or `SIGINT`.
    pub async fn run(self) -> Result<(), AcpError> {
        self.run_with(Stdio::new(), shutdown_signal()).await
    }

    /// Serves ACP over an explicit transport and shutdown trigger.
    ///
    /// `shutdown` is injected so tests can drive the `SIGTERM` path without sending a real
    /// signal, and so embedders can tie the shim to their own lifecycle.
    pub async fn run_with<S>(
        self,
        transport: impl ConnectTo<Agent> + 'static,
        shutdown: S,
    ) -> Result<(), AcpError>
    where
        S: Future<Output = ()> + Send,
    {
        let state = Arc::clone(self.agent.state());
        // Deliberately no broker start here: serving must begin (and answer `initialize`)
        // even on a host where the broker cannot start. `session/prompt` connects through
        // `connect_or_spawn`, which starts the daemon on first use.

        let served = self.agent.connect_to(transport);
        tokio::pin!(served);
        tokio::select! {
            result = &mut served => result,
            () = shutdown => {
                // The peer is gone: cancel this connection's sessions before exiting so no agent
                // loop keeps running without a reader.
                state.close();
                match state.cancel_all().await {
                    Ok(cancelled) => tracing::info!(
                        sessions = cancelled.len(),
                        "cancelled broker sessions after a shutdown signal"
                    ),
                    Err(err) => tracing::warn!(
                        error = %err,
                        "failed to cancel broker sessions after a shutdown signal"
                    ),
                }
                Ok(())
            }
        }
    }
}

/// Resolves on `SIGTERM` or `SIGINT`.
async fn shutdown_signal() {
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(err) => {
                tracing::warn!(error = %err, "SIGTERM handler is unavailable");
                std::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        () = terminate => {}
        result = tokio::signal::ctrl_c() => {
            if let Err(err) = result {
                tracing::warn!(error = %err, "SIGINT handler is unavailable");
                std::future::pending::<()>().await;
            }
        }
    }
}
