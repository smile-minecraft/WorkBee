//! Per-connection ACP session registry and the broker links it drives.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use workbee_broker::protocol::{CancelSessionParams, SpawnTask};
use workbee_broker::{BrokerClient, BrokerError, BrokerLauncher};
use workbee_core::WorkbeeConfig;

use crate::error::AcpError;
use crate::options::ResolvedSession;

/// One ACP session and the broker run it is currently driving.
#[derive(Debug)]
struct SessionEntry {
    resolved: ResolvedSession,
    broker_session: Option<String>,
    running: bool,
    /// Cancellation handle of the running turn, if any.
    ///
    /// The broker admits a session asynchronously, so a `session/cancel` that arrives before
    /// [`ConnectionState::attach_broker_session`] has no broker id to address yet. The token exists
    /// from the moment the turn starts, so such a cancellation is still delivered instead of
    /// silently dropped, which would let the run continue to completion.
    cancel: Option<tokio_util::sync::CancellationToken>,
}

/// Shared state for one ACP connection: configuration, broker link, and session registry.
///
/// Every method is synchronous except the broker helpers, and no lock is ever held across an
/// await, so the dispatch loop can serve `session/cancel` while a prompt is streaming.
#[derive(Debug)]
pub struct ConnectionState {
    config: WorkbeeConfig,
    launcher: BrokerLauncher,
    sessions: Mutex<BTreeMap<String, SessionEntry>>,
    subagents: AtomicBool,
    closed: AtomicBool,
    next_session: AtomicU64,
}

impl ConnectionState {
    /// Builds a connection state over `config` and `launcher`.
    pub fn new(config: WorkbeeConfig, launcher: BrokerLauncher) -> Self {
        Self {
            config,
            launcher,
            sessions: Mutex::new(BTreeMap::new()),
            subagents: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            next_session: AtomicU64::new(0),
        }
    }

    /// Returns the configuration this connection enforces.
    pub fn config(&self) -> &WorkbeeConfig {
        &self.config
    }

    /// Records whether the client advertised `clientCapabilities.subagents`.
    pub fn set_subagent_capability(&self, capable: bool) {
        self.subagents.store(capable, Ordering::SeqCst);
    }

    /// Returns whether `session/update` may carry `subagent_update` entries.
    pub fn subagents_enabled(&self) -> bool {
        self.subagents.load(Ordering::SeqCst)
    }

    /// Marks this connection closed; further prompts are refused.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    /// Returns whether the connection already reached its close callback.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Registers a validated session and returns its ACP session id.
    pub fn open_session(&self, resolved: ResolvedSession) -> Result<String, AcpError> {
        if self.is_closed() {
            return Err(AcpError::Closed);
        }
        let index = self.next_session.fetch_add(1, Ordering::SeqCst) + 1;
        let session_id = format!("acp-{index}");
        let mut sessions = self.sessions();
        sessions.insert(
            session_id.clone(),
            SessionEntry {
                resolved,
                broker_session: None,
                running: false,
                cancel: None,
            },
        );
        Ok(session_id)
    }

    /// Marks a prompt as running and returns the resolved settings plus the broker task.
    pub fn begin_prompt(
        &self,
        session_id: &str,
        prompt: String,
    ) -> Result<(ResolvedSession, SpawnTask), AcpError> {
        if self.is_closed() {
            return Err(AcpError::Closed);
        }
        let mut sessions = self.sessions();
        let entry = sessions
            .get_mut(session_id)
            .ok_or_else(|| AcpError::UnknownSession(session_id.to_string()))?;
        if entry.running {
            return Err(AcpError::PromptInProgress(session_id.to_string()));
        }
        entry.running = true;
        // A previous turn's broker session is settled; keeping it would let a `session/cancel`
        // address the finished run instead of this one.
        entry.broker_session = None;
        entry.cancel = Some(tokio_util::sync::CancellationToken::new());
        let task = entry.resolved.spawn_task(prompt);
        Ok((entry.resolved.clone(), task))
    }

    /// Returns the cancellation token of the turn currently running for `session_id`.
    ///
    /// Present from the moment the turn starts, so a cancel that arrives before the broker session
    /// id is known still reaches the turn.
    pub fn cancel_token(&self, session_id: &str) -> Option<tokio_util::sync::CancellationToken> {
        self.sessions()
            .get(session_id)
            .and_then(|entry| entry.cancel.clone())
    }

    /// Requests cancellation of the turn running for `session_id`, if any.
    ///
    /// Returns the broker session id when one is already attached so the caller can cancel it over
    /// IPC; when the turn has not been admitted yet the token is still raised and the turn cancels
    /// as soon as it learns its broker id.
    pub fn request_cancel(&self, session_id: &str) -> Option<String> {
        let mut sessions = self.sessions();
        let entry = sessions.get_mut(session_id)?;
        if let Some(cancel) = entry.cancel.as_ref() {
            cancel.cancel();
        }
        entry.broker_session.clone()
    }

    /// Associates the running ACP session with the broker session that serves it.
    pub fn attach_broker_session(
        &self,
        session_id: &str,
        broker_session: &str,
    ) -> Result<(), AcpError> {
        let mut sessions = self.sessions();
        let entry = sessions
            .get_mut(session_id)
            .ok_or_else(|| AcpError::UnknownSession(session_id.to_string()))?;
        entry.broker_session = Some(broker_session.to_string());
        Ok(())
    }

