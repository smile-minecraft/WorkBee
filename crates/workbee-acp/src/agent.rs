//! Stable ACP v1 agent: `initialize`, `session/new`, `session/set_config_option`,
//! `session/prompt`, `session/cancel`, `authenticate`.
//!
//! The agent is a thin protocol face over the broker. It never runs the agent loop itself: one
//! `session/prompt` admits one broker session, forwards every broker event as a `session/update`
//! notification, and answers the turn with the broker's stop reason plus condensed telemetry.

use std::path::Path;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;

use agent_client_protocol::v1::schema::{
    AgentCapabilities, AuthMethod, AuthMethodId, AuthMethodTerminal, AuthenticateRequest,
    AuthenticateResponse, CancelNotification, ContentBlock, EmbeddedResourceResource,
    IdleStateUpdate, Implementation, InitializeRequest, InitializeResponse, LoadSessionRequest,
    LoadSessionResponse, NewSessionRequest, NewSessionResponse, PermissionOption,
    PermissionOptionKind, PromptCapabilities, PromptRequest, PromptResponse,
    RequestPermissionOutcome, RequestPermissionRequest, RunningStateUpdate,
    SessionAdditionalDirectoriesCapabilities, SessionCapabilities, SessionId, SessionNotification,
    SessionSystemPromptCapabilities, SessionUpdate, SetSessionConfigOptionRequest,
    SetSessionConfigOptionResponse, StateUpdate, SubagentUpdate, SystemPrompt, SystemPromptMode,
    ToolCallUpdate, ToolCallUpdateFields, ToolKind,
};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use agent_client_protocol::{
    Agent, Client, ConnectTo, Error as ProtocolError, RequestCancellation,
};

use workbee_broker::attachments::store_inline_image;
use workbee_broker::protocol::{
    Event, GetStatusParams, ImageRef, PublishPrConfirmationRequest, SessionState, SessionStatus,
    ShutdownReason, SpawnSessionParams, SpawnTask, SubscribeEventsParams, WaitMode,
};
use workbee_broker::{BrokerClient, BrokerError, BrokerLauncher};
use workbee_core::{
    AcpConfig, CoreError, StopReason as BrokerStopReason, TranscriptWriter, WorkbeeConfig,
    image_placeholder, image_summary, is_allowed_image_mime,
};

use crate::config_options::{parse_config_change, session_config_options};
use crate::delivery::{self, Delivery};
use crate::error::{AcpError, auth_required_message, supported_protocol_versions};
use crate::mapping::{
    idle_stop_reason, message_update, progress_update, sandbox_action_update, telemetry_meta,
    thought_event_update, thought_update, tool_call_finished_update, tool_call_update,
    turn_stop_reason, usage_update,
};
use crate::options::{AcpDefaults, ResolvedSession, SessionOptions};
use crate::state::{ConnectionState, SessionRequest, handoff_digest, transcript_progress_tail};
use crate::{AGENT_NAME, AGENT_VERSION};

/// Auth method id advertised in `initialize` for the terminal setup flow.
pub const TERMINAL_AUTH_METHOD_ID: &str = "llm-endpoint";

/// The single advertised auth method: interactive `workbee init` terminal setup.
///
/// The method is advertised unconditionally. The ACP Registry validator enables terminal auth
/// through the legacy `clientCapabilities.terminal` flag and a `_meta` marker rather than the
/// typed `auth.terminal` capability, so gating advertisement on the typed capability would
/// fail its handshake; a client without terminal support simply cannot run the method (and
/// must not pass it to `authenticate`, which this agent still answers by re-validating the
/// configuration).
pub fn terminal_auth_method() -> AuthMethod {
    AuthMethod::Terminal(
        AuthMethodTerminal::new(TERMINAL_AUTH_METHOD_ID, "Configure LLM endpoint")
            .description(
                "Run `workbee init` in an interactive terminal to set the LLM endpoint (base URL, \
             model, and the environment variable holding the API key) that WorkBee bees talk to.",
            )
            .args(vec!["init".to_string()]),
    )
}

/// Stable ACP v1 agent bound to one connection's configuration and broker launcher.
#[derive(Debug, Clone)]
pub struct AcpAgent {
    state: Arc<ConnectionState>,
}

impl AcpAgent {
    /// Builds an agent that reaches the broker described by the process environment.
    pub fn new(config: WorkbeeConfig) -> Self {
        Self::with_launcher(config, BrokerLauncher::from_env())
    }

    /// Builds an agent with an explicit launcher (tests, embedded runtimes, alternate executables).
    pub fn with_launcher(config: WorkbeeConfig, launcher: BrokerLauncher) -> Self {
        Self {
            state: Arc::new(ConnectionState::new(config, launcher)),
        }
    }

    /// Bounds every session of this agent by explicit launch defaults (`--default-profile`,
    /// `--max-profile`, `--scope-to-cwd`).
    pub fn with_defaults(self, defaults: AcpDefaults) -> Self {
        Self {
            state: Arc::new(ConnectionState::with_defaults(
                self.state.config().clone(),
                self.state.launcher().clone(),
                defaults,
            )),
        }
    }

    /// Loads `config.toml` and the runtime directory from the process environment.
    pub fn from_env() -> Result<Self, CoreError> {
        let loaded = WorkbeeConfig::load()?;
        Ok(Self::new(loaded.config))
    }

    /// Returns the connection state shared with the handlers.
    pub fn state(&self) -> &Arc<ConnectionState> {
        &self.state
    }

    /// Serves ACP v1 over `transport` until the peer disconnects or the connection fails.
    ///
    /// With the `unstable_protocol_v2` feature the v1 implementation is wrapped in
    /// [`agent_client_protocol::AgentProtocolRouter`], which selects a protocol version from the
    /// first `initialize` request. Only the v1 slot is filled, so a v1 client sees exactly the v1
    /// behaviour and a v2 request is rejected by the router.
    pub async fn connect_to(
        self,
        transport: impl ConnectTo<Agent> + 'static,
    ) -> Result<(), AcpError> {
        let state = Arc::clone(&self.state);
        // With the feature enabled the v1 implementation is registered in a protocol router that
        // selects the protocol version from the first `initialize` request. Only the v1 slot is
        // filled, so a v1 client sees exactly the v1 behaviour.
        #[cfg(feature = "unstable_protocol_v2")]
        let served = Agent
            .protocol_router()
            .with_v1(self.v1_service())
            .connect_to(transport)
            .await;
        #[cfg(not(feature = "unstable_protocol_v2"))]
        let served = self.v1_service().connect_to(transport).await;
        release(&state, served).await
    }

