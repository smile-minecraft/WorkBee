//! Per-connection ACP session registry and the broker links it drives.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use workbee_broker::protocol::{CancelSessionParams, SpawnTask};
use workbee_broker::{BrokerClient, BrokerError, BrokerLauncher};
use workbee_core::{Budget, PolicyProfile, WorkbeeConfig};

use crate::directive::{PromptDirective, narrow_scope, parse_prompt};
use crate::error::{AcpError, auth_required_message};
use crate::options::{
    AcpDefaults, ResolvedSession, SessionOptions, SessionSettings, resolve_session, validate_skills,
};

/// Everything `session/new` asked for, kept raw so every later change re-runs the full
/// validation instead of patching an already resolved session.
#[derive(Debug, Clone)]
pub struct SessionRequest {
    /// Working directory exactly as the client sent it.
    pub cwd: PathBuf,
    /// Parsed `_meta.workbee` options (tracking fields are updated by prompt directives).
    pub options: SessionOptions,
    /// Number of client-offered `mcpServers` (reported only).
    pub mcp_servers: usize,
    /// Optional per-session system instructions supplied via ACP `session/new.systemPrompt`.
    pub system_prompt_append: Option<String>,
    /// Validated additional read-only roots supplied via ACP `session/new.additionalDirectories`.
    pub additional_directories: Vec<PathBuf>,
}

/// A config option change requested through `session/set_config_option`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigChange {
    /// Switch the unified read-only switch (`readOnly` config option).
    ReadOnly(bool),
    /// Deprecated `profile` config option; folds into [`ConfigChange::ReadOnly`].
    Profile(PolicyProfile),
    /// Switch the execution budget preset.
    Budget(Budget),
    /// Toggle whether the session may publish through `tools.publishPr`.
    AllowPublishPr(bool),
}

/// One ACP session and the broker run it is currently driving.
#[derive(Debug)]
struct SessionEntry {
    request: SessionRequest,
    settings: SessionSettings,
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
    /// Finished turns (request, result), oldest first, capped at `[acp] carry_turns`.
    history: std::collections::VecDeque<(String, String)>,
    /// Request text of the running turn, recorded into `history` when it finishes.
    pending_prompt: Option<String>,
}

/// Appends earlier turns before `prompt` so a follow-up has the conversation's context.
///
/// Each broker session starts from a fresh frozen prefix, so the history travels in the dynamic
/// task text and never disturbs the shared KV-cache prefix. Render order matters for that cache:
/// old turns come first, oldest to newest, and the new request sits at the very end. Turn N+1
/// therefore repeats turn N's history bytes verbatim, and the provider's prefix cache only has to
/// process the newly appended turn instead of re-reading the whole conversation.
fn with_history(
    history: &std::collections::VecDeque<(String, String)>,
    prompt: &str,
    max_prompt_chars: usize,
    max_result_chars: usize,
) -> String {
    if history.is_empty() {
        return prompt.to_string();
    }
    let clip = |text: &str, max: usize| {
        let mut clipped: String = text.trim().chars().take(max).collect();
        if text.trim().chars().count() > max {
            clipped.push_str(" …");
        }
        clipped
    };
    let mut out =
        String::from("Earlier turns of this conversation, oldest first, for context only:\n");
    for (index, (request, result)) in history.iter().enumerate() {
        let turn = index + 1;
        out.push_str(&format!(
            "\n[turn {turn} request]\n{}\n[turn {turn} result]\n{}\n",
            clip(request, max_prompt_chars.max(1)),
            clip(result, max_result_chars.max(1))
        ));
    }
    out.push_str("\n---\nCurrent request:\n");
    out.push_str(prompt);
    out
}

/// Shared state for one ACP connection: configuration, broker link, and session registry.
///
/// Every method is synchronous except the broker helpers, and no lock is ever held across an
/// await, so the dispatch loop can serve `session/cancel` while a prompt is streaming.
#[derive(Debug)]
pub struct ConnectionState {
    config: WorkbeeConfig,
    launcher: BrokerLauncher,
    defaults: AcpDefaults,
    sessions: Mutex<BTreeMap<String, SessionEntry>>,
    subagents: AtomicBool,
    closed: AtomicBool,
    next_session: AtomicU64,
    /// `clientInfo` (name, version) from `initialize`, reported as the caller of every bee.
    client_info: Mutex<Option<(String, String)>>,
}