    /// Clears the running flag once a prompt turn settled.
    pub fn finish_prompt(&self, session_id: &str) {
        let mut sessions = self.sessions();
        if let Some(entry) = sessions.get_mut(session_id) {
            entry.running = false;
            entry.cancel = None;
        }
    }

    /// Returns every broker session that is still attached to this connection.
    pub fn live_broker_sessions(&self) -> Vec<String> {
        self.sessions()
            .values()
            .filter_map(|entry| entry.broker_session.clone())
            .collect()
    }

    /// Opens an IPC connection, starting the daemon when none is listening.
    pub async fn connect_or_spawn(&self) -> Result<BrokerClient, AcpError> {
        Ok(self.launcher.connect_or_spawn().await?)
    }

    /// Opens an IPC connection to an already running daemon.
    ///
    /// Cancellation never starts a broker: a shim that is shutting down must not spawn work.
    pub async fn connect(&self) -> Result<BrokerClient, AcpError> {
        Ok(BrokerClient::connect(self.launcher.runtime()).await?)
    }

    /// Starts the daemon when it is not already listening and returns whether one was needed.
    pub async fn ensure_broker(&self) -> Result<bool, AcpError> {
        if BrokerClient::connect(self.launcher.runtime()).await.is_ok() {
            return Ok(false);
        }
        self.launcher.connect_or_spawn().await?;
        Ok(true)
    }

    /// Cancels one broker session without removing its worktree.
    pub async fn cancel_broker_session(
        &self,
        broker_session: &str,
    ) -> Result<Vec<String>, AcpError> {
        let mut client = match self.connect().await {
            Ok(client) => client,
            Err(AcpError::Broker(BrokerError::NotRunning)) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let result = client
            .cancel_session(CancelSessionParams {
                session_ids: vec![broker_session.to_string()],
                cleanup_worktrees: false,
            })
            .await?;
        Ok(result
            .cancellations
            .into_iter()
            .filter(|outcome| outcome.cancelled)
            .map(|outcome| outcome.session_id)
            .collect())
    }

    /// Cancels every broker session still attached to this connection.
    ///
    /// Used by the close callback and by the stdio shim's signal handler so a vanished client
    /// never leaves a running agent loop consuming tokens.
    pub async fn cancel_all(&self) -> Result<Vec<String>, AcpError> {
        let sessions = self.live_broker_sessions();
        if sessions.is_empty() {
            return Ok(Vec::new());
        }
        let mut client = match self.connect().await {
            Ok(client) => client,
            Err(AcpError::Broker(BrokerError::NotRunning)) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let result = client
            .cancel_session(CancelSessionParams {
                session_ids: sessions,
                cleanup_worktrees: false,
            })
            .await?;
        Ok(result
            .cancellations
            .into_iter()
            .filter(|outcome| outcome.cancelled)
            .map(|outcome| outcome.session_id)
            .collect())
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, SessionEntry>> {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tempfile::{TempDir, tempdir_in};
    use workbee_broker::RuntimePaths;
    use workbee_core::PolicyProfile;

    use super::*;

    /// Returns the state plus the temp directory that keeps its runtime path valid.
    fn state() -> (ConnectionState, TempDir) {
        let tmp = tempdir_in("/tmp").expect("short /tmp dir for the UDS path");
        let runtime = RuntimePaths::new(tmp.path().join("runtime"));
        (
            ConnectionState::new(WorkbeeConfig::default(), BrokerLauncher::new(runtime)),
            tmp,
        )
    }

    fn resolved() -> ResolvedSession {
        ResolvedSession {
            cwd: PathBuf::from("/tmp"),
            profile: PolicyProfile::Scout,
            scope_paths: Vec::new(),
            model: None,
            project_id: None,
            work_id: None,
            skills: Vec::new(),
            use_worktree: false,
            keep_worktree: false,
            max_steps: 4,
            timeout_secs: 30,
            max_context_tokens: 2_000,
            clamped: Vec::new(),
            mcp_servers: 0,
        }
    }

    #[test]
    fn prompt_requires_the_session_and_runs_once_at_a_time() {
        let (state, _tmp) = state();
        assert!(matches!(
            state.begin_prompt("missing", "hi".to_string()),
            Err(AcpError::UnknownSession(_))
        ));

        let session = state.open_session(resolved()).expect("open session");
        let (_, task) = state
            .begin_prompt(&session, "hi".to_string())
            .expect("begin");
        assert_eq!(task.max_steps, Some(4));
        assert!(matches!(
            state.begin_prompt(&session, "again".to_string()),
            Err(AcpError::PromptInProgress(_))
        ));

        state.finish_prompt(&session);
        state
            .begin_prompt(&session, "again".to_string())
            .expect("begin again");
    }

    #[test]
    fn closing_the_connection_refuses_new_work() {
        let (state, _tmp) = state();
        state.close();
        assert!(matches!(
            state.open_session(resolved()),
            Err(AcpError::Closed)
        ));
    }

    #[tokio::test]
    async fn cancelling_without_a_broker_is_a_no_op() {
        let (state, _tmp) = state();
        assert_eq!(
            state.cancel_all().await.expect("no broker"),
            Vec::<String>::new()
        );
        state
            .cancel_broker_session("sess_missing")
            .await
            .expect("no broker");
    }
}