    /// Builds the v1 agent implementation with every handler registered.
    fn v1_service(self) -> impl ConnectTo<Client> + 'static {
        let state = Arc::clone(&self.state);
        let initialize_state = Arc::clone(&state);
        let authenticate_state = Arc::clone(&state);
        let new_session_state = Arc::clone(&state);
        let load_session_state = Arc::clone(&state);
        let config_state = Arc::clone(&state);
        let prompt_state = Arc::clone(&state);
        let cancel_state = Arc::clone(&state);
        let close_state = Arc::clone(&state);

        Agent
            .v1()
            .name(AGENT_NAME)
            .on_receive_request(
                async move |request: InitializeRequest,
                            responder: Responder<InitializeResponse>,
                            _connection: ConnectionTo<Client>| {
                    initialize_state
                        .set_subagent_capability(request.client_capabilities.subagents.is_some());
                    if let Some(info) = &request.client_info {
                        initialize_state.set_client_info(info.name.clone(), info.version.clone());
                    }
                    let supported = supported_protocol_versions();
                    // Only v1 is implemented, so an unknown or newer request is answered with the
                    // highest version this agent speaks; the client decides whether to continue.
                    let version = if supported.contains(&request.protocol_version) {
                        request.protocol_version
                    } else {
                        supported[supported.len() - 1]
                    };
                    let capabilities = AgentCapabilities::new()
                        .prompt_capabilities(prompt_capabilities(&initialize_state.config().acp))
                        // A client that releases its provider runtime mid-conversation resumes
                        // the same session id instead of starting over; the state lives in
                        // `data_dir`, so the resumed session keeps its settings and history.
                        .load_session(true)
                        .session_capabilities(
                            SessionCapabilities::new()
                                .system_prompt(SessionSystemPromptCapabilities::new())
                                .additional_directories(
                                    SessionAdditionalDirectoriesCapabilities::new(),
                                ),
                        );
                    responder.respond(
                        InitializeResponse::new(version)
                            .agent_capabilities(capabilities)
                            .auth_methods(vec![terminal_auth_method()])
                            .agent_info(Implementation::new(AGENT_NAME, AGENT_VERSION)),
                    )
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: AuthenticateRequest,
                            responder: Responder<AuthenticateResponse>,
                            _connection: ConnectionTo<Client>| {
                    match authenticate(&authenticate_state, &request) {
                        Ok(()) => responder.respond(AuthenticateResponse::new()),
                        Err(err) => responder.respond_with_error(err.into_protocol_error()),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: NewSessionRequest,
                            responder: Responder<NewSessionResponse>,
                            _connection: ConnectionTo<Client>| {
                    match open_session(&new_session_state, &request) {
                        Ok((session_id, resolved)) => {
                            responder.respond(NewSessionResponse::new(session_id).config_options(
                                session_config_options(&resolved, new_session_state.defaults()),
                            ))
                        }
                        Err(err) => responder.respond_with_error(err.into_protocol_error()),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: LoadSessionRequest,
                            responder: Responder<LoadSessionResponse>,
                            _connection: ConnectionTo<Client>| {
                    match load_session(&load_session_state, &request) {
                        Ok(resolved) => {
                            responder.respond(LoadSessionResponse::new().config_options(
                                session_config_options(&resolved, load_session_state.defaults()),
                            ))
                        }
                        Err(err) => responder.respond_with_error(err.into_protocol_error()),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: SetSessionConfigOptionRequest,
                            responder: Responder<SetSessionConfigOptionResponse>,
                            _connection: ConnectionTo<Client>| {
                    match set_config_option(&config_state, &request) {
                        Ok(options) => {
                            responder.respond(SetSessionConfigOptionResponse::new(options))
                        }
                        Err(err) => responder.respond_with_error(err.into_protocol_error()),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: PromptRequest,
                            responder: Responder<PromptResponse>,
                            connection: ConnectionTo<Client>| {
                    let cancel = responder.cancellation();
                    let state = Arc::clone(&prompt_state);
                    // Admit the turn here, in the dispatch loop, not inside the spawned task: the
                    // session's cancel token must exist before the next inbound message (a
                    // `session/cancel`) is dispatched, or that cancel would find nothing to raise
                    // and the run would continue to completion.
                    let admitted = admit_turn(&state, &request);
                    // The turn then runs in its own task so the dispatch loop keeps serving
                    // `session/cancel` while the broker is streaming.
                    connection.spawn(turn_prompt(
                        state,
                        request,
                        admitted,
                        responder,
                        connection.clone(),
                        cancel,
                    ))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_notification(
                async move |notification: CancelNotification, _connection: ConnectionTo<Client>| {
                    cancel_session(&cancel_state, &notification.session_id.0).await;
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_close(async move |_connection: ConnectionTo<Client>| {
                // EOF or a dropped peer: never leave a broker run consuming tokens.
                close_state.close();
                match close_state.cancel_all().await {
                    Ok(finished) if !finished.is_empty() => {
                        tracing::info!(
                            sessions = finished.len(),
                            "cancelled broker sessions after the ACP connection closed"
                        );
                    }
                    Ok(_) => {}
                    Err(err) => tracing::warn!(
                        error = %err,
                        "failed to cancel broker sessions after the ACP connection closed"
                    ),
                }
                Ok(())
            })
    }
}

/// Releases this connection's broker sessions once its ACP connection ended.
///
/// The SDK runs close callbacks on a clean EOF but not after a transport or handler error, so this
/// backstop runs for every exit path. Cancellation is idempotent: an already settled session is
/// reported as not cancelled and costs one IPC round trip.
async fn release(
    state: &ConnectionState,
    served: Result<(), ProtocolError>,
) -> Result<(), AcpError> {
    state.close();
    match state.cancel_all().await {
        Ok(cancelled) if !cancelled.is_empty() => tracing::info!(
            sessions = cancelled.len(),
            "cancelled broker sessions after the ACP connection ended"
        ),
        Ok(_) => {}
        Err(err) => tracing::warn!(
            error = %err,
            "failed to cancel broker sessions after the ACP connection ended"
        ),
    }
    Ok(served?)
}

/// Answers an `authenticate` request by re-validating the local configuration.
///
/// The terminal setup itself runs in a separate interactive `workbee init` process: this ACP
/// process cannot prompt because its stdin is the protocol channel. A client that calls
/// `authenticate` therefore learns whether an LLM endpoint is configured now (`Ok`) or must
/// run the terminal setup first (`auth_required`, `-32000`). Unknown method ids are rejected
/// as invalid params naming the advertised method.
fn authenticate(state: &ConnectionState, request: &AuthenticateRequest) -> Result<(), AcpError> {
    if request.method_id != AuthMethodId::from(TERMINAL_AUTH_METHOD_ID) {
        return Err(AcpError::Options(format!(
            "unknown auth method '{}'; the advertised method is '{TERMINAL_AUTH_METHOD_ID}'",
            request.method_id
        )));
    }
    if state.llm_configured() {
        Ok(())
    } else {
        Err(AcpError::AuthRequired(auth_required_message()))
    }
}

/// Validates a `session/load` request and restores the persisted session it names.
///
/// Only the session id and cwd come from the client; the request and settings come from the
/// stored record, so loading can never widen a session. Failures stay explicit instead of
/// starting an empty session: an unknown id, a corrupt or newer-schema record, and a cwd the
/// session was not created for are all refused.
fn load_session(
    state: &ConnectionState,
    request: &LoadSessionRequest,
) -> Result<ResolvedSession, AcpError> {
    state.load_session(&request.session_id.0, &request.cwd)
}

/// Validates a `session/new` request and registers the resulting ACP session.
fn open_session(
    state: &ConnectionState,
    request: &NewSessionRequest,
) -> Result<(String, ResolvedSession), AcpError> {
    let mut additional_directories = Vec::new();
    for dir in &request.additional_directories {
        if dir.is_absolute() && dir.is_dir() {
            match std::fs::canonicalize(dir) {
                Ok(canon) => additional_directories.push(canon),
                Err(err) => tracing::warn!(
                    path = %dir.display(),
                    error = %err,
                    "ignoring inaccessible additionalDirectory in session/new"
                ),
            }
        } else {
            tracing::warn!(
                path = %dir.display(),
                "ignoring non-absolute or missing additionalDirectory in session/new"
            );
        }
    }
    let system_prompt_append = request
        .system_prompt
        .as_ref()
        .and_then(extract_system_prompt);
    let options = SessionOptions::from_meta(request.meta.as_ref())?;
    state.open_session(SessionRequest {
        cwd: request.cwd.clone(),
        options,
        mcp_servers: request.mcp_servers.len(),
        system_prompt_append,
        additional_directories,
    })
}

/// Extracts text instructions from an ACP `systemPrompt`, degrading gracefully instead of rejecting
/// sessions when a client attaches extra instructions.
fn extract_system_prompt(prompt: &SystemPrompt) -> Option<String> {
    if prompt.mode != SystemPromptMode::Append {
        tracing::warn!(
            mode = ?prompt.mode,
            "systemPrompt mode is not `append`; appending client instructions to the session task tail"
        );
    }
    let mut parts = Vec::new();
    for block in &prompt.content {
        if let Some(text) = extract_content_block(block, false) {
            parts.push(text);
        }
    }
    let joined = parts.join("\n");
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Applies a `session/set_config_option` change and returns every option's current value.
fn set_config_option(
    state: &ConnectionState,
    request: &SetSessionConfigOptionRequest,
) -> Result<Vec<agent_client_protocol::v1::schema::SessionConfigOption>, AcpError> {
    let change = parse_config_change(&request.config_id.0, &request.value)?;
    let resolved = state.set_config(&request.session_id.0, change)?;
    Ok(session_config_options(&resolved, state.defaults()))
}

/// Cancels whatever broker session `session_id` is currently driving.
async fn cancel_session(state: &ConnectionState, session_id: &str) {
    // Raise the turn's token first. The broker session id is only known after admission, so a
    // client that cancels immediately after its prompt would otherwise be ignored and the run
    // would continue to completion.
    let Some(broker_session) = state.request_cancel(session_id) else {
        return;
    };
    match state.cancel_broker_session(&broker_session).await {
        Ok(cancelled) if cancelled.is_empty() => {
            tracing::debug!(%broker_session, "broker session already settled");
        }
        Ok(_) => {}
        Err(err) => tracing::warn!(
            error = %err,
            %broker_session,
            "failed to cancel the broker session"
        ),
    }
}

/// Advertises only the prompt content this agent actually accepts.
///
/// Image input is advertised only when `[acp] images_enabled` is on. The client is never told to
/// send audio, and embedded context keeps its existing capability.
fn prompt_capabilities(config: &AcpConfig) -> PromptCapabilities {
    PromptCapabilities::new()
        .embedded_context(true)
        .image(config.images_enabled)
}

/// Admits a prompt turn on the dispatch loop, before its task is spawned.
///
/// Returns the admission result so the spawned turn can report it without re-doing the work. The
/// session's cancel token is created here, which is what makes a `session/cancel` arriving right
/// after the prompt effective: notifications are dispatched in order, so the token already exists.
fn admit_turn(
    state: &ConnectionState,
    request: &PromptRequest,
) -> Result<(ResolvedSession, SpawnTask), AcpError> {
    let session_id = request.session_id.0.to_string();
    let layout = state.config().resolve_storage_layout()?;
    let (prompt, images) = prompt_content(&request.prompt, &state.config().acp, layout.data_dir())?;
    state.begin_prompt_with_images(&session_id, prompt, images)
}

/// Runs one prompt turn and answers the pending `session/prompt` request.
///
/// The turn never escalates a delivery failure into a connection failure: a client that vanished
/// while its prompt was streaming is a normal end of the connection, and the close callback
/// releases the broker session.
async fn turn_prompt(
    state: Arc<ConnectionState>,
    request: PromptRequest,
    admitted: Result<(ResolvedSession, SpawnTask), AcpError>,
    responder: Responder<PromptResponse>,
    connection: ConnectionTo<Client>,
    cancel: RequestCancellation,
) -> Result<(), ProtocolError> {
    let answer = match drive_turn(state, request, admitted, &connection, &cancel).await {
        Ok(response) => responder.respond(response),
        Err(err) => {
            tracing::warn!(error = %err, "prompt turn failed");
            responder.respond_with_error(err.into_protocol_error())
        }
    };
    if let Err(err) = answer {
        if agent_client_protocol::is_incoming_transport_closed(&err) {
            tracing::debug!(error = %err, "prompt response dropped: the client already left");
        } else {
            tracing::warn!(error = %err, "prompt response could not be delivered");
        }
    }
    Ok(())
}

async fn drive_turn(
    state: Arc<ConnectionState>,
    request: PromptRequest,
    admitted: Result<(ResolvedSession, SpawnTask), AcpError>,
    connection: &ConnectionTo<Client>,
    cancel: &RequestCancellation,
) -> Result<PromptResponse, AcpError> {
    let session_id = request.session_id.0.to_string();
    let (resolved, task) = admitted?;
    let outcome =
        drive_running_turn(&state, &session_id, task, &resolved, connection, cancel).await;
    state.finish_prompt(&session_id);
    outcome
}

async fn drive_running_turn(
    state: &ConnectionState,
    session_id: &str,
    task: SpawnTask,
    resolved: &ResolvedSession,
    connection: &ConnectionTo<Client>,
    cancel: &RequestCancellation,
) -> Result<PromptResponse, AcpError> {
    let mut control = state.connect_or_spawn().await?;
    let spawn = control.spawn_session(SpawnSessionParams { task }).await?;
    let broker_session = spawn.session_id.clone();
    state.attach_broker_session(session_id, &broker_session)?;

    // A cancel may have arrived while the broker was admitting the session. The token is raised in
    // that case, and the run must be cancelled now that its broker id is known.
    if state
        .cancel_token(session_id)
        .is_some_and(|token| token.is_cancelled())
        && let Err(err) = state.cancel_broker_session(&broker_session).await
    {
        tracing::warn!(
            error = %err,
            %broker_session,
            "failed to cancel a session whose cancel arrived before admission"
        );
    }

    if state.subagents_enabled() {
        send_update(
            connection,
            session_id,
            subagent_update(
                &broker_session,
                StateUpdate::Running(RunningStateUpdate::new()),
                Some(&resolved.cwd),
            ),
        )?;
    }

    let outcome = stream_turn(
        state,
        &mut control,
        &broker_session,
        session_id,
        connection,
        cancel,
    )
    .await;
    let status = match outcome {
        Ok(status) => status,
        Err(err) => {
            // The turn failed mid-run; release the broker session instead of letting it finish
            // work nobody will read.
            if let Err(cancel_err) = state.cancel_broker_session(&broker_session).await {
                tracing::warn!(
                    error = %cancel_err,
                    %broker_session,
                    "failed to cancel the broker session after a turn error"
                );
            }
            return Err(err);
        }
    };

    let reason = status.stop_reason.unwrap_or(BrokerStopReason::Failed);
    let graceful_max_steps = state.defaults().graceful_max_steps_as_end_turn();
    let turn_stop = turn_stop_reason(reason, status.summary.as_deref(), graceful_max_steps);
    // A turn that did not complete used to be recorded as nothing but the broker's bare summary
    // (`"session cancelled by broker"`), so the next turn of this ACP session started blind and
    // re-explored the workspace from scratch. Record a bounded progress handoff instead: stop
    // reason, steps, where the work sits, and the last progress text the run transcript still has.
    let carried = match reason {
        BrokerStopReason::Completed => status.summary.as_deref().unwrap_or("").to_string(),
        _ => handoff_digest(
            &status,
            run_transcript_tail(state, &broker_session).await.as_deref(),
            state.config().acp.carry_result_chars,
        ),
    };
    state.record_turn(session_id, &carried);
    if let Some(summary) = status.summary.as_deref()
        && !summary.trim().is_empty()
    {
        send_update(connection, session_id, message_update(summary))?;
    }
    if let Some(report) = editor_delivery_report(state, &status, resolved).await {
        send_update(connection, session_id, message_update(&report))?;
    }
    if state.subagents_enabled() {
        send_update(
            connection,
            session_id,
            subagent_update(
                &broker_session,
                StateUpdate::Idle(IdleStateUpdate::new().stop_reason(idle_stop_reason(turn_stop))),
                None,
            ),
        )?;
    }

    Ok(PromptResponse::new(turn_stop).meta(telemetry_meta(
        &status,
        resolved,
        &broker_session,
        graceful_max_steps,
    )))
}

/// Final message telling a generic client where an `editor` turn left its changes.
async fn editor_delivery_report(
    state: &ConnectionState,
    status: &SessionStatus,
    resolved: &ResolvedSession,
) -> Option<String> {
    let delivery = match (&status.worktree_path, resolved.keep_worktree) {
        (Some(worktree), true) => {
            let worktree = worktree.clone();
            let base = status.base_commit.clone();
            let changes = tokio::task::spawn_blocking(move || {
                delivery::collect_changes(&worktree, base.as_deref())
            })
            .await
            .unwrap_or_else(|err| {
                delivery::WorktreeChanges::Unavailable(format!("change scan failed: {err}"))
            });
            Delivery::Kept { changes }
        }
        _ => Delivery::Discarded,
    };
    let ttl = state.config().storage.retention.kept_worktree_ttl_mins;
    delivery::render(status, &delivery, ttl)
}

/// Asks the user (ACP `session/request_permission`) whether an `editor` bee may push and
/// open its PR. Anything but an explicit `allow_once` selection — a rejection, a client that
/// cannot ask, a transport error, or the broker-side timeout expiring first — answers `false`,
/// and the broker fails closed on `false`.
async fn request_publish_permission(
    connection: &ConnectionTo<Client>,
    session_id: &str,
    request: &PublishPrConfirmationRequest,
) -> bool {
    let title = format!(
        "Publish {} ({} changed files)\nCommit: {}\nPR: {}",
        request.branch_name,
        request.changed_file_count,
        request.commit_message_title,
        request.pr_title,
    );
    let sent = connection.send_request(RequestPermissionRequest::new(
        session_id.to_string(),
        ToolCallUpdate::new(
            "publish-pr-confirmation",
            ToolCallUpdateFields::new()
                .title(title)
                .kind(ToolKind::Execute),
        ),
        vec![
            PermissionOption::new(
                "allow_once",
                "Allow publish",
                PermissionOptionKind::AllowOnce,
            ),
            PermissionOption::new(
                "reject_once",
                "Reject publish",
                PermissionOptionKind::RejectOnce,
            ),
        ],
    ));
    match tokio::time::timeout(
        std::time::Duration::from_secs(request.timeout_secs),
        sent.block_task(),
    )
    .await
    {
        Ok(Ok(response)) => matches!(
            response.outcome,
            RequestPermissionOutcome::Selected(selected) if selected.option_id == "allow_once".into()
        ),
        _ => false,
    }
}

/// Streams broker events for `broker_session` until the session settles.
async fn stream_turn(
    state: &ConnectionState,
    control: &mut BrokerClient,
    broker_session: &str,
    session_id: &str,
    connection: &ConnectionTo<Client>,
    cancel: &RequestCancellation,
) -> Result<SessionStatus, AcpError> {
    let events = state.connect().await?;
    events
        .subscribe_events(SubscribeEventsParams {
            session_ids: vec![broker_session.to_string()],
            include_sandbox_actions: true,
        })
        .await?;

    // Close the race between admission and subscription: the broker keeps a settled session in
    // its table, so a start or finish broadcast before the subscription is recovered here.
    let snapshot = control
        .get_status(GetStatusParams {
            session_ids: vec![broker_session.to_string()],
            batch_id: None,
            detail: None,
            wait: false,
            wait_mode: WaitMode::All,
            wait_timeout_secs: None,
        })
        .await?;
    if let Some(status) = snapshot.sessions.into_iter().next() {
        forward_status(connection, session_id, &status)?;
        if status.state.is_finished() {
            return Ok(status);
        }
    }

    let mut forwarded_cancel = false;
    let mut answered_confirmations: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled(), if !forwarded_cancel => {
                forwarded_cancel = true;
                if let Err(err) = state.cancel_broker_session(broker_session).await {
                    tracing::warn!(
                        error = %err,
                        %broker_session,
                        "failed to cancel after a request cancellation"
                    );
                }
            }
            frame = events.next_event() => {
                let frame = frame.map_err(|err| match err {
                    // The socket closed before the shutdown event arrived: the broker is still gone,
                    // and the client must be told so with the same readable wording.
                    BrokerError::NotRunning => {
                        AcpError::Link(broker_stopped_message("connection closed", broker_session))
                    }
                    other => AcpError::Broker(other),
                })?;
                match frame.event {
                    Event::SessionUpdate(status) => {
                        if status.session_id != broker_session {
                            continue;
                        }
                        forward_status(connection, session_id, &status)?;
                        if status.state.is_finished() {
                            return Ok(*status);
                        }
                    }
                    Event::AgentProgress(progress) => {
                        // Step progress is log output: it belongs in the thought stream, and
                        // information-free phases are dropped instead of flooding the transcript.
                        if progress.session_id == broker_session
                            && let Some(update) = progress_update(&progress)
                        {
                            send_update(connection, session_id, update)?;
                        }
                    }
                    Event::AgentThought(thought) => {
                        if thought.session_id == broker_session
                            && let Some(update) = thought_event_update(&thought)
                        {
                            send_update(connection, session_id, update)?;
                        }
                    }
                    Event::ToolCallStarted(started) => {
                        if started.session_id == broker_session {
                            send_update(connection, session_id, tool_call_update(&started))?;
                        }
                    }
                    Event::ToolCallFinished(finished) => {
                        if finished.session_id == broker_session {
                            send_update(
                                connection,
                                session_id,
                                tool_call_finished_update(&finished),
                            )?;
                        }
                    }
                    Event::SandboxAction(action) => {
                        if action.session_id == broker_session {
                            send_update(connection, session_id, sandbox_action_update(&action))?;
                        }
                    }
                    Event::UsageUpdate(usage) => {
                        if usage.session_id == broker_session {
                            send_update(connection, session_id, usage_update(&usage))?;
                        }
                    }
                    Event::PublishPrConfirmationRequested(request) => {
                        // A duplicate delivery must never ask twice: answer from the first ask only.
                        if request.session_id == broker_session
                            && answered_confirmations.insert(request.confirmation_id.clone())
                        {
                            let approved = request_publish_permission(
                                connection,
                                session_id,
                                &request,
                            )
                            .await;
                            let _ = events
                                .respond_publish_pr_confirmation(&request.confirmation_id, approved)
                                .await;
                        }
                    }
                    Event::BrokerShutdown(shutdown) => {
                        return Err(AcpError::Link(broker_stopped_message(
                            shutdown_label(shutdown.reason),
                            broker_session,
                        )));
                    }
                }
            }
        }
    }
}

fn subagent_update(
    broker_session: &str,
    state: StateUpdate,
    cwd: Option<&std::path::Path>,
) -> SessionUpdate {
    let mut update = SubagentUpdate::new(SessionId::new(broker_session))
        .title(format!("{AGENT_NAME} session"))
        .description("workbee broker session".to_string())
        .state(state);
    if let Some(cwd) = cwd {
        update = update.cwd(cwd.to_path_buf());
    }
    SessionUpdate::SubagentUpdate(update)
}

fn forward_status(
    connection: &ConnectionTo<Client>,
    session_id: &str,
    status: &SessionStatus,
) -> Result<(), AcpError> {
    // A lifecycle transition is log output, not the answer: it goes to the thought stream, so the
    // assistant message stream only ever carries the final summary and the delivery report.
    send_update(connection, session_id, thought_update(&status_text(status)))
}

fn status_text(status: &SessionStatus) -> String {
    match status.state {
        SessionState::Queued => format!("{AGENT_NAME} session {} queued", status.session_id),
        SessionState::Running => format!(
            "{AGENT_NAME} session {} running ({}/{})",
            status.session_id, status.steps, status.max_steps
        ),
        SessionState::Finished => match status.stop_reason {
            Some(reason) => format!(
                "{AGENT_NAME} session {} {}",
                status.session_id,
                reason_label(reason)
            ),
            None => format!("{AGENT_NAME} session {} finished", status.session_id),
        },
    }
}

fn send_update(
    connection: &ConnectionTo<Client>,
    session_id: &str,
    update: SessionUpdate,
) -> Result<(), AcpError> {
    connection.send_notification(SessionNotification::new(SessionId::new(session_id), update))?;
    Ok(())
}

/// Reads the run transcript of `broker_session` for the handoff digest of an unfinished turn.
///
/// Transcripts are optional: `[storage.retention] transcripts_mode` can switch them off and the
/// GC prunes old ones. A missing or unreadable transcript therefore degrades to `None`, and the
/// digest falls back to the broker status fields instead of failing the turn.
async fn run_transcript_tail(state: &ConnectionState, broker_session: &str) -> Option<String> {
    let layout = state.config().resolve_storage_layout().ok()?;
    let path = layout.transcript_path(broker_session);
    tokio::task::spawn_blocking(move || match TranscriptWriter::read_file(&path) {
        Ok(entries) => transcript_progress_tail(&entries),
        Err(err) => {
            tracing::debug!(
                error = %err,
                path = %path.display(),
                "run transcript unavailable for the handoff digest"
            );
            None
        }
    })
    .await
    .ok()
    .flatten()
}
/// Flattens a prompt into the objective handed to the broker.
///
/// Extracts text, resource links, and embedded text resources directly; non-text blocks (images,
/// audio, binary blobs) are noted with a concise placeholder and logged rather than aborting the
/// entire prompt turn.
#[cfg(test)]
fn prompt_text(blocks: &[ContentBlock]) -> Result<String, AcpError> {
    let mut parts = Vec::with_capacity(blocks.len());
    for block in blocks {
        if let Some(text) = extract_content_block(block, true) {
            parts.push(text);
        }
    }
    let prompt = parts.join("\n");
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return Err(AcpError::Options(
            "prompt must contain at least one non-empty text or resource block".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Flattens a prompt into text plus accepted inline images.
///
/// Non-image blocks use the existing text extraction. Every image either becomes a safe summary
/// paired with a content-addressed reference or a text placeholder; no base64 ever enters the
/// prompt text, and a client-supplied URI is never opened.
fn prompt_content(
    blocks: &[ContentBlock],
    config: &AcpConfig,
    data_dir: &Path,
) -> Result<(String, Vec<ImageRef>), AcpError> {
    let mut parts = Vec::with_capacity(blocks.len());
    let mut images = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Image(image) => {
                parts.push(accept_inline_image(image, config, data_dir, &mut images))
            }
            other => {
                if let Some(text) = extract_content_block(other, true) {
                    parts.push(text);
                }
            }
        }
    }
    let prompt = parts.join("\n");
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return Err(AcpError::Options(
            "prompt must contain at least one non-empty text or resource block".to_string(),
        ));
    }
    Ok((trimmed.to_string(), images))
}

/// Validates, decodes, stages, and summarizes one inline ACP image block.
fn accept_inline_image(
    image: &agent_client_protocol::v1::schema::ImageContent,
    config: &AcpConfig,
    data_dir: &Path,
    images: &mut Vec<ImageRef>,
) -> String {
    if !config.images_enabled {
        tracing::warn!(mime_type = %image.mime_type, "image input disabled; omitting image");
        return image_placeholder("image input disabled");
    }
    if images.len() >= config.max_images_per_turn {
        tracing::warn!(
            mime_type = %image.mime_type,
            limit = config.max_images_per_turn,
            "image count exceeded; omitting image"
        );
        return image_placeholder("image count limit exceeded");
    }
    let encoded = image.data.trim();
    if encoded.is_empty() {
        tracing::warn!(
            mime_type = %image.mime_type,
            "image has no inline data; URI references are never fetched"
        );
        return image_placeholder("URI-only images are not supported");
    }
    if image.uri.is_some() {
        tracing::warn!(
            mime_type = %image.mime_type,
            "image URI ignored; only inline data is accepted"
        );
    }
    let mime = image.mime_type.trim();
    if !is_allowed_image_mime(mime) {
        tracing::warn!(mime_type = %image.mime_type, "image MIME type not allowed");
        return image_placeholder(&format!("MIME type not allowed: {mime}"));
    }
    let bytes = match BASE64_STANDARD.decode(encoded) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(error = %err, "image inline data is not valid base64");
            return image_placeholder("invalid base64 image data");
        }
    };
    if bytes.is_empty() {
        tracing::warn!("image inline data decoded to zero bytes");
        return image_placeholder("empty image data");
    }
    if bytes.len() > config.max_image_bytes {
        tracing::warn!(
            bytes = bytes.len(),
            limit = config.max_image_bytes,
            "image exceeds the configured size limit"
        );
        return image_placeholder(&format!(
            "image exceeds the {} byte limit",
            config.max_image_bytes
        ));
    }
    match store_inline_image(data_dir, mime, &bytes) {
        Ok(reference) => {
            let summary = image_summary(mime, bytes.len(), &reference.sha256);
            images.push(reference);
            summary
        }
        Err(err) => {
            tracing::warn!(error = %err, "image attachment could not be staged");
            image_placeholder("image could not be staged")
        }
    }
}

fn extract_content_block(block: &ContentBlock, include_placeholders: bool) -> Option<String> {
    match block {
        ContentBlock::Text(text) => Some(text.text.clone()),
        ContentBlock::ResourceLink(link) => Some(format!("{}: {}", link.name, link.uri)),
        ContentBlock::Resource(embedded) => match &embedded.resource {
            EmbeddedResourceResource::TextResourceContents(text_res) => {
                Some(format!("[resource: {}]\n{}", text_res.uri, text_res.text))
            }
            EmbeddedResourceResource::BlobResourceContents(blob_res) => {
                tracing::warn!(
                    uri = %blob_res.uri,
                    mime_type = ?blob_res.mime_type,
                    "omitting binary embedded resource block in text-only worker"
                );
                include_placeholders.then(|| {
                    let mime = blob_res
                        .mime_type
                        .as_deref()
                        .unwrap_or("application/octet-stream");
                    format!("[omitted binary resource: {} ({mime})]", blob_res.uri)
                })
            }
            _ => {
                tracing::warn!("omitting unknown embedded resource variant");
                include_placeholders.then(|| "[omitted unsupported resource block]".to_string())
            }
        },
        ContentBlock::Image(image) => {
            tracing::warn!(
                mime_type = %image.mime_type,
                "omitting image from system instructions; only prompt turns accept images"
            );
            include_placeholders
                .then(|| image_placeholder("images are not accepted in system instructions"))
        }
        ContentBlock::Audio(audio) => {
            tracing::warn!(
                mime_type = %audio.mime_type,
                "omitting audio block in text-only worker"
            );
            include_placeholders.then(|| format!("[omitted audio ({})]", audio.mime_type))
        }
        other => {
            tracing::warn!(
                kind = block_kind(other),
                "omitting unsupported content block"
            );
            include_placeholders.then(|| format!("[omitted {} block]", block_kind(other)))
        }
    }
}

fn block_kind(block: &ContentBlock) -> &'static str {
    match block {
        ContentBlock::Text(_) => "text",
        ContentBlock::Image(_) => "image",
        ContentBlock::Audio(_) => "audio",
        ContentBlock::ResourceLink(_) => "resource_link",
        ContentBlock::Resource(_) => "resource",
        _ => "unknown",
    }
}

/// Canonical wire label of a broker stop reason.
fn reason_label(reason: BrokerStopReason) -> &'static str {
    match reason {
        BrokerStopReason::Completed => "completed",
        BrokerStopReason::MaxSteps => "max_steps",
        BrokerStopReason::Timeout => "timeout",
        BrokerStopReason::Stalled => "stalled",
        BrokerStopReason::LoopBreaker => "loop_breaker",
        BrokerStopReason::Cancelled => "cancelled",
        BrokerStopReason::PolicyDenied => "policy_denied",
        BrokerStopReason::ContextExhausted => "context_exhausted",
        BrokerStopReason::Failed => "failed",
    }
}

/// Operator-facing label of why the broker stopped, used in the error a live prompt receives.
fn shutdown_label(reason: ShutdownReason) -> &'static str {
    match reason {
        ShutdownReason::Idle => "idle timeout",
        ShutdownReason::Signal => "signal",
        ShutdownReason::Error => "fatal error",
    }
}

/// Builds the error message a live prompt receives when its broker stops.
///
/// It names the reason and the interrupted broker session, because the operator has to be able to
/// tell a shared daemon exiting from an LLM provider failure without reading the daemon log.
fn broker_stopped_message(reason: &str, broker_session: &str) -> String {
    format!(
        "WorkBee broker stopped ({reason}) while {broker_session} was running; the session was \
         interrupted (start it again with `workbee broker start`)"
    )
}

#[cfg(test)]
mod tests {
    use agent_client_protocol::v1::schema::TextContent;
    use serde_json::json;

    use workbee_core::StopReason;

    use super::*;

    /// Short-path tempdir for Unix-socket-length-sensitive tests: prefers `/tmp` (keeps UDS
    /// paths under the limit outside the sandbox), falls back to the default temp dir when
    /// `/tmp` is not writable (inside a sandbox).
    fn short_tempdir() -> std::io::Result<tempfile::TempDir> {
        match tempfile::tempdir_in("/tmp") {
            Ok(dir) => Ok(dir),
            Err(_) => tempfile::tempdir(),
        }
    }

    #[test]
    fn prompt_text_joins_text_and_resource_links() {
        let blocks = vec![
            ContentBlock::Text(TextContent::new("fix the bug")),
            ContentBlock::ResourceLink(agent_client_protocol::v1::schema::ResourceLink::new(
                "spec",
                "file:///spec.md",
            )),
        ];
        assert_eq!(
            prompt_text(&blocks).expect("prompt"),
            "fix the bug\nspec: file:///spec.md"
        );
    }

    #[test]
    fn prompt_text_extracts_embedded_resources_and_degrades_non_text_blocks() {
        use agent_client_protocol::v1::schema::{
            BlobResourceContents, EmbeddedResource, EmbeddedResourceResource, ImageContent,
            TextResourceContents,
        };

        assert!(prompt_text(&[]).is_err());
        assert!(prompt_text(&[ContentBlock::Text(TextContent::new("   "))]).is_err());

        let text_resource = ContentBlock::Resource(EmbeddedResource::new(
            EmbeddedResourceResource::TextResourceContents(TextResourceContents::new(
                "fn main() {}",
                "file:///src/main.rs",
            )),
        ));
        let image = ContentBlock::Image(ImageContent::new("aGk=", "image/png"));
        let blob = ContentBlock::Resource(EmbeddedResource::new(
            EmbeddedResourceResource::BlobResourceContents(
                BlobResourceContents::new("YWJj", "file:///bin.dat")
                    .mime_type("application/octet-stream"),
            ),
        ));
        let rendered = prompt_text(&[
            ContentBlock::Text(TextContent::new("Review this")),
            text_resource,
            image,
            blob,
        ])
        .expect("mixed prompt degrades cleanly");
        assert!(rendered.contains("Review this"), "{rendered}");
        assert!(rendered.contains("file:///src/main.rs"), "{rendered}");
        assert!(rendered.contains("fn main() {}"), "{rendered}");
        assert!(
            rendered.contains("[image omitted: images are not accepted in system instructions]"),
            "{rendered}"
        );
        assert!(
            rendered.contains("[omitted binary resource: file:///bin.dat"),
            "{rendered}"
        );
    }

    #[test]
    fn terminal_auth_method_serializes_as_the_registry_expects() {
        let method = terminal_auth_method();
        let value = serde_json::to_value(&method).expect("serialize auth method");
        assert_eq!(value["type"], json!("terminal"), "{value}");
        assert_eq!(value["id"], json!(TERMINAL_AUTH_METHOD_ID), "{value}");
        assert_eq!(value["args"], json!(["init"]), "{value}");
        let description = value["description"].as_str().expect("description");
        assert!(description.contains("LLM endpoint"), "{description}");
        assert!(description.contains("workbee init"), "{description}");
        // The typed SDK client must read it back as a terminal method, not drop it.
        let decoded: AuthMethod = serde_json::from_value(value).expect("decode auth method");
        assert!(matches!(decoded, AuthMethod::Terminal(_)));
    }

    #[test]
    fn authenticate_revalidates_the_llm_configuration() {
        use agent_client_protocol::ErrorCode;
        use workbee_broker::RuntimePaths;

        let tmp = short_tempdir().expect("short /tmp dir");
        let runtime = RuntimePaths::new(tmp.path().join("runtime"));
        let launcher = || BrokerLauncher::new(runtime.clone());

        let unconfigured = ConnectionState::new(WorkbeeConfig::default(), launcher());
        let err = authenticate(
            &unconfigured,
            &AuthenticateRequest::new(TERMINAL_AUTH_METHOD_ID),
        )
        .expect_err("an unconfigured agent must refuse authenticate");
        let protocol = err.into_protocol_error();
        assert_eq!(protocol.code, ErrorCode::AUTH_REQUIRED);
        assert!(
            protocol.message.contains("workbee init"),
            "{}",
            protocol.message
        );

        let mut configured = WorkbeeConfig::default();
        configured.llm.base_url = Some("http://127.0.0.1:4000/v1".to_string());
        let configured = ConnectionState::new(configured, launcher());
        authenticate(
            &configured,
            &AuthenticateRequest::new(TERMINAL_AUTH_METHOD_ID),
        )
        .expect("a configured agent authenticates");

        let err = authenticate(&configured, &AuthenticateRequest::new("bogus-method"))
            .expect_err("unknown methods must be rejected");
        let protocol = err.into_protocol_error();
        assert_eq!(protocol.code, ErrorCode::INVALID_PARAMS);
        assert!(protocol.data.is_some(), "{protocol:?}");
    }

    #[test]
    fn reason_labels_match_the_canonical_wire_values() {
        for reason in [
            StopReason::Completed,
            StopReason::MaxSteps,
            StopReason::Timeout,
            StopReason::LoopBreaker,
            StopReason::Cancelled,
            StopReason::PolicyDenied,
            StopReason::ContextExhausted,
            StopReason::Failed,
        ] {
            assert_eq!(
                json!(reason_label(reason)),
                serde_json::to_value(reason).expect("serialize stop reason")
            );
        }
    }

    #[test]
    fn prompt_capabilities_follow_the_images_enabled_config() {
        let enabled = serde_json::to_value(prompt_capabilities(&AcpConfig::default()))
            .expect("serialize capabilities");
        assert_eq!(enabled["image"], true);
        assert_eq!(enabled["embeddedContext"], true);
        assert_eq!(enabled["audio"], false);

        let disabled = AcpConfig {
            images_enabled: false,
            ..AcpConfig::default()
        };
        let value = serde_json::to_value(prompt_capabilities(&disabled)).expect("serialize");
        assert_eq!(value["image"], false);
        assert_eq!(value["embeddedContext"], true);
    }

    #[test]
    fn prompt_content_stages_inline_images_and_never_echoes_base64() {
        use agent_client_protocol::v1::schema::ImageContent;

        let tmp = tempfile::tempdir().expect("tempdir");
        let bytes = b"inline image bytes";
        let encoded = BASE64_STANDARD.encode(bytes);
        let blocks = vec![
            ContentBlock::Text(TextContent::new("review this")),
            ContentBlock::Image(ImageContent::new(encoded.clone(), "image/png")),
        ];
        let (text, images) =
            prompt_content(&blocks, &AcpConfig::default(), tmp.path()).expect("prompt");
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].bytes, bytes.len());
        assert_eq!(images[0].mime, "image/png");
        assert!(text.contains("review this"));
        assert!(text.contains("[image: image/png, 18 bytes, sha256:"));
        assert!(!text.contains(&encoded), "base64 must not enter the prompt");
        let path = tmp
            .path()
            .join("attachments")
            .join(format!("{}.png", images[0].sha256));
        assert!(path.is_file(), "attachment must be staged under data_dir");
        assert_eq!(std::fs::read(&path).expect("staged bytes"), bytes);
    }

    #[test]
    fn prompt_content_degrades_disabled_uri_only_invalid_and_oversized_images() {
        use agent_client_protocol::v1::schema::ImageContent;

        let tmp = tempfile::tempdir().expect("tempdir");
        let encoded = BASE64_STANDARD.encode(b"ok");

        let disabled = AcpConfig {
            images_enabled: false,
            ..AcpConfig::default()
        };
        let (text, images) = prompt_content(
            &[ContentBlock::Image(ImageContent::new(
                &encoded,
                "image/png",
            ))],
            &disabled,
            tmp.path(),
        )
        .expect("disabled still produces a prompt");
        assert!(images.is_empty());
        assert!(
            text.contains("[image omitted: image input disabled]"),
            "{text}"
        );

        let uri_only = ImageContent::new("", "image/png").uri("file:///Users/shared/secret.png");
        let (text, images) = prompt_content(
            &[
                ContentBlock::Text(TextContent::new("look")),
                ContentBlock::Image(uri_only),
            ],
            &AcpConfig::default(),
            tmp.path(),
        )
        .expect("URI-only image degrades");
        assert!(images.is_empty());
        assert!(
            text.contains("[image omitted: URI-only images are not supported]"),
            "{text}"
        );
        assert!(!text.contains("secret.png"));

        let (text, images) = prompt_content(
            &[ContentBlock::Image(ImageContent::new(
                &encoded,
                "image/svg+xml",
            ))],
            &AcpConfig::default(),
            tmp.path(),
        )
        .expect("unsupported MIME degrades");
        assert!(images.is_empty());
        assert!(
            text.contains("[image omitted: MIME type not allowed: image/svg+xml]"),
            "{text}"
        );

        let (text, images) = prompt_content(
            &[ContentBlock::Image(ImageContent::new(
                "not-base64!",
                "image/png",
            ))],
            &AcpConfig::default(),
            tmp.path(),
        )
        .expect("bad base64 degrades");
        assert!(images.is_empty());
        assert!(
            text.contains("[image omitted: invalid base64 image data]"),
            "{text}"
        );

        let tiny = AcpConfig {
            max_image_bytes: 1,
            ..AcpConfig::default()
        };
        let (text, images) = prompt_content(
            &[ContentBlock::Image(ImageContent::new(
                &encoded,
                "image/png",
            ))],
            &tiny,
            tmp.path(),
        )
        .expect("oversized image degrades");
        assert!(images.is_empty());
        assert!(
            text.contains("[image omitted: image exceeds the 1 byte limit]"),
            "{text}"
        );

        let none = AcpConfig {
            max_images_per_turn: 0,
            ..AcpConfig::default()
        };
        let (text, images) = prompt_content(
            &[ContentBlock::Image(ImageContent::new(
                &encoded,
                "image/png",
            ))],
            &none,
            tmp.path(),
        )
        .expect("zero image count degrades");
        assert!(images.is_empty());
        assert!(
            text.contains("[image omitted: image count limit exceeded]"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn an_interrupted_turn_reads_the_run_transcript_for_its_handoff() {
        use workbee_broker::RuntimePaths;

        let tmp = short_tempdir().expect("short /tmp dir");
        let mut config = WorkbeeConfig::default();
        config.llm.base_url = Some("http://127.0.0.1:4000/v1".to_string());
        config.storage.data_dir = Some(tmp.path().join("data"));
        let state = ConnectionState::new(
            config,
            BrokerLauncher::new(RuntimePaths::new(tmp.path().join("runtime"))),
        );
        let broker_session = "sess_01ARZ3NDEKTSV4RRFFQ69G5FAV";

        // Transcripts can be switched off or pruned, so the handoff has to fall back instead of
        // failing the turn.
        assert!(
            run_transcript_tail(&state, broker_session).await.is_none(),
            "a missing transcript leaves the status fields to carry the handoff"
        );

        let layout = state
            .config()
            .resolve_storage_layout()
            .expect("storage layout");
        std::fs::create_dir_all(layout.transcripts_dir()).expect("transcripts dir");
        let entries = [
            json!({
                "schemaVersion": 1,
                "ts": "2026-01-01T00:00:00Z",
                "sessionId": broker_session,
                "runId": "wb_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "step": 4,
                "role": "assistant",
                "toolName": "execute_code",
                "content": "I edited state.rs and was about to run cargo check"
            }),
            json!({
                "schemaVersion": 1,
                "ts": "2026-01-01T00:00:00Z",
                "sessionId": broker_session,
                "runId": "wb_01ARZ3NDEKTSV4RRFFQ69G5FAV",
                "step": 4,
                "role": "tool",
                "toolName": "execute_code",
                "content": "cargo check -p workbee-acp\nfinished ok"
            }),
        ];
        let body = entries
            .iter()
            .map(|entry| entry.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(layout.transcript_path(broker_session), format!("{body}\n"))
            .expect("write transcript");

        let tail = run_transcript_tail(&state, broker_session)
            .await
            .expect("the run transcript carries the last progress");
        assert!(
            tail.contains(
                "last assistant text: I edited state.rs and was about to run cargo check"
            ),
            "{tail}"
        );
        assert!(
            tail.contains("last tool execute_code: cargo check -p workbee-acp finished ok"),
            "{tail}"
        );
    }
}