impl ConnectionState {
    /// Builds a connection state over `config` and `launcher` with fail-closed launch defaults.
    pub fn new(config: WorkbeeConfig, launcher: BrokerLauncher) -> Self {
        Self::with_defaults(config, launcher, AcpDefaults::default())
    }

    /// Builds a connection state with explicit launch defaults (`--default-profile` and friends).
    pub fn with_defaults(
        config: WorkbeeConfig,
        launcher: BrokerLauncher,
        defaults: AcpDefaults,
    ) -> Self {
        Self {
            config,
            launcher,
            defaults,
            sessions: Mutex::new(BTreeMap::new()),
            subagents: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            next_session: AtomicU64::new(0),
            client_info: Mutex::new(None),
        }
    }

    /// Returns the configuration this connection enforces.
    pub fn config(&self) -> &WorkbeeConfig {
        &self.config
    }

    /// Returns the broker launcher this connection uses.
    pub fn launcher(&self) -> &BrokerLauncher {
        &self.launcher
    }

    /// Returns the launch defaults every session of this connection is bounded by.
    pub fn defaults(&self) -> &AcpDefaults {
        &self.defaults
    }

    /// Returns whether any LLM endpoint is configured at all.
    pub fn llm_configured(&self) -> bool {
        self.config.llm.is_enabled()
    }

    /// Returns whether `profile` resolves to a concrete LLM endpoint.
    ///
    /// A profile-only override (for example only `[llm.profiles.scout]` set) leaves the other
    /// profiles without an endpoint even though the configuration is enabled overall, so the
    /// session gate checks the resolved profile instead of the global flag.
    pub fn llm_configured_for(&self, profile: PolicyProfile) -> bool {
        self.config.llm.resolve(profile, None).is_some()
    }

    /// Validates a `session/new` request and returns its resolved settings.
    pub fn resolve(
        &self,
        request: &SessionRequest,
        settings: SessionSettings,
    ) -> Result<ResolvedSession, AcpError> {
        let mut resolved = resolve_session(
            &request.cwd,
            &request.options,
            settings,
            request.mcp_servers,
            &self.config,
            &self.defaults,
        )?;
        resolved.system_prompt_append = request.system_prompt_append.clone();
        resolved.additional_directories = request.additional_directories.clone();
        Ok(resolved)
    }

    /// Records whether the client advertised `clientCapabilities.subagents`.
    pub fn set_subagent_capability(&self, capable: bool) {
        self.subagents.store(capable, Ordering::SeqCst);
    }

    /// Records the client's `initialize.clientInfo`.
    pub fn set_client_info(&self, name: String, version: String) {
        *self
            .client_info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((name, version));
    }

    fn caller(&self) -> workbee_broker::protocol::CallerInfo {
        let info = self
            .client_info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        workbee_broker::local_caller(
            workbee_broker::protocol::CallerKind::Acp,
            info.as_ref().map(|(name, _)| name.clone()),
            info.map(|(_, version)| version),
            None,
        )
    }

    /// Records the finished turn's result so later turns can replay it (`[acp] carry_turns`).
    pub fn record_turn(&self, session_id: &str, result: &str) {
        let carry = self.config.acp.carry_turns;
        let mut sessions = self.sessions();
        let Some(entry) = sessions.get_mut(session_id) else {
            return;
        };
        let Some(prompt) = entry.pending_prompt.take() else {
            return;
        };
        if carry == 0 {
            return;
        }
        entry.history.push_back((prompt, result.to_string()));
        while entry.history.len() > carry {
            entry.history.pop_front();
        }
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

    /// Validates and registers a session; returns its ACP session id and resolved settings.
    pub fn open_session(
        &self,
        request: SessionRequest,
    ) -> Result<(String, ResolvedSession), AcpError> {
        if self.is_closed() {
            return Err(AcpError::Closed);
        }
        let settings = SessionSettings::default();
        let resolved = self.resolve(&request, settings)?;
        // Without an LLM endpoint no bee can run: refuse the session with `auth_required`
        // (`-32000`) naming the terminal-auth setup instead of admitting a session that can
        // only fail later inside the broker. Option validation above still runs first.
        if !self.llm_configured_for(resolved.profile) {
            return Err(AcpError::AuthRequired(auth_required_message()));
        }
        let index = self.next_session.fetch_add(1, Ordering::SeqCst) + 1;
        let session_id = format!("acp-{index}");
        let mut sessions = self.sessions();
        sessions.insert(
            session_id.clone(),
            SessionEntry {
                request,
                settings,
                resolved: resolved.clone(),
                broker_session: None,
                running: false,
                cancel: None,
                history: std::collections::VecDeque::new(),
                pending_prompt: None,
            },
        );
        Ok((session_id, resolved))
    }

    /// Applies a `session/set_config_option` change and returns the re-resolved session.
    ///
    /// The change is validated exactly like `session/new` (profile ceiling, `--scope-to-cwd`,
    /// clamping); a rejected change leaves the session untouched. A running turn keeps the
    /// settings it was admitted with, so changes are refused until it settles.
    pub fn set_config(
        &self,
        session_id: &str,
        change: ConfigChange,
    ) -> Result<ResolvedSession, AcpError> {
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
        let mut settings = entry.settings;
        match change {
            ConfigChange::ReadOnly(read_only) => {
                settings.read_only = Some(read_only);
                settings.profile = None;
            }
            ConfigChange::Profile(profile) => {
                settings.read_only = Some(profile.is_read_only());
                settings.profile = Some(profile);
            }
            ConfigChange::Budget(budget) => settings.budget = budget,
            ConfigChange::AllowPublishPr(allow) => settings.allow_publish_pr = Some(allow),
        }
        let resolved = self.resolve(&entry.request, settings)?;
        entry.settings = settings;
        entry.resolved = resolved.clone();
        Ok(resolved)
    }

    /// Marks a prompt as running and returns the turn's settings plus the broker task.
    ///
    /// A leading `<!-- workbee: {...} -->` directive is stripped from `prompt` before it reaches
    /// the broker. Its tracking fields persist on the session; its `skills` and `scopePaths` only
    /// shape this turn and can only narrow what the session already allows.
    pub fn begin_prompt(
        &self,
        session_id: &str,
        prompt: String,
    ) -> Result<(ResolvedSession, SpawnTask), AcpError> {
        self.begin_prompt_with_images(session_id, prompt, Vec::new())
    }

    /// Same as [`Self::begin_prompt`], with inline images admitted from this ACP turn.
    pub fn begin_prompt_with_images(
        &self,
        session_id: &str,
        prompt: String,
        images: Vec<workbee_broker::protocol::ImageRef>,
    ) -> Result<(ResolvedSession, SpawnTask), AcpError> {
        if self.is_closed() {
            return Err(AcpError::Closed);
        }
        let parsed = parse_prompt(&prompt);
        for warning in &parsed.warnings {
            tracing::warn!(%session_id, %warning, "prompt directive kept as plain text");
        }
        if parsed.text.trim().is_empty() {
            return Err(AcpError::Options(
                "prompt must contain text besides the workbee directive".to_string(),
            ));
        }
        let mut sessions = self.sessions();
        let entry = sessions
            .get_mut(session_id)
            .ok_or_else(|| AcpError::UnknownSession(session_id.to_string()))?;
        if entry.running {
            return Err(AcpError::PromptInProgress(session_id.to_string()));
        }
        let mut turn = match parsed.directive {
            Some(directive) => self.apply_directive(entry, directive),
            None => entry.resolved.clone(),
        };
        // Enforce non-git editor restriction at prompt time (not `session/new`) so clients can
        // open a session in a non-git directory and switch to `scout`/`verifier` first.
        if turn.profile == PolicyProfile::Editor
            && !self.config.permissions.allow_non_git_editor
            && workbee_broker::worktree::git_toplevel(&turn.cwd)
                .ok()
                .flatten()
                .is_none()
        {
            return Err(AcpError::Options(format!(
                "editor profile requires a git repository when [permissions].allow_non_git_editor \
                 is false, but cwd '{}' is not inside a git work tree",
                turn.cwd.display()
            )));
        }
        // A directive that stayed plain text is reported too, so a client sees why nothing applied.
        turn.ignored_directives.extend(
            parsed
                .warnings
                .iter()
                .map(|warning| format!("directive: {warning}")),
        );
        for ignored in &turn.ignored_directives {
            tracing::warn!(%session_id, directive = %ignored, "prompt directive field ignored");
        }
        entry.running = true;
        // A previous turn's broker session is settled; keeping it would let a `session/cancel`
        // address the finished run instead of this one.
        entry.broker_session = None;
        entry.cancel = Some(tokio_util::sync::CancellationToken::new());
        let prompt = with_history(
            &entry.history,
            &parsed.text,
            self.config.acp.carry_prompt_chars,
            self.config.acp.carry_result_chars,
        );
        entry.pending_prompt = Some(parsed.text);
        drop(sessions);
        let mut task = turn.spawn_task(prompt);
        task.caller = Some(self.caller());
        task.images = images;
        // Ask the user before an `editor` ACP bee pushes ([acp] confirm_publish_pr). The broker
        // strips this mark for every other caller kind, so it can never widen the publish
        // ceiling or make an MCP `bee_spawn` bee popup.
        if self.defaults.confirm_publish_pr() && turn.profile == workbee_core::PolicyProfile::Editor
        {
            task.tags.insert(
                workbee_broker::agent::confirmations::CONFIRM_PUBLISH_PR_TAG.to_string(),
                "1".to_string(),
            );
        }
        Ok((turn, task))
    }

    /// Applies a parsed directive: tracking fields persist on the session, the rest is per turn.
    fn apply_directive(
        &self,
        entry: &mut SessionEntry,
        directive: PromptDirective,
    ) -> ResolvedSession {
        let mut ignored = directive.ignored;

        let has_tracking = !directive.tags.is_empty()
            || directive.work_id.is_some()
            || directive.project_id.is_some();
        if has_tracking {
            let mut request = entry.request.clone();
            request.options.tags.extend(directive.tags);
            if let Some(work_id) = directive.work_id {
                request.options.work_id = Some(work_id);
            }
            if let Some(project_id) = directive.project_id {
                request.options.project_id = Some(project_id);
            }
            match self.resolve(&request, entry.settings) {
                Ok(resolved) => {
                    entry.request = request;
                    entry.resolved = resolved;
                }
                Err(err) => ignored.push(format!("tags: {err}")),
            }
        }

        let mut turn = entry.resolved.clone();
        if let Some(branch) = directive.branch_name {
            match workbee_core::validate_branch_name(&branch) {
                Ok(()) => turn.branch_name = Some(branch),
                Err(reason) => ignored.push(format!("branchName: {reason}")),
            }
        }
        if !directive.skills.is_empty() {
            let mut skills = turn.skills.clone();
            for skill in directive.skills {
                if !skills.contains(&skill) {
                    skills.push(skill);
                }
            }
            match validate_skills(&skills, self.config.rules.max_explicit_skills) {
                Ok(()) => turn.skills = skills,
                Err(err) => ignored.push(format!("skills: {err}")),
            }
        }
        if let Some(requested) = directive.scope_paths {
            match narrow_scope(&turn.scope_paths, &requested) {
                Ok(narrowed) => turn.scope_paths = narrowed,
                Err(reason) => ignored.push(format!("scopePaths: {reason}")),
            }
        }
        // Publishing rights only narrow: a directive may turn the session's resolved
        // permission off for this turn, never on — the session resolution (config option,
        // `_meta.workbee`, ACP default, `[permissions] allow_publish_pr` ceiling) stands.
        match directive.allow_publish_pr {
            Some(false) => turn.allow_publish_pr = false,
            Some(true) if !turn.allow_publish_pr => {
                ignored.push(
                    "allowPublishPr: a prompt directive cannot widen the session permission"
                        .to_string(),
                );
            }
            Some(true) | None => {}
        }
        turn.ignored_directives = ignored;
        turn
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
        let client = match self.connect().await {
            Ok(client) => client,
            Err(AcpError::Broker(BrokerError::NotRunning)) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let result = client
            .cancel_session(CancelSessionParams {
                session_ids: vec![broker_session.to_string()],
                batch_ids: Vec::new(),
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
        let client = match self.connect().await {
            Ok(client) => client,
            Err(AcpError::Broker(BrokerError::NotRunning)) => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let result = client
            .cancel_session(CancelSessionParams {
                session_ids: sessions,
                batch_ids: Vec::new(),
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

    /// Short-path tempdir for Unix-socket-length-sensitive tests: prefers `/tmp` (keeps UDS
    /// paths under the limit outside the sandbox), falls back to the default temp dir when
    /// `/tmp` is not writable (inside a sandbox).
    fn short_tempdir() -> std::io::Result<TempDir> {
        match tempdir_in("/tmp") {
            Ok(dir) => Ok(dir),
            Err(_) => tempfile::tempdir(),
        }
    }
    use workbee_broker::RuntimePaths;
    use workbee_core::PolicyProfile;

    use super::*;

    /// Returns the state plus the temp directory that keeps its runtime path valid.
    ///
    /// The configuration carries a (never contacted) LLM endpoint: the scripted runner
    /// replaces the real one, but `session/new` still refuses to open a session for a profile
    /// with no endpoint, exactly as a production connection would.
    fn state() -> (ConnectionState, TempDir) {
        let tmp = short_tempdir().expect("short /tmp dir for the UDS path");
        let runtime = RuntimePaths::new(tmp.path().join("runtime"));
        let mut config = WorkbeeConfig::default();
        config.llm.base_url = Some("http://127.0.0.1:4000/v1".to_string());
        (
            ConnectionState::new(config, BrokerLauncher::new(runtime)),
            tmp,
        )
    }

    fn request() -> SessionRequest {
        SessionRequest {
            cwd: PathBuf::from("/tmp"),
            options: SessionOptions {
                max_steps: Some(4),
                ..SessionOptions::default()
            },
            mcp_servers: 0,
            system_prompt_append: None,
            additional_directories: Vec::new(),
        }
    }

    #[test]
    fn prompt_requires_the_session_and_runs_once_at_a_time() {
        let (state, _tmp) = state();
        assert!(matches!(
            state.begin_prompt("missing", "hi".to_string()),
            Err(AcpError::UnknownSession(_))
        ));

        let (session, _) = state.open_session(request()).expect("open session");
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
            state.open_session(request()),
            Err(AcpError::Closed)
        ));
    }

    #[test]
    fn session_new_without_an_llm_endpoint_is_auth_required() {
        let tmp = short_tempdir().expect("short /tmp dir for the UDS path");
        let runtime = RuntimePaths::new(tmp.path().join("runtime"));
        let unconfigured = ConnectionState::new(
            WorkbeeConfig::default(),
            BrokerLauncher::new(runtime.clone()),
        );
        assert!(!unconfigured.llm_configured());
        let err = unconfigured
            .open_session(request())
            .expect_err("no endpoint anywhere must refuse the session");
        assert!(
            matches!(err, AcpError::AuthRequired(ref message) if message.contains("workbee init")),
            "expected AuthRequired naming the setup, got {err:?}"
        );

        // An endpoint for another profile only does not unlock this session's profile.
        let mut scout_only = WorkbeeConfig::default();
        scout_only.llm.profiles.scout = Some(workbee_core::LlmEndpointOverride {
            base_url: Some("http://127.0.0.1:4000/v1".to_string()),
            ..workbee_core::LlmEndpointOverride::default()
        });
        let scout_only = ConnectionState::new(scout_only, BrokerLauncher::new(runtime));
        assert!(scout_only.llm_configured());
        // The per-profile endpoint serves the read-only default session but never a read-write
        // one, so an editor session still fails closed.
        assert!(scout_only.llm_configured_for(PolicyProfile::Scout));
        assert!(!scout_only.llm_configured_for(PolicyProfile::Editor));
        let read_write = SessionRequest {
            options: SessionOptions {
                read_only: Some(false),
                ..SessionOptions::default()
            },
            ..request()
        };
        assert!(matches!(
            scout_only.open_session(read_write),
            Err(AcpError::AuthRequired(_))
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

    fn editor_like_request(scope: &[&str]) -> SessionRequest {
        // Read-write on /tmp (not a git checkout) exercises narrowing without a repository.
        SessionRequest {
            cwd: PathBuf::from("/tmp"),
            options: SessionOptions {
                read_only: Some(false),
                scope_paths: scope.iter().map(|item| (*item).to_string()).collect(),
                skills: vec!["base".to_string()],
                ..SessionOptions::default()
            },
            mcp_servers: 0,
            system_prompt_append: None,
            additional_directories: Vec::new(),
        }
    }

    #[test]
    fn directives_strip_the_marker_persist_tracking_and_scope_per_turn_settings() {
        let (state, _tmp) = state();
        let (session, _) = state
            .open_session(editor_like_request(&["src/**"]))
            .expect("open");

        let (turn, task) = state
            .begin_prompt(
                &session,
                "<!-- workbee: {\"tags\":{\"workId\":\"SW-42\",\"team\":\"core\"},\
                 \"scopePaths\":[\"src/auth\"],\"skills\":[\"rust-idioms\"],\
                 \"profile\":\"editor\",\"maxSteps\":999} -->\nFix login."
                    .to_string(),
            )
            .expect("begin");
        assert_eq!(task.prompt, "Fix login.");
        assert_eq!(task.profile, Some(PolicyProfile::Editor));
        assert_eq!(task.work_id.as_deref(), Some("SW-42"));
        assert_eq!(task.tags.get("team").map(String::as_str), Some("core"));
        assert_eq!(
            task.scope_paths,
            ["src/auth".to_string(), "src/auth/**".to_string()]
        );
        assert_eq!(task.skills, ["base".to_string(), "rust-idioms".to_string()]);
        assert_eq!(
            task.max_steps,
            Some(WorkbeeConfig::default().limits.default_max_steps)
        );
        let mut ignored: Vec<&str> = turn
            .ignored_directives
            .iter()
            .map(|entry| entry.split(':').next().unwrap_or_default())
            .collect();
        ignored.sort_unstable();
        assert_eq!(ignored, ["maxSteps", "profile"]);
        state.finish_prompt(&session);

        // A later turn without a directive keeps tracking data but not the per-turn narrowing.
        let (turn, task) = state
            .begin_prompt(&session, "Next step.".to_string())
            .expect("begin again");
        assert_eq!(task.work_id.as_deref(), Some("SW-42"));
        assert_eq!(task.tags.get("team").map(String::as_str), Some("core"));
        assert_eq!(task.scope_paths, ["src/**".to_string()]);
        assert_eq!(task.skills, ["base".to_string()]);
        assert!(turn.ignored_directives.is_empty());
    }

    #[test]
    fn directives_cannot_widen_scope_or_exceed_the_skill_ceiling() {
        let (state, _tmp) = state();
        let (session, _) = state
            .open_session(editor_like_request(&["src/**"]))
            .expect("open");
        let (turn, task) = state
            .begin_prompt(
                &session,
                "<!-- workbee: {\"scopePaths\":[\"../etc\"],\"skills\":[\"a\",\"b\",\"c\",\"d\",\"e\",\"f\",\"g\",\"h\"]} --> go"
                    .to_string(),
            )
            .expect("begin");
        assert_eq!(task.scope_paths, ["src/**".to_string()]);
        assert_eq!(task.skills, ["base".to_string()]);
        let fields: Vec<&str> = turn
            .ignored_directives
            .iter()
            .map(|entry| entry.split(':').next().unwrap_or_default())
            .collect();
        assert_eq!(fields, ["skills", "scopePaths"]);
        state.finish_prompt(&session);

        // Invalid tags are ignored instead of failing the turn, and earlier tags survive.
        let (turn, task) = state
            .begin_prompt(
                &session,
                "<!-- workbee: {\"tags\":{\"bad key\":\"x\"}} --> go".to_string(),
            )
            .expect("begin");
        assert!(task.tags.is_empty());
        assert!(turn.ignored_directives[0].starts_with("tags:"));
    }

    #[test]
    fn branch_directives_apply_only_when_valid_and_unprotected() {
        let (state, _tmp) = state();
        let (session, _) = state.open_session(request()).expect("open");

        let (turn, task) = state
            .begin_prompt(
                &session,
                "<!-- workbee: {\"branchName\":\"feat/directive\"} --> go".to_string(),
            )
            .expect("begin");
        assert_eq!(task.branch_name.as_deref(), Some("feat/directive"));
        assert!(turn.ignored_directives.is_empty());
        state.finish_prompt(&session);

        for bad in [
            "main",
            "master",
            "HEAD",
            "refs/heads/main",
            "--evil",
            "a..b",
        ] {
            let (turn, task) = state
                .begin_prompt(
                    &session,
                    format!("<!-- workbee: {{\"branchName\":\"{bad}\"}} --> go"),
                )
                .expect("begin");
            assert!(task.branch_name.is_none(), "{bad}");
            assert!(
                turn.ignored_directives[0].starts_with("branchName:"),
                "{bad}: {:?}",
                turn.ignored_directives
            );
            state.finish_prompt(&session);
        }
    }

    #[test]
    fn directive_may_only_narrow_allow_publish_pr() {
        let (state, _tmp) = state();
        let (session, _) = state.open_session(request()).expect("open");

        // Default (ACP) publishing is on; a directive turns it off for this turn only.
        let (turn, task) = state
            .begin_prompt(
                &session,
                "<!-- workbee: {\"allowPublishPr\": false} -->\ngo".to_string(),
            )
            .expect("begin");
        assert!(!turn.allow_publish_pr);
        assert_eq!(task.allow_publish_pr, Some(false));
        state.finish_prompt(&session);

        // The session default survives the narrowed turn.
        let (turn, task) = state
            .begin_prompt(&session, "go again".to_string())
            .expect("begin");
        assert!(turn.allow_publish_pr);
        assert_eq!(task.allow_publish_pr, Some(true));
        state.finish_prompt(&session);

        // The config option narrows the session; a directive then cannot widen it back.
        let resolved = state
            .set_config(&session, ConfigChange::AllowPublishPr(false))
            .expect("switch off");
        assert!(!resolved.allow_publish_pr);
        let (turn, task) = state
            .begin_prompt(
                &session,
                "<!-- workbee: {\"allowPublishPr\": true} -->\ngo".to_string(),
            )
            .expect("begin");
        assert!(!turn.allow_publish_pr);
        assert_eq!(task.allow_publish_pr, Some(false));
        assert!(
            turn.ignored_directives
                .iter()
                .any(|entry| entry.starts_with("allowPublishPr: ")),
            "{:?}",
            turn.ignored_directives
        );
    }

    #[test]
    fn malformed_directives_stay_in_the_prompt_and_are_reported() {
        let (state, _tmp) = state();
        let (session, _) = state.open_session(request()).expect("open");
        let prompt = "<!-- workbee: {not json} --> do it".to_string();
        let (turn, task) = state.begin_prompt(&session, prompt.clone()).expect("begin");
        assert_eq!(task.prompt, prompt);
        assert_eq!(turn.ignored_directives.len(), 1);
        assert!(turn.ignored_directives[0].starts_with("directive: "));
    }

    #[test]
    fn a_prompt_that_is_only_a_directive_is_rejected() {
        let (state, _tmp) = state();
        let (session, _) = state.open_session(request()).expect("open");
        assert!(matches!(
            state.begin_prompt(&session, "<!-- workbee: {\"workId\":\"W\"} -->".to_string()),
            Err(AcpError::Options(_))
        ));
    }

    #[test]
    fn config_changes_re_resolve_and_respect_the_read_only_requirement() {
        let tmp = short_tempdir().expect("tmp");
        let runtime = RuntimePaths::new(tmp.path().join("runtime"));
        let defaults = AcpDefaults::new(workbee_core::AcpConfig {
            default_read_only: true,
            require_read_only: true,
            ..workbee_core::AcpConfig::default()
        })
        .expect("defaults");
        let mut config = WorkbeeConfig::default();
        config.llm.base_url = Some("http://127.0.0.1:4000/v1".to_string());
        let state = ConnectionState::with_defaults(config, BrokerLauncher::new(runtime), defaults);
        let (session, resolved) = state.open_session(request()).expect("open");
        assert!(resolved.read_only);
        assert_eq!(resolved.profile, PolicyProfile::Scout);

        let switched = state
            .set_config(&session, ConfigChange::ReadOnly(true))
            .expect("switch");
        assert!(switched.read_only);
        // The deprecated profile option reaches the same switch.
        let alias = state
            .set_config(&session, ConfigChange::Profile(PolicyProfile::Verifier))
            .expect("legacy switch");
        assert!(alias.read_only);
        assert_eq!(alias.profile, PolicyProfile::Scout);

        let err = state
            .set_config(&session, ConfigChange::ReadOnly(false))
            .expect_err("read-write is refused under require_read_only");
        assert!(err.to_string().contains("read-write"), "{err}");
        let err = state
            .set_config(&session, ConfigChange::Profile(PolicyProfile::Editor))
            .expect_err("the legacy option is refused too");
        assert!(err.to_string().contains("read-write"), "{err}");

        let budget = state
            .set_config(&session, ConfigChange::Budget(Budget::Quick))
            .expect("budget");
        assert!(budget.read_only, "a rejected change is not applied");
        assert_eq!(budget.budget, Budget::Quick);

        state
            .begin_prompt(&session, "hi".to_string())
            .expect("begin");
        assert!(matches!(
            state.set_config(&session, ConfigChange::Budget(Budget::Deep)),
            Err(AcpError::PromptInProgress(_))
        ));
    }

    #[test]
    fn follow_ups_append_the_new_request_after_the_carried_history() {
        let mut history = std::collections::VecDeque::new();
        assert_eq!(with_history(&history, "first", 400, 1_200), "first");
        history.push_back(("first".to_string(), "x".repeat(1_250)));
        let second = with_history(&history, "second", 400, 1_200);
        assert!(
            second.starts_with("Earlier turns of this conversation, oldest first"),
            "{second}"
        );
        assert!(second.contains("[turn 1 request]\nfirst\n"), "{second}");
        assert!(
            second.ends_with("---\nCurrent request:\nsecond"),
            "the new request closes the prompt: {second}"
        );
        assert!(
            second.contains(" …\n"),
            "long results are clipped: {second}"
        );

        // Turn 3 re-sends turn 2's history bytes unchanged, so the provider prefix cache covers
        // the earlier turns and only the appended turn is new.
        let mut later = history.clone();
        later.push_back(("second".to_string(), "answer".to_string()));
        let third = with_history(&later, "third", 400, 1_200);
        let second_history = &second[..second.find("\n---\nCurrent request:\n").expect("boundary")];
        assert!(
            third.starts_with(second_history),
            "earlier turns must be a byte prefix of the next prompt: {third}"
        );
        assert!(third.ends_with("---\nCurrent request:\nthird"), "{third}");
    }

    #[test]
    fn non_git_editor_restriction_defers_to_prompt_so_read_only_can_be_switched() {
        let tmp = short_tempdir().expect("tmp");
        let runtime = RuntimePaths::new(tmp.path().join("runtime"));
        let mut config = WorkbeeConfig::default();
        config.permissions.allow_non_git_editor = false;
        config.llm.base_url = Some("http://127.0.0.1:4000/v1".to_string());
        let state = ConnectionState::new(config, BrokerLauncher::new(runtime));

        let plain = tmp.path().join("plain");
        std::fs::create_dir_all(&plain).expect("mkdir plain");
        let (session, resolved) = state
            .open_session(SessionRequest {
                cwd: plain,
                options: SessionOptions {
                    read_only: Some(false),
                    ..SessionOptions::default()
                },
                mcp_servers: 0,
                system_prompt_append: Some("Be concise.".to_string()),
                additional_directories: vec![tmp.path().to_path_buf()],
            })
            .expect("session/new succeeds even when non-git editor is disabled");
        assert!(!resolved.read_only);
        assert_eq!(resolved.profile, PolicyProfile::Editor);

        let err = state
            .begin_prompt(&session, "edit file".to_string())
            .expect_err("read-write prompt fails when allow_non_git_editor = false");
        assert!(err.to_string().contains("allow_non_git_editor"), "{err}");

        state
            .set_config(&session, ConfigChange::ReadOnly(true))
            .expect("switch to read-only");
        let (_, task) = state
            .begin_prompt(&session, "inspect".to_string())
            .expect("a read-only prompt succeeds after switching");
        assert_eq!(task.system_prompt_append.as_deref(), Some("Be concise."));
        assert_eq!(task.additional_directories.len(), 1);
    }
}
