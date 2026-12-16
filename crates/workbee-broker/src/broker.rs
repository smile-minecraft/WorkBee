//! Broker daemon: UDS server, session registry, admission control, background monitors.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use chrono::Utc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use workbee_core::{
    LimitsConfig, PermissionsConfig, PolicyProfile, PresetsConfig, RetentionConfig, RulesConfig,
    StopReason, StorageLayout, escape_glob_literal, is_protected_branch,
};

use crate::agent::confirmations::CONFIRM_PUBLISH_PR_TAG;
use crate::agent::confirmations::PublishConfirmations;
use crate::agent::session_tmp;
use crate::attachments;
use crate::cache::ReadCache;
use crate::cost::{Admission, CostCaps, CostLedger};
use crate::error::BrokerError;
use crate::protocol::{
    self, BrokerInfoResult, BrokerShutdown, CacheStatus, CancelSessionParams, CancelSessionResult,
    CancellationOutcome, DailyTokens, DataDirStatus, DetailLevel, Event, EventFrame,
    GetStatusParams, GetStatusResult, ImageRef, ListSessionsParams, ListSessionsResult,
    LlmEndpointInfo, LlmInfo, ProfilePresets, QueueStatus, Request, RequestBody, Response,
    SessionOutcome, SessionState, ShutdownParams, ShutdownReason, ShutdownResult,
    SpawnSessionParams, SpawnSessionResult, SubscribeEventsResult, WaitMode, WorktreeStatus,
    error_code, worktree_branch_name,
};
use crate::runtime::RuntimePaths;
use crate::scheduler::{DEFAULT_RAM_CHECK_INTERVAL, MemoryProbe, RamGate, Scheduler, SysinfoProbe};
use crate::session::{
    DynSessionRunner, SessionMeter, SessionRecord, SessionTask, resolve_limits, wait_until,
};
use crate::worktree::{GitCheckoutState, WorktreeManager, head_sha, inspect_git_checkout};

/// Default number of finished sessions retained for `get_status` lookups.
pub const DEFAULT_SESSION_RETENTION: usize = 512;

/// Default cadence for reclaiming stale worktrees.
pub const DEFAULT_WORKTREE_GC_INTERVAL: Duration = Duration::from_secs(60);

/// Default grace period granted to a runner after a cancel request.
pub const DEFAULT_CANCEL_GRACE: Duration = Duration::from_secs(5);

/// Environment variable overriding the runtime IPC directory (used by tests and alternate prefixes).
pub const ENV_WORKBEE_RUNTIME_DIR: &str = "WORKBEE_RUNTIME_DIR";

/// Requests one connection may have dispatched at the same time.
const MAX_IN_FLIGHT_PER_CONNECTION: usize = 64;

/// Static broker configuration resolved from `config.toml` + `StorageLayout`.
#[derive(Debug, Clone)]
pub struct BrokerConfig {
    /// Runtime IPC directory (`/tmp/workbee-<uid>` by default).
    pub runtime: RuntimePaths,
    /// Validated data directory layout.
    pub layout: StorageLayout,
    /// Resource and execution ceilings.
    pub limits: LimitsConfig,
    /// Rules and skill ceilings.
    pub rules: RulesConfig,
    /// Preset allowlists per profile.
    pub presets: PresetsConfig,
    /// Configurable permission boundaries (`[permissions]`).
    pub permissions: PermissionsConfig,
    /// ACP-side image ceilings, re-applied by the broker at spawn time.
    pub acp: workbee_core::AcpConfig,
    /// Whether worktrees share one build cache.
    pub share_build_caches: bool,
    /// Dependency pre-warming for new worktrees (`[worktree]`).
    pub worktree: workbee_core::WorktreeConfig,
    /// Idle timeout after which the daemon exits; `None` keeps it alive forever.
    pub idle_timeout: Option<Duration>,
    /// RAM sampling cadence.
    pub ram_check_interval: Duration,
    /// Stale worktree GC cadence; `None` disables the loop.
    pub worktree_gc_interval: Option<Duration>,
    /// Finished sessions retained in memory.
    pub session_retention: usize,
    /// Read cache byte budget.
    pub cache_bytes: usize,
    /// Grace period granted to a runner after a cancel request.
    pub cancel_grace: Duration,
    /// Fingerprint of the configuration this daemon loaded, reported by `broker_info`.
    pub config_fingerprint: Option<String>,
    /// Secret-free endpoint summary reported by `broker_info`.
    pub llm: Option<LlmInfo>,
    /// Daemon log file reported by `broker_info`.
    pub log_file: Option<PathBuf>,
}

impl BrokerConfig {
    /// Builds the default broker configuration for a resolved layout.
    pub fn new(layout: StorageLayout) -> Self {
        Self {
            runtime: runtime_paths_from_env(),
            layout,
            limits: LimitsConfig::default(),
            rules: RulesConfig::default(),
            presets: PresetsConfig::default(),
            permissions: PermissionsConfig::default(),
            acp: workbee_core::AcpConfig::default(),
            share_build_caches: true,
            worktree: workbee_core::WorktreeConfig::default(),
            idle_timeout: Some(Duration::from_secs(300)),
            ram_check_interval: DEFAULT_RAM_CHECK_INTERVAL,
            worktree_gc_interval: Some(DEFAULT_WORKTREE_GC_INTERVAL),
            session_retention: DEFAULT_SESSION_RETENTION,
            cache_bytes: crate::BROKER_READ_CACHE_MAX_BYTES,
            cancel_grace: DEFAULT_CANCEL_GRACE,
            config_fingerprint: None,
            llm: None,
            log_file: None,
        }
    }

    /// Applies `[limits]`, `[rules]`, `[presets]`, and `[storage]` from a `config.toml` value.
    pub fn with_workbee_config(mut self, config: &workbee_core::WorkbeeConfig) -> Self {
        self.limits = config.limits.clone();
        self.rules = config.rules.clone();
        self.presets = config.presets.clone();
        self.permissions = config.permissions.clone();
        self.acp = config.acp;
        self.share_build_caches = config.storage.share_build_caches;
        self.worktree = config.worktree.clone();
        self.idle_timeout = match config.broker.idle_timeout_secs {
            0 => None,
            secs => Some(Duration::from_secs(secs)),
        };
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let endpoints: Vec<LlmEndpointInfo> = [
            PolicyProfile::Scout,
            PolicyProfile::Verifier,
            PolicyProfile::Editor,
        ]
        .into_iter()
        .filter_map(|profile| {
            config
                .llm
                .resolve(profile, home.as_deref())
                .map(|endpoint| LlmEndpointInfo {
                    profile,
                    base_url: endpoint.base_url,
                    model: endpoint.model,
                    api_key: endpoint.api_key.describe(),
                })
        })
        .collect();
        self.llm = (!endpoints.is_empty()).then_some(LlmInfo { endpoints });
        self
    }

    /// Records the configuration fingerprint reported by `broker_info`.
    pub fn with_config_fingerprint(mut self, fingerprint: impl Into<String>) -> Self {
        self.config_fingerprint = Some(fingerprint.into());
        self
    }

    /// Records the daemon log file reported by `broker_info`.
    pub fn with_log_file(mut self, path: PathBuf) -> Self {
        self.log_file = Some(path);
        self
    }

    fn model_for(&self, profile: PolicyProfile) -> Option<String> {
        self.llm.as_ref().and_then(|llm| {
            llm.endpoints
                .iter()
                .find(|endpoint| endpoint.profile == profile)
                .map(|endpoint| endpoint.model.clone())
        })
    }

    /// Returns the retention settings of the bound layout.
    pub fn retention(&self) -> &RetentionConfig {
        self.layout.retention()
    }

    /// Overrides the runtime IPC directory.
    pub fn with_runtime(mut self, runtime: RuntimePaths) -> Self {
        self.runtime = runtime;
        self
    }

    /// Overrides the idle timeout (`None` keeps the daemon alive indefinitely).
    pub fn with_idle_timeout(mut self, idle_timeout: Option<Duration>) -> Self {
        self.idle_timeout = idle_timeout;
        self
    }

    /// Overrides the RAM sampling cadence.
    pub fn with_ram_check_interval(mut self, interval: Duration) -> Self {
        self.ram_check_interval = interval;
        self
    }

    /// Overrides the stale-worktree GC cadence.
    pub fn with_worktree_gc_interval(mut self, interval: Option<Duration>) -> Self {
        self.worktree_gc_interval = interval;
        self
    }
}

/// Snapshot of one session table entry used for retention and cancellation bookkeeping.
#[derive(Debug)]
struct SessionEntry {
    record: SessionRecord,
    keep_worktree: bool,
}

/// Local UDS resource broker.
#[derive(Debug)]
pub struct Broker {
    config: BrokerConfig,
    runner: Arc<dyn DynSessionRunner>,
    scheduler: Arc<Scheduler>,
    cache: Arc<ReadCache>,
    worktrees: WorktreeManager,
    sessions: Mutex<BTreeMap<String, SessionEntry>>,
    status_tx: watch::Sender<u64>,
    events: broadcast::Sender<EventFrame>,
    connections: AtomicUsize,
    shutdown: CancellationToken,
    /// Signal the operator (or the OS) used to stop this daemon, when it was one.
    shutdown_signal: Mutex<Option<&'static str>>,
    started_at: chrono::DateTime<Utc>,
    last_activity: Mutex<Instant>,
    cost: Arc<CostLedger>,
    /// Pending ACP publish confirmations routed back from the owning client connection.
    publish_confirmations: Arc<PublishConfirmations>,
}

impl Broker {
    /// Starts building a broker for `config`.
    pub fn builder(config: BrokerConfig) -> BrokerBuilder {
        BrokerBuilder::new(config)
    }

    /// Returns the immutable broker configuration.
    pub fn config(&self) -> &BrokerConfig {
        &self.config
    }

    /// Returns the scheduler.
    pub fn scheduler(&self) -> &Arc<Scheduler> {
        &self.scheduler
    }

    /// Returns the RAM-only read cache.
    pub fn cache(&self) -> &Arc<ReadCache> {
        &self.cache
    }

    /// Returns the worktree manager.
    pub fn worktrees(&self) -> &WorktreeManager {
        &self.worktrees
    }

    /// Returns the runtime IPC paths.
    pub fn runtime(&self) -> &RuntimePaths {
        &self.config.runtime
    }

    /// Returns the broadcast channel carrying session and Agent progress events.
    pub fn events(&self) -> &broadcast::Sender<EventFrame> {
        &self.events
    }

    /// Returns the shutdown token; cancelling it stops [`Broker::run`] gracefully.
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// Requests a graceful shutdown.
    pub fn shutdown(&self) {
        self.shutdown.cancel();
    }

    /// Records the signal that asked this daemon to stop, so the shutdown log names it.
    pub fn record_shutdown_signal(&self, signal: &'static str) {
        *self
            .shutdown_signal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(signal);
    }

    /// Returns the number of sessions currently queued or running.
    pub fn active_session_count(&self) -> usize {
        self.sessions()
            .values()
            .filter(|entry| !entry.record.is_finished())
            .count()
    }

    /// Returns the number of client connections currently open.
    pub fn connection_count(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    /// Name of the signal that stopped this daemon, or `"none"` for an idle or IPC shutdown.
    fn shutdown_signal_name(&self) -> &'static str {
        self.shutdown_signal
            .lock()
            .map(|signal| signal.unwrap_or("none"))
            .unwrap_or("none")
    }

    /// Returns the number of retained sessions.
    pub fn retained_session_count(&self) -> usize {
        self.sessions().len()
    }

    /// Returns live queue and RAM gate state.
    pub fn queue_status(&self) -> QueueStatus {
        self.scheduler.queue_status()
    }

    /// Reclaims worktrees older than `stale_worktree_ttl_mins` that no live session owns.
    pub fn collect_stale_worktrees(&self) -> Result<workbee_core::GcReport, BrokerError> {
        let live: BTreeSet<String> = self
            .sessions()
            .iter()
            .filter(|(_, entry)| !entry.record.is_finished())
            .map(|(id, _)| id.clone())
            .collect();
        self.worktrees
            .gc_stale(&self.config.layout, Utc::now(), &live)
    }

    /// Binds the UDS endpoint, runs background monitors, and serves until shutdown.
    ///
    /// The socket file is removed before returning, so a later `connect_or_spawn` never observes a
    /// stale endpoint.
    pub async fn run(self: Arc<Self>) -> Result<(), BrokerError> {
        let reclaimed = session_tmp::gc_stale(self.config.layout.data_dir());
        if reclaimed > 0 {
            tracing::info!(removed = reclaimed, "reclaimed stale session temp dirs");
        }
        let reclaimed_images = attachments::gc_stale(self.config.layout.data_dir());
        if reclaimed_images > 0 {
            tracing::info!(
                removed = reclaimed_images,
                "reclaimed stale image attachments"
            );
        }
        let listener = self.bind()?;
        tracing::info!(
            socket = %self.config.runtime.socket_path().display(),
            data_dir = %self.config.layout.data_dir().display(),
            "workbee broker listening"
        );

        let mut background = Vec::new();
        background.push(tokio::spawn(
            Arc::clone(self.scheduler.gate()).monitor_loop(self.config.ram_check_interval),
        ));
        if let Some(interval) = self.config.worktree_gc_interval {
            background.push(tokio::spawn(Self::gc_loop(Arc::clone(&self), interval)));
        }
        if let Some(timeout) = self.config.idle_timeout {
            background.push(tokio::spawn(Self::idle_loop(Arc::clone(&self), timeout)));
        }

        loop {
            tokio::select! {
                biased;
                () = self.shutdown.cancelled() => break,
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _addr)) => {
                            let broker = Arc::clone(&self);
                            self.connections.fetch_add(1, Ordering::SeqCst);
                            tokio::spawn(async move {
                                broker.handle_connection(stream).await;
                                broker.connections.fetch_sub(1, Ordering::SeqCst);
                                broker.touch_activity();
                            });
                        }
                        Err(err) => {
                            if self.shutdown.is_cancelled() {
                                break;
                            }
                            return Err(BrokerError::io(self.config.runtime.socket_path(), err));
                        }
                    }
                }
            }
        }

        let reason = if self.shutdown_signal_name() != "none" || self.active_session_count() > 0 {
            ShutdownReason::Signal
        } else {
            ShutdownReason::Idle
        };
        tracing::info!(
            reason = ?reason,
            signal = self.shutdown_signal_name(),
            active_sessions = self.active_session_count(),
            connections = self.connection_count(),
            "workbee broker stopped"
        );
        self.broadcast_event(Event::BrokerShutdown(BrokerShutdown { reason }));
        for task in background {
            task.abort();
        }
        drop(listener);
        self.config.runtime.remove_socket()?;
        Ok(())
    }

    /// Binds the runtime socket, refusing to start when another broker is live.
    fn bind(&self) -> Result<UnixListener, BrokerError> {
        self.config.runtime.ensure_dir()?;
        let socket = self.config.runtime.socket_path();

        if socket.exists() {
            match std::os::unix::net::UnixStream::connect(&socket) {
                Ok(_) => return Err(BrokerError::AlreadyRunning),
                Err(_) => self.config.runtime.remove_socket()?,
            }
        }

        UnixListener::bind(&socket).map_err(|source| BrokerError::io(&socket, source))
    }

    async fn gc_loop(broker: Arc<Self>, interval: Duration) {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            match broker.collect_stale_worktrees() {
                Ok(report) if !report.removed_paths.is_empty() => {
                    tracing::info!(
                        removed = report.removed_paths.len(),
                        bytes = report.reclaimed_bytes,
                        "reclaimed stale worktrees"
                    );
                }
                Ok(_) => {}
                Err(err) => tracing::warn!(error = %err, "stale worktree GC failed"),
            }
            broker.evict_finished_sessions();
        }
    }

    async fn idle_loop(broker: Arc<Self>, timeout: Duration) {
        let tick = (timeout / 4).clamp(Duration::from_millis(20), Duration::from_secs(5));
        let mut ticker = tokio::time::interval(tick);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if broker.connections.load(Ordering::SeqCst) > 0 || broker.active_session_count() > 0 {
                broker.touch_activity();
                continue;
            }
            if broker.idle_for() >= timeout {
                tracing::info!(?timeout, "broker idle timeout reached; exiting");
                broker.shutdown.cancel();
                return;
            }
        }
    }

    fn idle_for(&self) -> Duration {
        self.last_activity
            .lock()
            .map(|instant| instant.elapsed())
            .unwrap_or_default()
    }

    fn touch_activity(&self) {
        if let Ok(mut guard) = self.last_activity.lock() {
            *guard = Instant::now();
        }
    }

    fn sessions(&self) -> MutexGuard<'_, BTreeMap<String, SessionEntry>> {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn status_receiver(&self) -> watch::Receiver<u64> {
        self.status_tx.subscribe()
    }

    fn notify_status_change(&self) {
        // Compute the next value before sending: keeping a `borrow()` guard alive across
        // `send_replace` would hold the watch lock while the send tries to take it.
        let next = {
            let current = self.status_tx.borrow();
            current.wrapping_add(1)
        };
        self.status_tx.send_replace(next);
    }

    fn broadcast_event(&self, event: Event) {
        let _ = self.events.send(EventFrame::new(event));
    }

    fn broadcast_session(&self, record: &SessionRecord) {
        self.broadcast_event(Event::SessionUpdate(Box::new(record.status())));
    }

    /// Serves one client connection until it closes.
    ///
    /// Requests are dispatched concurrently (bounded by [`MAX_IN_FLIGHT_PER_CONNECTION`]) so a
    /// long `get_status(wait: true)` never blocks a cancel or event stream on the same socket.
    /// One writer task owns the write half, keeping frames atomic and responses matched by id.
    async fn handle_connection(self: &Arc<Self>, stream: UnixStream) {
        let (read_half, write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let (outbound_tx, outbound_rx) = mpsc::channel::<Outbound>(64);
        let writer = tokio::spawn(write_loop(BufWriter::new(write_half), outbound_rx));

        let mut events = self.events.subscribe();
        let filter: Arc<Mutex<SubscriptionFilter>> =
            Arc::new(Mutex::new(SubscriptionFilter::default()));
        let mut in_flight = JoinSet::new();
        let mut line = String::new();

        loop {
            line.clear();
            tokio::select! {
                read = reader.read_line(&mut line) => {
                    match read {
                        Ok(0) => break,
                        Ok(bytes) if bytes > protocol::MAX_FRAME_BYTES => {
                            let response = Response::protocol_failure(
                                0,
                                error_code::INVALID_REQUEST,
                                format!("frame of {bytes} bytes exceeds the limit"),
                            );
                            if outbound_tx.send(Outbound::Response(response)).await.is_err() {
                                break;
                            }
                        }
                        Ok(_) => {
                            // Backpressure: never let one client queue unbounded work.
                            if in_flight.len() >= MAX_IN_FLIGHT_PER_CONNECTION
                                && in_flight.join_next().await.is_none()
                            {
                                break;
                            }
                            let broker = Arc::clone(self);
                            let outbound = outbound_tx.clone();
                            let filter = Arc::clone(&filter);
                            let requested_sandbox_actions = sandbox_actions_requested(&line);
                            let line = std::mem::take(&mut line);
                            in_flight.spawn(async move {
                                let response = broker.dispatch_line(line.trim_end()).await;
                                if response.ok
                                    && let Some(ids) = subscribed_ids(&response)
                                {
                                    let mut filter = filter.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                    filter.session_ids = Some(ids);
                                    filter.include_sandbox_actions = requested_sandbox_actions;
                                }
                                let _ = outbound.send(Outbound::Response(response)).await;
                                broker.touch_activity();
                            });
                        }
                        Err(_) => break,
                    }
                }
                received = events.recv() => {
                    match received {
                        Ok(frame) => {
                            let subscribed = {
                                let filter = filter.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                if matches!(frame.event, Event::SandboxAction(_))
                                    && !filter.include_sandbox_actions
                                {
                                    false
                                } else {
                                    filter.session_ids.as_ref().is_some_and(|ids| match frame.event.session_id() {
                                        Some(session_id) => ids.is_empty() || ids.contains(session_id),
                                        None => true,
                                    })
                                }
                            };
                            if subscribed
                                && outbound_tx.send(Outbound::Event(frame)).await.is_err()
                            {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = in_flight.join_next(), if !in_flight.is_empty() => {}
            }
        }

        // A vanished client can no longer answer confirmation asks: fail them closed so no
        // `tools.publishPr` ever pushes on a guess.
        for session_id in filter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session_ids
            .clone()
            .unwrap_or_default()
        {
            self.publish_confirmations.drop_session(&session_id);
        }
        // Keep the contract of the old serial loop: a request that was already read finishes
        // even when the peer hangs up; only then does the writer drain and the task end.
        drop(outbound_tx);
        while in_flight.join_next().await.is_some() {}
        let _ = writer.await;
    }

    /// Decodes one request line and produces the response frame.
    ///
    /// Public so the ACP/MCP layers can be exercised without a socket in unit tests.
    pub async fn dispatch_line(self: &Arc<Self>, line: &str) -> Response {
        let request = match protocol::decode_request(line) {
            Ok(request) => request,
            Err(err) => {
                let id = protocol::salvage_request_id(line).unwrap_or(0);
                return Response::protocol_failure(
                    id,
                    error_code::INVALID_REQUEST,
                    err.to_string(),
                );
            }
        };
        self.dispatch(request).await
    }

    /// Handles one decoded request.
    pub async fn dispatch(self: &Arc<Self>, request: Request) -> Response {
        let id = request.id;
        if request.protocol_version != protocol::PROTOCOL_VERSION {
            return Response::protocol_failure(
                id,
                error_code::PROTOCOL_VERSION_MISMATCH,
                format!(
                    "broker speaks protocol version {}, client sent {}",
                    protocol::PROTOCOL_VERSION,
                    request.protocol_version
                ),
            );
        }

        let result = match request.body {
            RequestBody::SpawnSession(params) => self
                .spawn_session(*params)
                .await
                .and_then(|result| serde_json::to_value(result).map_err(BrokerError::from)),
            RequestBody::GetStatus(params) => self
                .get_status(params)
                .await
                .and_then(|result| serde_json::to_value(result).map_err(BrokerError::from)),
            RequestBody::CancelSession(params) => self
                .cancel_sessions(params)
                .await
                .and_then(|result| serde_json::to_value(result).map_err(BrokerError::from)),
            RequestBody::SubscribeEvents(params) => {
                let ids = params.session_ids;
                serde_json::to_value(SubscribeEventsResult { session_ids: ids })
                    .map_err(BrokerError::from)
            }
            RequestBody::BrokerInfo(_) => {
                serde_json::to_value(self.broker_info()).map_err(BrokerError::from)
            }
            RequestBody::ListSessions(params) => {
                serde_json::to_value(self.list_sessions(params)).map_err(BrokerError::from)
            }
            RequestBody::Shutdown(params) => self
                .request_shutdown(params)
                .await
                .and_then(|result| serde_json::to_value(result).map_err(BrokerError::from)),
            RequestBody::RespondPublishPrConfirmation(params) => {
                self.publish_confirmations
                    .respond(&params.confirmation_id, params.approved);
                serde_json::to_value(serde_json::json!({ "accepted": true }))
                    .map_err(BrokerError::from)
            }
        };

        match result {
            Ok(value) => Response {
                id,
                protocol_version: protocol::PROTOCOL_VERSION,
                ok: true,
                result: Some(value),
                error: None,
            },
            Err(err) => Response::failure(id, &err),
        }
    }

    /// Resolves ACP-staged images against the broker's own copy of the limits.
    ///
    /// Every rejection degrades to a warning and a text placeholder in the task prompt; a bad
    /// attachment never fails the session and never reaches a provider request.
    fn resolve_images(config: &BrokerConfig, staged: Vec<ImageRef>) -> Vec<crate::llm::ImagePart> {
        if !config.acp.images_enabled || config.acp.max_images_per_turn == 0 {
            return Vec::new();
        }
        let mut resolved = Vec::with_capacity(staged.len().min(config.acp.max_images_per_turn));
        if staged.len() > config.acp.max_images_per_turn {
            tracing::warn!(
                received = staged.len(),
                limit = config.acp.max_images_per_turn,
                "image count exceeded at the broker; extra images omitted"
            );
        }
        for reference in staged.into_iter().take(config.acp.max_images_per_turn) {
            match attachments::read_image(
                config.layout.data_dir(),
                &reference,
                config.acp.max_image_bytes,
            ) {
                Ok(image) => resolved.push(image),
                Err(err) => tracing::warn!(
                    error = %err,
                    "staged image rejected at the broker; keeping the text placeholder"
                ),
            }
        }
        resolved
    }

    async fn spawn_session(
        self: &Arc<Self>,
        params: SpawnSessionParams,
    ) -> Result<SpawnSessionResult, BrokerError> {
        let mut task = params.task;
        // Only the ACP face may ask the user before `tools.publishPr` pushes. Strip the mark
        // for every other caller (and for the ACP face when it is not "1"), so an MCP
        // `bee_spawn` bee can never trigger a popup, whatever tags it sends.
        let confirm_marked = task
            .caller
            .as_ref()
            .is_some_and(|caller| caller.kind == crate::protocol::CallerKind::Acp)
            && task
                .tags
                .get(CONFIRM_PUBLISH_PR_TAG)
                .is_some_and(|v| v == "1");
        if !confirm_marked {
            task.tags.remove(CONFIRM_PUBLISH_PR_TAG);
        }
        // Images are an ACP-only input. Strip them for MCP/CLI callers before resolving so a raw
        // IPC client cannot smuggle a reference into an orchestrated bee.
        let staged = if task
            .caller
            .as_ref()
            .is_some_and(|caller| caller.kind == crate::protocol::CallerKind::Acp)
        {
            std::mem::take(&mut task.images)
        } else {
            task.images.clear();
            Vec::new()
        };
        let images = Self::resolve_images(&self.config, staged);
        // MCP and ACP validate tags and branch names at their boundary; the broker re-checks so a
        // raw IPC client cannot admit a run with invalid tags or a protected/malformed branch.
        workbee_core::validate_tags(&task.tags)
            .map_err(|err| BrokerError::InvalidRequest(err.to_string()))?;
        if let Some(schema) = &task.output_schema {
            workbee_core::validate_output_schema(schema)
                .map_err(|err| BrokerError::InvalidRequest(err.to_string()))?;
        }
        if let Some(branch) = task.branch_name.as_deref() {
            workbee_core::validate_branch_name(branch).map_err(|err| {
                BrokerError::InvalidRequest(format!("branchName '{branch}' is invalid: {err}"))
            })?;
        }
        let mut effective = resolve_limits(
            &task,
            &self.config.limits,
            &self.config.rules,
            &self.config.permissions,
        )?;
        if let Some(budget) = self.config.limits.daily_token_budget {
            let running = self
                .sessions()
                .values()
                .filter(|entry| !entry.record.is_finished())
                .count();
            if let Admission::Refuse { used, reserved } = self.cost().admit(budget, running) {
                return Err(BrokerError::BudgetExhausted {
                    used,
                    reserved,
                    running,
                    budget,
                });
            }
        }
        let session_id = workbee_core::generate_session_id();
        let batch_id = match task.batch_id.as_deref().map(str::trim) {
            None | Some("") => workbee_core::generate_batch_id(),
            Some(batch_id) => {
                workbee_core::validate_batch_id(batch_id)
                    .map_err(|err| BrokerError::InvalidRequest(err.to_string()))?;
                batch_id.to_string()
            }
        };

        let mut scope_paths = task.scope_paths.clone();
        let mut external_branch: Option<String> = None;
        let mut external_base: Option<String> = None;
        // In-place git sessions run from the checkout root: scope globs are repo-root relative,
        // exactly as they are inside an isolated worktree.
        let mut in_place_root: Option<PathBuf> = None;
        let mut external_prewarm_source: Option<(PathBuf, PathBuf)> = None;

        if effective.profile == PolicyProfile::Editor {
            let canonical_cwd = task.cwd.canonicalize().unwrap_or_else(|_| task.cwd.clone());
            match inspect_git_checkout(&canonical_cwd)? {
                GitCheckoutState::NotAGitRepo => {
                    if !self.config.permissions.allow_non_git_editor {
                        return Err(BrokerError::InvalidRequest(format!(
                            "editor session requires a git repository (cwd '{}' is not in a git \
                             work tree; set [permissions].allow_non_git_editor = true to edit \
                             non-git directories)",
                            task.cwd.display()
                        )));
                    }
                    effective.use_worktree = false;
                    effective.keep_worktree = false;
                    if scope_paths.is_empty() && self.config.permissions.default_editor_scope_to_cwd
                    {
                        scope_paths.push("**".to_string());
                    }
                }
                GitCheckoutState::GitRepo {
                    repo_root,
                    toplevel,
                    is_linked_worktree,
                    branch,
                    ..
                } => {
                    let on_feature_branch =
                        branch.as_deref().is_some_and(|b| !is_protected_branch(b));
                    let reusable_linked = is_linked_worktree && on_feature_branch;

                    if !effective.use_worktree {
                        let in_place_permitted = reusable_linked
                            || (self.config.permissions.allow_in_place_editor
                                && (on_feature_branch
                                    || self.config.permissions.allow_protected_branch_in_place));
                        if in_place_permitted {
                            external_branch = branch.clone();
                            external_base = head_sha(&toplevel)?;
                        } else {
                            return Err(BrokerError::InvalidRequest(format!(
                                "editor session without an isolated worktree requires cwd '{}' to \
                                 be on a non-protected branch or inside an external linked \
                                 worktree (or set [permissions].allow_protected_branch_in_place = true)",
                                task.cwd.display()
                            )));
                        }
                    } else if reusable_linked
                        && self.config.permissions.reuse_linked_worktree
                        && task.use_worktree != Some(true)
                    {
                        effective.use_worktree = false;
                        effective.keep_worktree = false;
                        external_branch = branch.clone();
                        external_base = head_sha(&toplevel)?;
                    }

                    if !effective.use_worktree {
                        in_place_root = Some(toplevel.clone());
                        if is_linked_worktree && repo_root != toplevel {
                            external_prewarm_source = Some((repo_root, toplevel.clone()));
                        }
                    }

                    if scope_paths.is_empty() && self.config.permissions.default_editor_scope_to_cwd
                    {
                        let default_scope = match canonical_cwd.strip_prefix(&toplevel) {
                            Ok(rel) if rel.as_os_str().is_empty() => "**".to_string(),
                            Ok(rel) => match rel.to_str() {
                                Some(s) => format!("{}/**", escape_glob_literal(s)),
                                None => "**".to_string(),
                            },
                            Err(_) => "**".to_string(),
                        };
                        scope_paths.push(default_scope);
                    }
                }
            }
        }

        let managed_branch = task
            .branch_name
            .clone()
            .unwrap_or_else(|| worktree_branch_name(&session_id));

        let worktree = if effective.use_worktree {
            let manager = self.worktrees.clone();
            let repo_root = task.cwd.clone();
            let session = session_id.clone();
            let branch = managed_branch;
            let keep = effective.keep_worktree;
            Some(
                tokio::task::spawn_blocking(move || {
                    let worktree = manager.create(&repo_root, &session, &branch)?;
                    if keep {
                        manager.mark_kept(&worktree.path)?;
                    }
                    Ok::<_, BrokerError>(worktree)
                })
                .await
                .map_err(|err| BrokerError::TaskJoin(err.to_string()))??,
            )
        } else {
            if self.worktrees.prewarm_deps_enabled()
                && let Some((repo_root, target_worktree)) = external_prewarm_source
            {
                let fallback = self.worktrees.dep_prewarm_fallback();
                let target_for_log = target_worktree.clone();
                match tokio::task::spawn_blocking(move || {
                    crate::worktree::prewarm_dep_trees(&repo_root, &target_worktree, fallback)
                })
                .await
                {
                    Ok(report) => {
                        if let Some(notice) = report.unavailable_notice() {
                            tracing::warn!(
                                worktree = %target_for_log.display(),
                                notice = %notice,
                                "dependency pre-warming skipped for external linked worktree"
                            );
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            worktree = %target_for_log.display(),
                            error = %err,
                            "dependency pre-warming task failed for external linked worktree"
                        );
                    }
                }
            }
            None
        };

        let working_dir = worktree
            .as_ref()
            .map(|worktree| worktree.path.clone())
            .or(in_place_root)
            .unwrap_or_else(|| task.cwd.clone());
        let env = worktree
            .as_ref()
            .map(|worktree| worktree.env.clone())
            .unwrap_or_default();

        let runner = Arc::clone(&self.runner);
        let meter = Arc::new(SessionMeter::new());
        let cancel = CancellationToken::new();
        let mut record = SessionRecord::new(
            session_id.clone(),
            effective.profile,
            effective.clone(),
            task.project_id.clone(),
            task.work_id.clone(),
            task.tags.clone(),
            task.cwd.clone(),
        );
        record.cancel = cancel.clone();
        record.meter = Arc::clone(&meter);
        record.caller = task.caller.clone();
        record.batch_id = Some(batch_id.clone());
        record.working_dir = working_dir.clone();
        record.prompt_preview = crate::session::prompt_preview(&task.prompt, 120);
        record.model = task
            .model
            .clone()
            .or_else(|| self.config.model_for(effective.profile));
        // The external worktree is never recorded as broker-managed: finalize and cancel remove
        // `record.worktree_path`, and the caller's outer worktree must survive.
        let bound_branch = task
            .branch_name
            .clone()
            .or(external_branch)
            .or_else(|| worktree.as_ref().map(|worktree| worktree.branch.clone()));
        record.worktree_path = worktree.as_ref().map(|worktree| worktree.path.clone());
        record.branch_name = bound_branch.clone();
        record.base_commit = worktree
            .as_ref()
            .and_then(|worktree| worktree.base_commit.clone())
            .or_else(|| external_base.clone());
        let state = record.state;

        let session_task = SessionTask {
            session_id: session_id.clone(),
            working_dir,
            repo_root: task.cwd.clone(),
            prompt: task.prompt.clone(),
            images,
            model: task.model.clone(),
            project_id: task.project_id.clone(),
            work_id: task.work_id.clone(),
            tags: task.tags.clone(),
            scope_paths,
            limits: effective.clone(),
            acceptance: task.acceptance.clone(),
            env,
            worktree_path: worktree.as_ref().map(|worktree| worktree.path.clone()),
            branch_name: bound_branch.clone(),
            base_commit: worktree
                .as_ref()
                .and_then(|worktree| worktree.base_commit.clone())
                .or(external_base),
            system_prompt_append: task.system_prompt_append.clone(),
            additional_directories: task.additional_directories.clone(),
            batch_id: Some(batch_id.clone()),
            output_schema: task.output_schema.clone(),
            cost: Arc::clone(&self.cost),
            cancel: cancel.clone(),
        };

        self.sessions().insert(
            session_id.clone(),
            SessionEntry {
                record,
                keep_worktree: effective.keep_worktree,
            },
        );
        self.evict_finished_sessions_except(&session_id);

        let spawn_result = {
            let broker_ref = Arc::clone(self);
            let session_id = session_id.clone();
            let meter = Arc::clone(&meter);
            tokio::spawn(async move {
                broker_ref
                    .run_session(session_id, session_task, runner, meter)
                    .await;
            })
        };
        {
            let mut sessions = self.sessions();
            if let Some(entry) = sessions.get_mut(&session_id) {
                entry.record.task = Some(spawn_result);
            }
        }
        self.notify_status_change();
        self.touch_activity();

        Ok(SpawnSessionResult {
            session_id,
            work_id: task.work_id,
            batch_id: Some(batch_id),
            worktree_path: worktree.as_ref().map(|worktree| worktree.path.clone()),
            branch_name: bound_branch,
            state,
            effective_limits: effective,
        })
    }

    async fn run_session(
        self: Arc<Self>,
        session_id: String,
        task: SessionTask,
        runner: Arc<dyn DynSessionRunner>,
        meter: Arc<SessionMeter>,
    ) {
        let queue_start = Instant::now();
        {
            let mut sessions = self.sessions();
            if let Some(entry) = sessions.get_mut(&session_id) {
                entry.record.started_at = Some(Utc::now());
                entry.record.state = SessionState::Running;
                entry.record.queue_wait = queue_start.elapsed();
                meter.add_exec_queue_wait(entry.record.queue_wait.as_millis() as u64);
                self.broadcast_session(&entry.record);
            }
        }
        self.notify_status_change();

        let outcome = runner.run_boxed(task, Arc::clone(&meter)).await;
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(err) => SessionOutcome {
                stop_reason: StopReason::Failed,
                steps: meter.steps(),
                summary: Some(err.to_string()),
                telemetry_summary: None,
                pr_url: None,

                stop_detail: None,
                structured_output: None,
                structured_output_error: None,
            },
        };
        self.finalize_session(&session_id, outcome).await;
    }

    async fn finalize_session(&self, session_id: &str, outcome: SessionOutcome) {
        // A kept worktree the session never changed holds nothing to review, so it is removed
        // like a discarded one; decide before publishing the final status so `worktreePath`
        // never points at a directory about to disappear.
        //
        // Dependency notes come from the `<sessionId>.dep-prewarm.json` sidecar, which is
        // removed together with the worktree, so they are captured here while it still exists.
        let (kept_worktree, dependency_notes) = {
            let sessions = self.sessions();
            let Some(entry) = sessions.get(session_id) else {
                return;
            };
            if entry.record.is_finished() {
                return;
            }
            let dependency_notes = entry
                .record
                .worktree_path
                .as_deref()
                .map(crate::worktree::delivery::dependency_notes)
                .unwrap_or_default();
            let kept_worktree = entry
                .keep_worktree
                .then(|| entry.record.worktree_path.clone())
                .flatten()
                .map(|path| {
                    (
                        path,
                        entry.record.repo_root.clone(),
                        entry.record.base_commit.clone(),
                    )
                });
            (kept_worktree, dependency_notes)
        };
        // The runner has returned, so nothing writes to the worktree any more; removing it here,
        // before the final status is published, means no observer sees a finished session whose
        // worktree is still on disk.
        let pristine_removed = match kept_worktree {
            Some((path, repo_root, base)) => {
                let manager = self.worktrees.clone();
                tokio::task::spawn_blocking(move || {
                    WorktreeManager::is_pristine(&path, base.as_deref())
                        && manager.remove_path(&repo_root, &path).is_ok()
                })
                .await
                .unwrap_or(false)
            }
            None => false,
        };

        let worktree = {
            let mut sessions = self.sessions();
            let Some(entry) = sessions.get_mut(session_id) else {
                return;
            };
            if pristine_removed {
                entry.record.worktree_path = None;
            }
            if entry.record.is_finished() {
                return;
            }
            entry.record.dependency_notes = dependency_notes;
            entry.record.finish(outcome);
            let tokens = entry.record.tokens;
            self.cost.settle(
                session_id,
                tokens.input.saturating_add(tokens.output),
                entry.record.meter.cost_usd(),
            );
            let worktree = if entry.keep_worktree {
                None
            } else {
                entry
                    .record
                    .worktree_path
                    .clone()
                    .zip(Some(entry.record.repo_root.clone()))
            };
            self.broadcast_session(&entry.record);
            worktree
        };
        if let Some((path, repo_root)) = worktree {
            let manager = self.worktrees.clone();
            let _ =
                tokio::task::spawn_blocking(move || manager.remove_path(&repo_root, &path)).await;
        }
        self.notify_status_change();
        self.touch_activity();
    }

    async fn get_status(&self, params: GetStatusParams) -> Result<GetStatusResult, BrokerError> {
        let ids = self.resolve_status_ids(&params)?;
        let detail = params.resolved_detail();

        if params.wait {
            let budget = params
                .wait_timeout_secs
                .map(|secs| Duration::from_secs(secs.max(1)))
                .map(|requested| {
                    requested.min(Duration::from_secs(self.config.limits.default_timeout_secs))
                });
            let mut receiver = self.status_receiver();
            let mode = params.wait_mode;
            let check = || self.wait_condition(&ids, mode);
            let _ = wait_until(&mut receiver, budget, check).await?;
        }

        let (statuses, merge_targets) = {
            let sessions = self.sessions();
            let statuses: Vec<_> = ids
                .iter()
                .filter_map(|id| sessions.get(id).map(|entry| entry.record.status()))
                .collect();
            // Editor sessions with a branch are the only ones a merge dry run can compare.
            let merge_targets: Vec<MergeTarget> = ids
                .iter()
                .filter_map(|id| {
                    let record = &sessions.get(id)?.record;
                    if record.profile != PolicyProfile::Editor {
                        return None;
                    }
                    let branch = record.branch_name.clone()?;
                    Some((record.session_id.clone(), branch, record.repo_root.clone()))
                })
                .collect();
            (statuses, merge_targets)
        };
        let statuses = match detail {
            DetailLevel::Compact => statuses
                .into_iter()
                .map(protocol::SessionStatus::into_compact)
                .collect(),
            DetailLevel::Full => statuses,
        };
        // The dry run shells out to git per pair, so it never blocks a runtime worker.
        let (merge_conflicts, merge_conflicts_note) =
            tokio::task::spawn_blocking(move || compute_merge_conflicts(merge_targets))
                .await
                .unwrap_or_else(|err| {
                    (
                        None,
                        Some(format!(
                            "merge-conflict dry run could not be scheduled: {err}"
                        )),
                    )
                });

        Ok(GetStatusResult {
            sessions: statuses,
            queue: self.queue_status(),
            detail,
            merge_conflicts,
            merge_conflicts_note,
        })
    }

    /// Session ids a `get_status` request selects.
    ///
    /// `sessionIds` and `batchId` are mutually exclusive: silently intersecting them would hide
    /// a caller's typo, so passing both is an explicit error.
    fn resolve_status_ids(&self, params: &GetStatusParams) -> Result<Vec<String>, BrokerError> {
        match (&params.batch_id, params.session_ids.is_empty()) {
            (Some(_), false) => Err(BrokerError::InvalidRequest(
                "pass either sessionIds or batchId, not both".to_string(),
            )),
            (None, true) => Err(BrokerError::InvalidRequest(
                "sessionIds must contain at least one id (or pass batchId)".to_string(),
            )),
            (Some(batch_id), true) => Ok(self.batch_session_ids(batch_id)),
            (None, false) => Ok(params.session_ids.clone()),
        }
    }

    /// Retained sessions of one batch, in admission order.
    fn batch_session_ids(&self, batch_id: &str) -> Vec<String> {
        let sessions = self.sessions();
        let mut entries: Vec<_> = sessions
            .values()
            .filter(|entry| entry.record.batch_id.as_deref() == Some(batch_id))
            .collect();
        entries.sort_by_key(|entry| (entry.record.created_at, entry.record.session_id.clone()));
        entries
            .into_iter()
            .map(|entry| entry.record.session_id.clone())
            .collect()
    }

    fn cost(&self) -> &CostLedger {
        &self.cost
    }

    /// Every retained session in admission order, optionally without finished ones.
    pub fn list_sessions(&self, params: ListSessionsParams) -> ListSessionsResult {
        let mut sessions: Vec<_> = self
            .sessions()
            .values()
            .filter(|entry| params.include_finished || !entry.record.is_finished())
            .map(|entry| entry.record.status())
            .collect();
        sessions.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        ListSessionsResult {
            sessions,
            queue: self.queue_status(),
        }
    }

    /// Stops the daemon after the response is written; refuses while sessions are active unless
    /// `force` cancels them first.
    async fn request_shutdown(
        self: &Arc<Self>,
        params: ShutdownParams,
    ) -> Result<ShutdownResult, BrokerError> {
        let active: Vec<String> = self
            .sessions()
            .iter()
            .filter(|(_, entry)| !entry.record.is_finished())
            .map(|(id, _)| id.clone())
            .collect();
        if !active.is_empty() && !params.force {
            return Err(BrokerError::SessionsActive(active.len()));
        }
        for id in &active {
            self.cancel_one(id, false).await;
        }
        let stop = self.shutdown.clone();
        tokio::spawn(async move {
            // Let the connection task flush this response before the listener closes.
            tokio::time::sleep(Duration::from_millis(50)).await;
            stop.cancel();
        });
        tracing::info!(cancelled = active.len(), "shutdown requested over IPC");
        Ok(ShutdownResult {
            pid: std::process::id(),
            cancelled: active,
        })
    }

    fn wait_condition(&self, ids: &[String], mode: WaitMode) -> bool {
        let sessions = self.sessions();
        let finished = |id: &String| {
            sessions
                .get(id)
                .map(|entry| entry.record.is_finished())
                .unwrap_or(false)
        };
        match mode {
            WaitMode::All => ids.iter().all(finished),
            WaitMode::Any => ids.iter().any(finished),
        }
    }

    async fn cancel_sessions(
        &self,
        params: CancelSessionParams,
    ) -> Result<CancelSessionResult, BrokerError> {
        let mut session_ids = params.session_ids;
        if !params.batch_ids.is_empty() {
            let sessions = self.sessions();
            for entry in sessions.values() {
                if entry.record.is_finished() {
                    continue;
                }
                let in_batch = entry
                    .record
                    .batch_id
                    .as_deref()
                    .is_some_and(|batch| params.batch_ids.iter().any(|wanted| wanted == batch));
                if in_batch && !session_ids.contains(&entry.record.session_id) {
                    session_ids.push(entry.record.session_id.clone());
                }
            }
        }
        if session_ids.is_empty() {
            return Err(BrokerError::InvalidRequest(
                "sessionIds or batchIds must match at least one live session".to_string(),
            ));
        }

        let mut cancellations = Vec::with_capacity(session_ids.len());
        for session_id in session_ids {
            cancellations.push(self.cancel_one(&session_id, params.cleanup_worktrees).await);
        }
        Ok(CancelSessionResult { cancellations })
    }

    async fn cancel_one(&self, session_id: &str, cleanup_worktrees: bool) -> CancellationOutcome {
        let (handle, cancel, was_live, initial_worktree) = {
            let mut sessions = self.sessions();
            match sessions.get_mut(session_id) {
                Some(entry) => {
                    let was_live = !entry.record.is_finished();
                    let initial_worktree = entry.record.worktree_path.clone();
                    entry.record.cancel_requested = true;
                    entry.record.cancel.cancel();
                    let handle = if was_live {
                        entry.record.task.take()
                    } else {
                        None
                    };
                    (
                        handle,
                        entry.record.cancel.clone(),
                        was_live,
                        initial_worktree,
                    )
                }
                None => {
                    return CancellationOutcome {
                        session_id: session_id.to_string(),
                        cancelled: false,
                        state: SessionState::Finished,
                        worktree_removed: None,
                        error: Some(format!("session not found: {session_id}")),
                    };
                }
            }
        };
        let _ = cancel;

        if let Some(handle) = handle {
            let grace = self.config.cancel_grace;
            match tokio::time::timeout(grace, handle).await {
                Ok(_) => {}
                Err(_) => {
                    // The runner ignored cancellation; abort it and record a cancelled outcome.
                    let mut sessions = self.sessions();
                    if let Some(entry) = sessions.get_mut(session_id)
                        && !entry.record.is_finished()
                    {
                        entry.record.capture_dependency_notes();
                        entry.record.finish(SessionOutcome {
                            stop_reason: StopReason::Cancelled,
                            steps: entry.record.meter.steps(),
                            summary: Some("cancelled after grace period".to_string()),
                            telemetry_summary: None,
                            pr_url: None,

                            stop_detail: None,
                            structured_output: None,
                            structured_output_error: None,
                        });
                        entry.record.task = None;
                    }
                    drop(sessions);
                    self.notify_status_change();
                }
            }
        }

        let mut worktree_removed = None;
        if cleanup_worktrees {
            let target = {
                let mut sessions = self.sessions();
                sessions.get_mut(session_id).and_then(|entry| {
                    let path = entry.record.worktree_path.clone()?;
                    entry.record.worktree_path = None;
                    Some((path, entry.record.repo_root.clone()))
                })
            };
            if let Some((path, repo_root)) = target {
                let manager = self.worktrees.clone();
                let result =
                    tokio::task::spawn_blocking(move || manager.remove_path(&repo_root, &path))
                        .await
                        .map_err(|err| BrokerError::TaskJoin(err.to_string()))
                        .and_then(|result| result);
                worktree_removed = Some(result.is_ok());
            } else if initial_worktree.is_some_and(|path| !path.exists()) {
                // Finalizing an untouched kept worktree already removed it.
                worktree_removed = Some(true);
            }
        }

        let state = {
            let sessions = self.sessions();
            sessions
                .get(session_id)
                .map(|entry| entry.record.state)
                .unwrap_or(SessionState::Finished)
        };
        self.touch_activity();

        CancellationOutcome {
            session_id: session_id.to_string(),
            cancelled: was_live,
            state,
            worktree_removed,
            error: None,
        }
    }

    /// Builds the read-only `broker_info` payload.
    pub fn broker_info(&self) -> BrokerInfoResult {
        let status = self.cache.status();
        let allowed_profiles = vec![
            PolicyProfile::Scout,
            PolicyProfile::Editor,
            PolicyProfile::Verifier,
        ];
        let allowed_presets = allowed_profiles
            .iter()
            .map(|profile| {
                let allowlist =
                    workbee_core::PresetAllowlist::for_profile(*profile, &self.config.presets);
                ProfilePresets {
                    profile: *profile,
                    presets: allowlist.allowed_presets().iter().cloned().collect(),
                }
            })
            .collect();

        BrokerInfoResult {
            protocol_version: protocol::PROTOCOL_VERSION,
            pid: std::process::id(),
            data_dir: self.config.layout.data_dir().to_path_buf(),
            data_dir_status: self.data_dir_status(),
            data_dir_ephemeral: self.config.layout.is_ephemeral_fallback(),
            ram_free_ratio: self.scheduler.gate().last_free_ratio(),
            min_free_ram_ratio: self.config.limits.min_free_ram_ratio,
            ram_throttled: self.scheduler.gate().is_throttled(),
            queue: self.queue_status(),
            active_sessions: self.active_session_count(),
            retained_sessions: self.retained_session_count(),
            allowed_profiles,
            allowed_presets,
            cache: CacheStatus {
                entries: status.entries,
                bytes: status.bytes,
                capacity_bytes: status.capacity_bytes,
                hits: status.hits,
                misses: status.misses,
                evictions: status.evictions,
            },
            worktrees: WorktreeStatus {
                root: self.worktrees.worktrees_root().to_path_buf(),
                share_build_caches: self.config.share_build_caches,
                stale_ttl_mins: self.config.retention().stale_worktree_ttl_mins,
                retained: self.retained_worktree_count(),
            },
            idle_timeout_secs: self.config.idle_timeout.map(|timeout| timeout.as_secs()),
            started_at: self.started_at,
            version: env!("CARGO_PKG_VERSION").to_string(),
            config_fingerprint: self.config.config_fingerprint.clone(),
            llm: self.config.llm.clone(),
            log_file: self.config.log_file.clone(),
            daily_tokens: DailyTokens {
                used: self.cost.daily_tokens(),
                budget: self.config.limits.daily_token_budget,
                usd_used: self.cost.daily_usd(),
                usd_budget: self.config.limits.daily_usd_budget,
            },
            aimd_buckets: self.scheduler.aimd_status(),
            batches: self.cost.batch_status(),
        }
    }

    fn retained_worktree_count(&self) -> usize {
        self.sessions()
            .values()
            .filter(|entry| entry.record.worktree_path.is_some())
            .count()
    }

    fn data_dir_status(&self) -> DataDirStatus {
        if self.config.layout.is_ephemeral_fallback() {
            return DataDirStatus::EphemeralFallback;
        }
        match std::fs::metadata(self.config.layout.data_dir()) {
            Ok(metadata) if metadata.is_dir() => DataDirStatus::Ready,
            _ => DataDirStatus::Missing,
        }
    }

    fn evict_finished_sessions(&self) {
        self.evict_finished_sessions_except("");
    }

    fn evict_finished_sessions_except(&self, keep: &str) {
        let retention = self.config.session_retention;
        let mut sessions = self.sessions();
        if sessions.len() <= retention {
            return;
        }
        let mut finished: Vec<(String, chrono::DateTime<Utc>)> = sessions
            .iter()
            .filter(|(id, entry)| id.as_str() != keep && entry.record.is_finished())
            .map(|(id, entry)| {
                (
                    id.clone(),
                    entry.record.ended_at.unwrap_or(entry.record.created_at),
                )
            })
            .collect();
        finished.sort_by_key(|a| a.1);

        let mut excess = sessions.len().saturating_sub(retention);
        for (id, _) in finished {
            if excess == 0 {
                break;
            }
            sessions.remove(&id);
            excess -= 1;
        }
    }
}

async fn write_frame<W, T>(writer: &mut W, frame: &T) -> Result<(), BrokerError>
where
    W: AsyncWriteExt + Unpin,
    T: serde::Serialize,
{
    let bytes = protocol::encode_frame(frame)?;
    writer
        .write_all(&bytes)
        .await
        .map_err(|source| BrokerError::io(PathBuf::from("<socket>"), source))?;
    writer
        .flush()
        .await
        .map_err(|source| BrokerError::io(PathBuf::from("<socket>"), source))
}

/// One frame queued for a connection's writer task.
#[derive(Debug)]
enum Outbound {
    Response(Response),
    Event(EventFrame),
}

/// Writes queued frames in order, so concurrent responses and events never interleave bytes.
async fn write_loop<W>(mut writer: W, mut outbound: mpsc::Receiver<Outbound>)
where
    W: AsyncWriteExt + Unpin,
{
    while let Some(frame) = outbound.recv().await {
        let written = match &frame {
            Outbound::Response(response) => write_frame(&mut writer, response).await,
            Outbound::Event(event) => write_frame(&mut writer, event).await,
        };
        if written.is_err() {
            break;
        }
    }
    let _ = writer.flush().await;
}

#[derive(Debug, Default)]
struct SubscriptionFilter {
    session_ids: Option<BTreeSet<String>>,
    include_sandbox_actions: bool,
}

fn sandbox_actions_requested(line: &str) -> bool {
    let Ok(Request { body, .. }) = protocol::decode_request(line) else {
        return false;
    };
    matches!(
        body,
        RequestBody::SubscribeEvents(params) if params.include_sandbox_actions
    )
}

fn subscribed_ids(response: &Response) -> Option<BTreeSet<String>> {
    if !response.ok {
        return None;
    }
    let value = response.result.as_ref()?;
    if !value.get("sessionIds").is_some() {
        return None;
    }
    let parsed: SubscribeEventsResult = serde_json::from_value(value.clone()).ok()?;
    Some(parsed.session_ids.into_iter().collect())
}

/// Builder that wires a broker's scheduler, cache, worktree manager, and session runner.
#[derive(Debug)]
pub struct BrokerBuilder {
    config: BrokerConfig,
    runner: Option<Arc<dyn DynSessionRunner>>,
    publish_confirmations: Option<Arc<PublishConfirmations>>,
    probe: Option<Arc<dyn MemoryProbe>>,
    scheduler: Option<Arc<Scheduler>>,
    cache: Option<Arc<ReadCache>>,
    events: Option<broadcast::Sender<EventFrame>>,
}

impl BrokerBuilder {
    /// Creates a builder for `config`.
    pub fn new(config: BrokerConfig) -> Self {
        Self {
            config,
            runner: None,
            publish_confirmations: None,
            probe: None,
            scheduler: None,
            cache: None,
            events: None,
        }
    }

    /// Installs the session runner (the Agent Loop seam).
    pub fn runner(mut self, runner: Arc<dyn DynSessionRunner>) -> Self {
        self.runner = Some(runner);
        self
    }

    /// Installs the pending-publish-confirmation registry the Agent Loop runner shares.
    ///
    /// Required: the composition root creates one registry and injects the same `Arc` into
    /// both the runner and this builder, so an answer routed here reaches the waiting bee.
    pub fn publish_confirmations(mut self, confirmations: Arc<PublishConfirmations>) -> Self {
        self.publish_confirmations = Some(confirmations);
        self
    }

    /// Installs a shared event channel so the runner can publish Agent progress frames.
    pub fn event_sender(mut self, events: broadcast::Sender<EventFrame>) -> Self {
        self.events = Some(events);
        self
    }

    /// Installs a host memory probe (defaults to [`SysinfoProbe`]).
    pub fn memory_probe(mut self, probe: Arc<dyn MemoryProbe>) -> Self {
        self.probe = Some(probe);
        self
    }

    /// Installs a pre-built scheduler so a runner can share its permits and counters.
    pub fn scheduler(mut self, scheduler: Arc<Scheduler>) -> Self {
        self.scheduler = Some(scheduler);
        self
    }

    /// Installs a pre-built read cache so a runner can share RAM-only tool results.
    pub fn cache(mut self, cache: Arc<ReadCache>) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Finalises the broker.
    pub fn build(self) -> Result<Arc<Broker>, BrokerError> {
        let runner = self.runner.ok_or(BrokerError::RunnerUnavailable)?;
        let publish_confirmations = self
            .publish_confirmations
            .ok_or(BrokerError::RunnerUnavailable)?;
        let scheduler = self.scheduler.unwrap_or_else(|| {
            let probe = self
                .probe
                .unwrap_or_else(|| Arc::new(SysinfoProbe::default()));
            let gate = Arc::new(RamGate::new(probe, self.config.limits.min_free_ram_ratio));
            Arc::new(Scheduler::with_aimd(
                self.config.limits.max_io_concurrency,
                self.config.limits.max_exec_concurrency,
                gate,
                crate::llm::aimd::AimdConfig::from_limits(&self.config.limits),
            ))
        });
        let cache = self
            .cache
            .unwrap_or_else(|| Arc::new(ReadCache::new(self.config.cache_bytes)));
        let worktrees = WorktreeManager::with_prewarm(
            &self.config.layout,
            self.config.share_build_caches,
            self.config.worktree.clone(),
        );
        let (status_tx, _) = watch::channel(0);
        let events = self.events.unwrap_or_else(|| broadcast::channel(256).0);
        let cost = Arc::new(CostLedger::seed_from_telemetry(
            &self.config.layout.telemetry_files(),
            CostCaps::from_limits(&self.config.limits),
            self.config.limits.daily_token_budget,
        ));

        let broker = Arc::new(Broker {
            config: self.config,
            runner,
            scheduler,
            cache,
            worktrees,
            sessions: Mutex::new(BTreeMap::new()),
            status_tx,
            events,
            connections: AtomicUsize::new(0),
            shutdown: CancellationToken::new(),
            shutdown_signal: Mutex::new(None),
            started_at: Utc::now(),
            last_activity: Mutex::new(Instant::now()),
            cost,
            publish_confirmations,
        });
        Ok(broker)
    }
}

/// Resolves the runtime directory from `WORKBEE_RUNTIME_DIR` when set, else `/tmp/workbee-<uid>`.
pub fn runtime_paths_from_env() -> RuntimePaths {
    match std::env::var(ENV_WORKBEE_RUNTIME_DIR) {
        Ok(value) if !value.trim().is_empty() => RuntimePaths::new(PathBuf::from(value.trim())),
        _ => RuntimePaths::for_current_user(),
    }
}

/// One editor branch a merge dry run can compare: `(session_id, branch, repository root)`.
type MergeTarget = (String, String, PathBuf);

/// Upper bound on pairwise merge dry runs per status call.
const MAX_MERGE_CONFLICT_PAIRS: usize = 100;

/// Pairwise merge dry runs for the editor branches of one status report.
///
/// Returns `(Some(pairs), note)` when git supports `merge-tree --write-tree`, or
/// `(None, reason)` when it does not. Branches in different repositories or the same branch are
/// never compared. A failing pair is reported in `note` instead of failing the whole status.
fn compute_merge_conflicts(
    targets: Vec<MergeTarget>,
) -> (Option<Vec<protocol::MergeConflict>>, Option<String>) {
    let Some(version) = crate::worktree::git_version() else {
        return (
            None,
            Some("git is not runnable, so merge conflicts cannot be computed".to_string()),
        );
    };
    if !workbee_core::git_supports_merge_tree(version) {
        let (min_major, min_minor) = workbee_core::MIN_GIT_MERGE_TREE_VERSION;
        return (
            None,
            Some(format!(
                "git {}.{}.{} is older than {min_major}.{min_minor}, which \
                 `merge-tree --write-tree` (mergeConflicts) requires",
                version.0, version.1, version.2
            )),
        );
    }

    let mut conflicts = Vec::new();
    let mut notes = Vec::new();
    let mut pairs = 0usize;
    'outer: for (index, first) in targets.iter().enumerate() {
        for second in targets.iter().skip(index + 1) {
            if first.2 != second.2 || first.1 == second.1 {
                continue;
            }
            if pairs >= MAX_MERGE_CONFLICT_PAIRS {
                notes.push(format!(
                    "stopped after {MAX_MERGE_CONFLICT_PAIRS} branch pairs; the rest were not compared"
                ));
                break 'outer;
            }
            pairs += 1;
            match crate::worktree::merge_tree_conflicts(&first.2, &first.1, &second.1) {
                Ok(files) if files.is_empty() => {}
                Ok(files) => conflicts.push(protocol::MergeConflict {
                    sessions: [first.0.clone(), second.0.clone()],
                    files,
                }),
                Err(err) => notes.push(format!("{} x {}: {err}", first.0, second.0)),
            }
        }
    }
    (
        Some(conflicts),
        (!notes.is_empty()).then(|| notes.join("; ")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::Command;

    use serde_json::Value;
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
    use tokio::task::JoinHandle;
    use tokio::time::timeout;

    use workbee_core::MissingDataDirPolicy;

    use crate::client::BrokerClient;
    use crate::protocol::{
        BrokerInfoResult, PROTOCOL_VERSION, SessionStatus, SpawnTask, SubscribeEventsParams,
    };
    use crate::scheduler::FixedMemoryProbe;
    use crate::session::SessionRunner;
    use crate::worktree::head_sha;

    #[derive(Debug)]
    struct FakeRunner;

    impl SessionRunner for FakeRunner {
        async fn run(
            &self,
            task: SessionTask,
            meter: Arc<SessionMeter>,
        ) -> Result<SessionOutcome, BrokerError> {
            meter.set_steps(1);
            if task.prompt == "hold" {
                task.cancel.cancelled().await;
                return Ok(SessionOutcome {
                    stop_reason: StopReason::Cancelled,
                    steps: 1,
                    summary: Some("cancelled by test".to_string()),
                    telemetry_summary: None,
                    pr_url: None,

                    stop_detail: None,
                    structured_output: None,
                    structured_output_error: None,
                });
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            if task.cancel.is_cancelled() {
                return Ok(SessionOutcome {
                    stop_reason: StopReason::Cancelled,
                    steps: 1,
                    summary: Some("cancelled while running".to_string()),
                    telemetry_summary: None,
                    pr_url: None,

                    stop_detail: None,
                    structured_output: None,
                    structured_output_error: None,
                });
            }
            if task.prompt == "commit" {
                commit_all(&task.working_dir);
            }
            match task.prompt.as_str() {
                // Two bees editing the same line of the same file, committed on their own
                // branches, so a pairwise merge dry run must report README.md as conflicted.
                "conflict-left" => commit_file(&task.working_dir, "README.md", "hello left\n"),
                "conflict-right" => commit_file(&task.working_dir, "README.md", "hello right\n"),
                // Two bees editing different files: the same dry run must find no conflict.
                "distinct-a" => commit_file(&task.working_dir, "a.txt", "a\n"),
                "distinct-b" => commit_file(&task.working_dir, "b.txt", "b\n"),
                // One edit plus two preset executions, recorded from the real results.
                "preset-and-edit" => {
                    commit_file(&task.working_dir, "bee.txt", "one\ntwo\nthree\n");
                    meter.record_preset_run("cargo check", 0);
                    meter.record_preset_run("cargo test", 101);
                }
                // A multi-line answer long enough that a compact status must trim it.
                "long-summary" => {
                    return Ok(SessionOutcome::completed(
                        2,
                        format!("first line\n{}", "x".repeat(500)),
                    ));
                }
                _ => {}
            }
            if task.prompt == "report-images" {
                return Ok(SessionOutcome::completed(
                    1,
                    format!("images={}", task.images.len()),
                ));
            }
            if task.prompt == "report-confirm-tag" {
                let marked = task
                    .tags
                    .get(crate::agent::confirmations::CONFIRM_PUBLISH_PR_TAG)
                    .is_some_and(|v| v == "1");
                return Ok(SessionOutcome::completed(
                    1,
                    if marked { "marked" } else { "unmarked" },
                ));
            }
            if task.prompt == "tamper-lockfile" {
                std::fs::write(
                    task.working_dir.join("package-lock.json"),
                    "{\"lockfileVersion\": 3, \"name\": \"edited\"}\n",
                )
                .expect("edit lockfile");
            }
            if task.prompt == "probe-scope" {
                // Mirrors the agent: the policy root is the session worktree or working dir.
                let root = task
                    .worktree_path
                    .clone()
                    .unwrap_or_else(|| task.working_dir.clone());
                let policy = workbee_core::PolicyEngine::new(workbee_core::PolicyConfig {
                    profile: PolicyProfile::Editor,
                    scope_paths: task.scope_paths.clone(),
                    ..workbee_core::PolicyConfig::scout(root)
                })
                .expect("policy");
                let cwd = task.repo_root.canonicalize().expect("canonical cwd");
                let inside = policy.check_write(&cwd.join("index.ts")).is_ok();
                let outside = policy
                    .check_write(&cwd.parent().expect("parent").join("README.md"))
                    .is_ok();
                return Ok(SessionOutcome::completed(
                    2,
                    format!("inside={inside} outside={outside}"),
                ));
            }
            Ok(SessionOutcome::completed(2, "completed by test"))
        }
    }

    struct TestBroker {
        broker: Arc<Broker>,
        client: BrokerClient,
        task: JoinHandle<Result<(), BrokerError>>,
        _tmp: TempDir,
    }

    impl TestBroker {
        async fn start() -> Self {
            Self::start_with(|config| config).await
        }

        async fn start_with(customize: impl FnOnce(BrokerConfig) -> BrokerConfig) -> Self {
            let tmp = short_tempdir().expect("short /tmp test dir");
            let runtime = RuntimePaths::new(tmp.path().join("runtime"));
            let layout = StorageLayout::resolve(
                tmp.path().join("data"),
                MissingDataDirPolicy::Fail,
                RetentionConfig::default(),
            )
            .expect("resolve data dir");
            layout.ensure_dirs().expect("ensure data dirs");

            let config = BrokerConfig::new(layout)
                .with_runtime(runtime.clone())
                .with_idle_timeout(None)
                .with_worktree_gc_interval(None)
                .with_ram_check_interval(Duration::from_secs(3600));
            let config = customize(config);
            let broker = Broker::builder(config)
                .runner(Arc::new(FakeRunner))
                .publish_confirmations(crate::agent::confirmations::shared())
                .memory_probe(Arc::new(FixedMemoryProbe::new(0.8)))
                .build()
                .expect("build broker");
            let task = tokio::spawn(Arc::clone(&broker).run());

            let deadline = Instant::now() + Duration::from_secs(5);
            let client = loop {
                match BrokerClient::connect(&runtime).await {
                    Ok(client) => break client,
                    Err(BrokerError::NotRunning) => {
                        assert!(Instant::now() < deadline, "broker did not start");
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(err) => panic!("unexpected connect failure: {err}"),
                }
            };

            Self {
                broker,
                client,
                task,
                _tmp: tmp,
            }
        }

        async fn stop(self) {
            self.broker.shutdown();
            timeout(Duration::from_secs(5), self.task)
                .await
                .expect("broker stop must finish")
                .expect("broker task must join")
                .expect("broker run must succeed");
        }
    }

    fn spawn_task(prompt: &str, cwd: &Path, profile: Option<PolicyProfile>) -> SpawnTask {
        SpawnTask {
            project_id: None,
            work_id: None,
            cwd: cwd.to_path_buf(),
            read_only: None,
            profile,
            scope_paths: Vec::new(),
            prompt: prompt.to_string(),
            images: Vec::new(),
            model: None,
            skills: Vec::new(),
            acceptance: Vec::new(),
            use_worktree: None,
            keep_worktree: None,
            max_steps: None,
            timeout_secs: None,
            max_context_tokens: None,
            branch_name: None,
            tags: workbee_core::Tags::new(),
            batch_id: None,
            caller: None,
            system_prompt_append: None,
            additional_directories: Vec::new(),
            allow_publish_pr: None,
            output_schema: None,
        }
    }

    async fn spawn(
        client: &mut BrokerClient,
        prompt: &str,
        cwd: &Path,
        profile: Option<PolicyProfile>,
    ) -> SpawnSessionResult {
        client
            .spawn_session(SpawnSessionParams {
                task: spawn_task(prompt, cwd, profile),
            })
            .await
            .expect("spawn session")
    }

    async fn spawn_in_batch(
        client: &mut BrokerClient,
        prompt: &str,
        cwd: &Path,
        batch_id: &str,
    ) -> SpawnSessionResult {
        let mut task = spawn_task(prompt, cwd, None);
        task.batch_id = Some(batch_id.to_string());
        client
            .spawn_session(SpawnSessionParams { task })
            .await
            .expect("spawn session")
    }

    async fn next_session_update(client: &mut BrokerClient) -> SessionStatus {
        let frame = timeout(Duration::from_secs(5), client.next_event())
            .await
            .expect("event must arrive")
            .expect("event frame");
        match frame.event {
            Event::SessionUpdate(status) => *status,
            other => panic!("expected session update, got {other:?}"),
        }
    }

    fn init_repo(dir: &Path) {
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "--quiet", "-b", "main"]);
        run(&["config", "user.email", "test@example.invalid"]);
        run(&["config", "user.name", "WorkBee Test"]);
        std::fs::write(dir.join("README.md"), "hello\n").expect("write readme");
        run(&["add", "."]);
        run(&["commit", "--quiet", "-m", "initial"]);
    }

    /// Commits one file in `dir` so the session worktree advances its `HEAD`.
    fn commit_all(dir: &Path) {
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        std::fs::write(dir.join("work.txt"), "work\n").expect("write work");
        run(&["add", "."]);
        run(&["commit", "--quiet", "-m", "session work"]);
    }

    /// Writes `contents` to `name` inside `dir` and commits it.
    fn commit_file(dir: &Path, name: &str, contents: &str) {
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        std::fs::write(dir.join(name), contents).expect("write file");
        run(&["add", name]);
        run(&["commit", "--quiet", "-m", "bee edit"]);
    }

    /// Raw `git diff --numstat <base>` lines of `dir`, parsed independently of the broker.
    fn numstat(dir: &Path, base: &str) -> Vec<(String, u64, u64)> {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["diff", "--numstat", base])
            .output()
            .expect("run git diff");
        assert!(output.status.success(), "git diff --numstat failed");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| {
                let mut fields = line.splitn(3, '\t');
                let added = fields.next().expect("added");
                let removed = fields.next().expect("removed");
                let path = fields.next().expect("path");
                (
                    path.to_string(),
                    added.parse().unwrap_or(0),
                    removed.parse().unwrap_or(0),
                )
            })
            .collect()
    }

    /// Raw `git <args>` stdout of one repository, for ref and worktree invariance checks.
    fn git_text(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(output.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    #[tokio::test]
    async fn status_wait_modes_and_timeout_work_over_ipc() {
        let mut test = TestBroker::start().await;
        let cwd = Path::new("/repo");
        let fast_a = spawn(&mut test.client, "fast", cwd, None).await;
        let fast_b = spawn(&mut test.client, "fast", cwd, None).await;
        let held = spawn(&mut test.client, "hold", cwd, None).await;

        let any = test
            .client
            .get_status(GetStatusParams {
                session_ids: vec![
                    fast_a.session_id.clone(),
                    fast_b.session_id.clone(),
                    held.session_id.clone(),
                ],
                wait: true,
                wait_mode: WaitMode::Any,
                wait_timeout_secs: Some(5),

                ..Default::default()
            })
            .await
            .expect("wait any");
        assert!(
            any.sessions
                .iter()
                .any(|status| status.state == SessionState::Finished),
            "at least one session must settle"
        );
        assert!(
            any.sessions
                .iter()
                .any(|status| status.state == SessionState::Running),
            "the held session must still be running"
        );

        let all = test
            .client
            .get_status(GetStatusParams {
                session_ids: vec![fast_a.session_id, fast_b.session_id],
                wait: true,
                wait_mode: WaitMode::All,
                wait_timeout_secs: Some(5),

                ..Default::default()
            })
            .await
            .expect("wait all");
        assert!(
            all.sessions
                .iter()
                .all(|status| status.state == SessionState::Finished)
        );

        let started = Instant::now();
        let timed_out = test
            .client
            .get_status(GetStatusParams {
                session_ids: vec![held.session_id.clone()],
                wait: true,
                wait_mode: WaitMode::All,
                wait_timeout_secs: Some(1),

                ..Default::default()
            })
            .await
            .expect("wait timeout");
        assert!(started.elapsed() >= Duration::from_millis(700));
        assert_eq!(timed_out.sessions[0].state, SessionState::Running);

        let cancelled = test
            .client
            .cancel_session(CancelSessionParams {
                session_ids: vec![held.session_id.clone()],
                cleanup_worktrees: false,
                batch_ids: Vec::new(),
            })
            .await
            .expect("cancel held session");
        assert!(cancelled.cancellations[0].cancelled);
        assert_eq!(cancelled.cancellations[0].state, SessionState::Finished);

        test.stop().await;
    }

    #[tokio::test]
    async fn cancelling_by_batch_stops_every_live_session_in_it() {
        let mut test = TestBroker::start().await;
        let cwd = Path::new("/repo");
        let first = spawn_in_batch(&mut test.client, "hold", cwd, "batch_test").await;
        let second = spawn_in_batch(&mut test.client, "hold", cwd, "batch_test").await;
        let other = spawn(&mut test.client, "hold", cwd, None).await;
        assert_eq!(first.batch_id.as_deref(), Some("batch_test"));

        let cancelled = test
            .client
            .cancel_session(CancelSessionParams {
                session_ids: Vec::new(),
                batch_ids: vec!["batch_test".to_string()],
                cleanup_worktrees: false,
            })
            .await
            .expect("cancel batch");
        let ids: Vec<&str> = cancelled
            .cancellations
            .iter()
            .map(|outcome| outcome.session_id.as_str())
            .collect();
        assert!(ids.contains(&first.session_id.as_str()));
        assert!(ids.contains(&second.session_id.as_str()));
        assert!(!ids.contains(&other.session_id.as_str()));
        assert!(
            cancelled
                .cancellations
                .iter()
                .all(|outcome| outcome.cancelled)
        );

        let live = test
            .client
            .list_sessions(ListSessionsParams {
                include_finished: false,
            })
            .await
            .expect("list sessions")
            .sessions;
        assert_eq!(live.len(), 1, "only the other batch stays live");
        assert_eq!(live[0].session_id, other.session_id);

        test.client
            .cancel_session(CancelSessionParams {
                session_ids: vec![other.session_id],
                batch_ids: Vec::new(),
                cleanup_worktrees: false,
            })
            .await
            .expect("cancel the remaining session");
        test.stop().await;
    }

    #[tokio::test]
    async fn a_waiting_status_request_does_not_block_cancel_on_the_same_connection() {
        let mut test = TestBroker::start().await;
        let held = spawn(&mut test.client, "hold", Path::new("/repo"), None).await;

        {
            // One connection now has a request that stays pending until the held session settles.
            let waiting = test.client.get_status(GetStatusParams {
                session_ids: vec![held.session_id.clone()],
                wait: true,
                wait_mode: WaitMode::All,
                wait_timeout_secs: Some(30),

                ..Default::default()
            });
            tokio::pin!(waiting);
            assert!(
                timeout(Duration::from_millis(100), &mut waiting)
                    .await
                    .is_err(),
                "the held session cannot settle before the cancel"
            );

            // The cancel must be served on the same socket while the status request waits.
            let cancelled = timeout(
                Duration::from_secs(5),
                test.client.cancel_session(CancelSessionParams {
                    session_ids: vec![held.session_id.clone()],
                    cleanup_worktrees: false,
                    batch_ids: Vec::new(),
                }),
            )
            .await
            .expect("cancel must not queue behind get_status")
            .expect("cancel held session");
            assert!(cancelled.cancellations[0].cancelled);

            let settled = timeout(Duration::from_secs(5), waiting)
                .await
                .expect("the waiting status must settle once the session is cancelled")
                .expect("status");
            assert_eq!(settled.sessions[0].state, SessionState::Finished);
        }

        test.stop().await;
    }

    #[tokio::test]
    async fn subscribe_events_streams_running_and_finished_updates() {
        let mut test = TestBroker::start().await;
        test.client
            .subscribe_events(SubscribeEventsParams {
                session_ids: Vec::new(),
                include_sandbox_actions: false,
            })
            .await
            .expect("subscribe");

        let session = spawn(&mut test.client, "fast", Path::new("/repo"), None).await;

        let running = next_session_update(&mut test.client).await;
        assert_eq!(running.session_id, session.session_id);
        assert_eq!(running.state, SessionState::Running);

        let finished = next_session_update(&mut test.client).await;
        assert_eq!(finished.session_id, session.session_id);
        assert_eq!(finished.state, SessionState::Finished);
        assert_eq!(finished.stop_reason, Some(StopReason::Completed));

        test.stop().await;
    }

    #[tokio::test]
    async fn sandbox_action_events_reach_only_opted_in_subscribers() {
        use crate::protocol::{
            AgentProgress, BrokerSandboxAction, SandboxActionEvent, SandboxActionKind,
            SandboxActionPhase,
        };

        fn sandbox_frame(session_id: &str) -> EventFrame {
            EventFrame::new(Event::SandboxAction(Box::new(BrokerSandboxAction {
                session_id: session_id.to_string(),
                run_id: "run_test".to_string(),
                parent_call_id: "call_1".to_string(),
                workspace_root: PathBuf::from("/workspace"),
                action: SandboxActionEvent {
                    action_id: "sandbox-1-0".to_string(),
                    step: 1,
                    tool_name: "editFile".to_string(),
                    kind: SandboxActionKind::Edit,
                    phase: SandboxActionPhase::Finished,
                    success: true,
                    title: "Edit src/lib.rs".to_string(),
                    paths: vec![PathBuf::from("/workspace/src/lib.rs")],
                    lines: vec![1],
                    old_text: Some("old".to_string()),
                    new_text: Some("new".to_string()),
                    output_preview: None,
                    error: None,
                    url: None,
                    command: None,
                    exit_code: None,
                    timed_out: None,
                    truncated: false,
                    summary: false,
                },
            })))
        }

        fn progress_frame(session_id: &str) -> EventFrame {
            EventFrame::new(Event::AgentProgress(Box::new(AgentProgress {
                session_id: session_id.to_string(),
                run_id: "run_test".to_string(),
                step: 1,
                phase: "llm_request".to_string(),
                message: "calling the model".to_string(),
                stop_reason: None,
            })))
        }

        let test = TestBroker::start().await;
        test.client
            .subscribe_events(SubscribeEventsParams {
                session_ids: Vec::new(),
                include_sandbox_actions: false,
            })
            .await
            .expect("subscribe");

        let _ = test.broker.events().send(sandbox_frame("sess_x"));
        let _ = test.broker.events().send(progress_frame("sess_x"));
        let frame = test.client.next_event().await.expect("event");
        assert!(
            matches!(frame.event, Event::AgentProgress(_)),
            "a subscriber without the opt-in must not receive sandbox actions: {frame:?}"
        );

        test.client
            .subscribe_events(SubscribeEventsParams {
                session_ids: Vec::new(),
                include_sandbox_actions: true,
            })
            .await
            .expect("subscribe with opt-in");
        let _ = test.broker.events().send(sandbox_frame("sess_x"));
        let frame = test.client.next_event().await.expect("event");
        assert!(
            matches!(frame.event, Event::SandboxAction(_)),
            "an opted-in subscriber must receive sandbox actions: {frame:?}"
        );

        // Filtering never tears the connection down.
        test.client
            .broker_info()
            .await
            .expect("connection stays healthy");
        test.stop().await;
    }

    #[tokio::test]
    async fn cancel_with_cleanup_removes_editor_worktree() {
        let repo_tmp = short_tempdir().expect("short /tmp test dir");
        let repo = repo_tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);

        let mut test = TestBroker::start().await;
        test.client
            .subscribe_events(SubscribeEventsParams {
                session_ids: Vec::new(),
                include_sandbox_actions: false,
            })
            .await
            .expect("subscribe");

        let mut task = spawn_task("hold", &repo, Some(PolicyProfile::Editor));
        task.use_worktree = Some(true);
        task.keep_worktree = Some(true);
        let session = test
            .client
            .spawn_session(SpawnSessionParams { task })
            .await
            .expect("spawn editor session");
        let worktree_path = session.worktree_path.clone().expect("worktree path");
        assert!(
            worktree_path.is_dir(),
            "worktree must be retained until cancel"
        );

        let running = next_session_update(&mut test.client).await;
        assert_eq!(running.session_id, session.session_id);
        assert_eq!(running.state, SessionState::Running);

        let result = test
            .client
            .cancel_session(CancelSessionParams {
                session_ids: vec![session.session_id.clone()],
                cleanup_worktrees: true,
                batch_ids: Vec::new(),
            })
            .await
            .expect("cancel with cleanup");
        assert!(result.cancellations[0].cancelled);
        assert_eq!(result.cancellations[0].worktree_removed, Some(true));
        assert!(!worktree_path.exists(), "worktree must be removed");

        let status = test
            .client
            .get_status(GetStatusParams {
                session_ids: vec![session.session_id],
                wait: false,
                wait_mode: WaitMode::All,
                wait_timeout_secs: None,

                ..Default::default()
            })
            .await
            .expect("status after cancel");
        assert_eq!(status.sessions[0].stop_reason, Some(StopReason::Cancelled));

        test.stop().await;
    }

    #[tokio::test]
    async fn editor_session_status_flags_lockfile_changes_for_reinstall() {
        let repo_tmp = short_tempdir().expect("short /tmp test dir");
        let repo = repo_tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        std::fs::write(repo.join("package-lock.json"), "{\"lockfileVersion\": 3}\n")
            .expect("write lockfile");
        init_repo(&repo);

        let test = TestBroker::start().await;
        let mut task = spawn_task("tamper-lockfile", &repo, Some(PolicyProfile::Editor));
        task.use_worktree = Some(true);
        let session = test
            .client
            .spawn_session(SpawnSessionParams { task })
            .await
            .expect("spawn editor session");
        let worktree = session.worktree_path.clone().expect("worktree path");
        let settled = test
            .client
            .get_status(GetStatusParams {
                session_ids: vec![session.session_id],
                wait: true,
                wait_mode: WaitMode::All,
                wait_timeout_secs: Some(5),

                ..Default::default()
            })
            .await
            .expect("status")
            .sessions
            .remove(0);

        assert_eq!(settled.state, SessionState::Finished);
        assert!(
            settled.dependency_notes.iter().any(
                |note| note.contains("need reinstalling") && note.contains("package-lock.json")
            ),
            "lockfile edits must be flagged in the session status: {:?}",
            settled.dependency_notes
        );
        assert!(
            !worktree.exists(),
            "the notes must be captured before the worktree is removed"
        );
        assert!(
            !crate::worktree::dep_prewarm_marker(&worktree).exists(),
            "the sidecar goes with the worktree"
        );

        // An untouched worktree reports no dependency notes.
        let mut task = spawn_task("fast", &repo, Some(PolicyProfile::Editor));
        task.use_worktree = Some(true);
        let session = test
            .client
            .spawn_session(SpawnSessionParams { task })
            .await
            .expect("spawn editor session");
        let settled = test
            .client
            .get_status(GetStatusParams {
                session_ids: vec![session.session_id],
                wait: true,
                wait_mode: WaitMode::All,
                wait_timeout_secs: Some(5),

                ..Default::default()
            })
            .await
            .expect("status")
            .sessions
            .remove(0);
        assert!(
            settled.dependency_notes.is_empty(),
            "unchanged lockfiles must stay quiet: {:?}",
            settled.dependency_notes
        );

        test.stop().await;
    }

    #[tokio::test]
    async fn in_place_editor_in_a_repo_subdirectory_can_write_its_default_scope() {
        let root = short_tempdir().expect("short /tmp test dir");
        let repo = root.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);
        let linked = root.path().join("linked");
        let status = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "worktree",
                "add",
                "--quiet",
                "-b",
                "feat/subdir",
                linked.to_str().expect("utf8"),
            ])
            .status()
            .expect("run git");
        assert!(status.success(), "git worktree add failed");
        let sub = linked.join("packages/web");
        std::fs::create_dir_all(&sub).expect("mkdir sub");

        let test = TestBroker::start().await;
        let mut task = spawn_task("probe-scope", &sub, Some(PolicyProfile::Editor));
        task.use_worktree = Some(false);
        let session = test
            .client
            .spawn_session(SpawnSessionParams { task })
            .await
            .expect("spawn in-place subdirectory session");
        let settled = test
            .client
            .get_status(GetStatusParams {
                session_ids: vec![session.session_id],
                wait: true,
                wait_mode: WaitMode::All,
                wait_timeout_secs: Some(5),

                ..Default::default()
            })
            .await
            .expect("status")
            .sessions
            .remove(0);
        assert_eq!(
            settled.summary.as_deref(),
            Some("inside=true outside=false"),
            "writes inside the cwd scope are allowed and writes outside it are denied"
        );
        test.stop().await;
    }

    #[tokio::test]
    async fn reused_linked_worktree_runs_in_place_and_survives_cleanup() {
        let root = short_tempdir().expect("short /tmp test dir");
        let repo = root.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);
        let linked = root.path().join("linked");
        let status = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "worktree",
                "add",
                "--quiet",
                "-b",
                "feat/external",
                linked.to_str().expect("utf8"),
            ])
            .status()
            .expect("run git");
        assert!(status.success(), "git worktree add failed");

        let test = TestBroker::start().await;
        let mut task = spawn_task("fast", &linked, Some(PolicyProfile::Editor));
        task.use_worktree = Some(false);
        let session = test
            .client
            .spawn_session(SpawnSessionParams { task })
            .await
            .expect("spawn a reused linked worktree");
        assert_eq!(
            session.worktree_path, None,
            "no second worktree may be nested inside the reused one"
        );
        assert_eq!(session.branch_name.as_deref(), Some("feat/external"));

        let mut sessions = test
            .client
            .get_status(GetStatusParams {
                session_ids: vec![session.session_id.clone()],
                wait: true,
                wait_mode: WaitMode::All,
                wait_timeout_secs: Some(5),

                ..Default::default()
            })
            .await
            .expect("status")
            .sessions;
        let settled = sessions.remove(0);
        assert_eq!(settled.worktree_path, None);
        assert_eq!(settled.branch_name.as_deref(), Some("feat/external"));
        assert_eq!(
            settled.base_commit,
            head_sha(&linked).expect("linked head"),
            "the reused worktree's HEAD is the session base"
        );
        assert!(
            linked.is_dir(),
            "the external worktree must never be removed with the session"
        );

        // The primary checkout is never accepted for an in-place editor session.
        let mut main_task = spawn_task("fast", &repo, Some(PolicyProfile::Editor));
        main_task.use_worktree = Some(false);
        let err = test
            .client
            .spawn_session(SpawnSessionParams { task: main_task })
            .await
            .expect_err("the main checkout must be refused");
        assert!(err.to_string().contains("external linked"), "{err}");

        test.stop().await;
    }

    #[test]
    fn builder_without_confirmation_registry_fails_to_build() {
        let tmp = short_tempdir().expect("short /tmp test dir");
        let runtime = RuntimePaths::new(tmp.path().join("runtime"));
        let layout = StorageLayout::resolve(
            tmp.path().join("data"),
            MissingDataDirPolicy::Fail,
            RetentionConfig::default(),
        )
        .expect("resolve data dir");
        let config = BrokerConfig::new(layout).with_runtime(runtime);
        let err = Broker::builder(config)
            .runner(Arc::new(FakeRunner))
            .build()
            .expect_err("a broker without a confirmation registry must not build");
        assert!(matches!(err, BrokerError::RunnerUnavailable), "{err:?}");
    }

    #[tokio::test]
    async fn broker_routes_confirmation_answers_to_the_shared_registry() {
        // The composition root injects one registry into both the broker and the runner; an
        // answer routed by the broker must reach the waiter holding the same instance.
        let registry = crate::agent::confirmations::shared();
        let mut receiver = registry.ask("sess-route", "conf-route");
        assert!(registry.respond("conf-route", true));
        let answer = tokio::time::timeout(Duration::from_secs(2), receiver.receiver())
            .await
            .expect("answer arrives")
            .expect("ask not dropped");
        assert!(answer);
        // A fresh registry must not see the answer: sharing is by construction, not global.
        let other = crate::agent::confirmations::shared();
        let mut other_receiver = other.ask("sess-route", "conf-route");
        registry.respond("conf-route", true);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), other_receiver.receiver())
                .await
                .is_err(),
            "an unshared registry must not receive the answer"
        );
    }

    #[tokio::test]
    async fn publish_confirmation_mark_is_stripped_for_mcp_callers() {
        let tmp = short_tempdir().expect("short /tmp test dir");
        let test = TestBroker::start().await;
        let mut task = spawn_task(
            "report-confirm-tag",
            tmp.path(),
            Some(PolicyProfile::Editor),
        );
        task.tags = workbee_core::Tags::from([(
            crate::agent::confirmations::CONFIRM_PUBLISH_PR_TAG.to_string(),
            "1".to_string(),
        )]);
        task.caller = Some(crate::protocol::CallerInfo {
            kind: crate::protocol::CallerKind::Mcp,
            client_name: Some("test".to_string()),
            client_version: None,
            pid: 1,
            parent_pid: None,
            parent_name: None,
            label: None,
        });
        let spawned = test
            .client
            .spawn_session(SpawnSessionParams { task })
            .await
            .expect("spawn MCP bee");
        let waited = test
            .client
            .get_status(GetStatusParams {
                session_ids: vec![spawned.session_id.clone()],
                wait: true,
                wait_timeout_secs: Some(10),
                ..Default::default()
            })
            .await
            .expect("wait session");
        assert_eq!(waited.sessions.len(), 1);
        assert_eq!(waited.sessions[0].summary.as_deref(), Some("unmarked"));
        test.stop().await;
    }

    #[tokio::test]
    async fn spawn_rejects_invalid_tags_before_admission() {
        let tmp = short_tempdir().expect("short /tmp test dir");
        let test = TestBroker::start().await;
        let mut task = spawn_task("fast", tmp.path(), None);
        task.tags = workbee_core::Tags::from([("bad key".to_string(), "x".to_string())]);
        let err = test
            .client
            .spawn_session(SpawnSessionParams { task })
            .await
            .expect_err("invalid tags must be refused at admission");
        assert!(err.to_string().contains("bad key"), "{err}");
        test.stop().await;
    }

    #[tokio::test]
    async fn editor_worktree_reports_base_and_only_a_moved_completed_commit() {
        let repo_tmp = short_tempdir().expect("short /tmp test dir");
        let repo = repo_tmp.path().join("repo");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        init_repo(&repo);

        let mut test = TestBroker::start().await;

        let mut unchanged = spawn_task("fast", &repo, Some(PolicyProfile::Editor));
        unchanged.use_worktree = Some(true);
        unchanged.keep_worktree = Some(true);
        unchanged.work_id = Some("W-base".to_string());
        unchanged.tags = workbee_core::Tags::from([
            ("pr".to_string(), "7".to_string()),
            ("workId".to_string(), "W-from-tag".to_string()),
        ]);
        let unchanged_session = test
            .client
            .spawn_session(SpawnSessionParams { task: unchanged })
            .await
            .expect("spawn untouched editor session");

        let mut committed = spawn_task("commit", &repo, Some(PolicyProfile::Editor));
        committed.use_worktree = Some(true);
        committed.keep_worktree = Some(true);
        let committed_session = test
            .client
            .spawn_session(SpawnSessionParams { task: committed })
            .await
            .expect("spawn committing editor session");

        let ids = vec![
            unchanged_session.session_id.clone(),
            committed_session.session_id.clone(),
        ];
        let status = test
            .client
            .get_status(GetStatusParams {
                session_ids: ids.clone(),
                wait: true,
                wait_mode: WaitMode::All,
                wait_timeout_secs: Some(5),

                ..Default::default()
            })
            .await
            .expect("status");
        let by_id: std::collections::BTreeMap<_, _> = status
            .sessions
            .iter()
            .map(|session| (session.session_id.clone(), session))
            .collect();

        let untouched = by_id.get(&ids[0]).expect("untouched session");
        let untouched_path = unchanged_session.worktree_path.clone().expect("worktree");
        assert_eq!(
            untouched.worktree_path, None,
            "a kept worktree the session never changed is not reported"
        );
        assert!(!untouched_path.exists(), "and it is removed at once");
        assert!(!workbee_core::worktree_keep_marker(&untouched_path).exists());
        let base = untouched.base_commit.clone().expect("base commit");
        assert_eq!(base.len(), 40, "base commit is a full SHA: {base}");
        assert_eq!(untouched.completed_commit, None, "HEAD never moved");
        assert_eq!(untouched.work_id.as_deref(), Some("W-base"));
        assert_eq!(untouched.tags.get("pr").map(String::as_str), Some("7"));
        assert_eq!(
            untouched.tags.get("workId").map(String::as_str),
            Some("W-from-tag"),
            "tags are echoed verbatim, never rewritten"
        );
        assert!(untouched.telemetry_summary.is_some());

        let finished = by_id.get(&ids[1]).expect("committed session");
        let kept_path = finished.worktree_path.clone().expect("kept worktree");
        assert!(kept_path.is_dir(), "a worktree with session work is kept");
        assert!(workbee_core::worktree_keep_marker(&kept_path).is_file());
        assert_ne!(finished.base_commit, finished.completed_commit);
        let completed = finished.completed_commit.clone().expect("completed commit");
        assert_eq!(completed.len(), 40, "completed commit is a full SHA");
        assert_eq!(
            completed,
            head_sha(finished.worktree_path.as_deref().expect("worktree"))
                .expect("worktree head")
                .expect("head")
        );

        // A scout session never gets a worktree, so neither commit field is ever set.
        let scout = spawn(&mut test.client, "fast", Path::new("/repo"), None).await;
        let scout_status = test
            .client
            .get_status(GetStatusParams {
                session_ids: vec![scout.session_id],
                wait: true,
                wait_mode: WaitMode::All,
                wait_timeout_secs: Some(5),

                ..Default::default()
            })
            .await
            .expect("scout status");
        assert_eq!(scout_status.sessions[0].base_commit, None);
        assert_eq!(scout_status.sessions[0].completed_commit, None);
        assert!(scout_status.sessions[0].tags.is_empty());
        assert_eq!(scout_status.sessions[0].project_id, None);

        test.stop().await;
    }

    #[tokio::test]
    async fn staged_images_are_accepted_only_from_acp_callers() {
        let test = TestBroker::start().await;
        let data_dir = test.broker.config().layout.data_dir().to_path_buf();
        let reference = crate::attachments::store_inline_image(&data_dir, "image/png", b"img")
            .expect("stage image");
        let caller = |kind| crate::protocol::CallerInfo {
            kind,
            client_name: Some("test".to_string()),
            client_version: None,
            pid: 1,
            parent_pid: None,
            parent_name: None,
            label: None,
        };

        let mut mcp = spawn_task("report-images", Path::new("/"), None);
        mcp.caller = Some(caller(crate::protocol::CallerKind::Mcp));
        mcp.images = vec![reference.clone()];
        let spawned = test
            .client
            .spawn_session(SpawnSessionParams { task: mcp })
            .await
            .expect("spawn MCP bee");
        let status = test
            .client
            .get_status(GetStatusParams {
                session_ids: vec![spawned.session_id],
                wait: true,
                wait_timeout_secs: Some(10),
                ..Default::default()
            })
            .await
            .expect("MCP status");
        assert_eq!(status.sessions[0].summary.as_deref(), Some("images=0"));

        let mut acp = spawn_task("report-images", Path::new("/"), None);
        acp.caller = Some(caller(crate::protocol::CallerKind::Acp));
        acp.images = vec![reference];
        let spawned = test
            .client
            .spawn_session(SpawnSessionParams { task: acp })
            .await
            .expect("spawn ACP bee");
        let status = test
            .client
            .get_status(GetStatusParams {
                session_ids: vec![spawned.session_id],
                wait: true,
                wait_timeout_secs: Some(10),
                ..Default::default()
            })
            .await
            .expect("ACP status");
        assert_eq!(status.sessions[0].summary.as_deref(), Some("images=1"));
        test.stop().await;
    }

    #[tokio::test]
    async fn broker_info_is_read_only_and_repeatable() {
        let test = TestBroker::start().await;
        let before: Value =
            serde_json::to_value(test.client.broker_info().await.expect("broker info #1"))
                .expect("json #1");
        let after: Value =
            serde_json::to_value(test.client.broker_info().await.expect("broker info #2"))
                .expect("json #2");
        assert_eq!(before, after, "broker_info must not mutate state");

        let info: BrokerInfoResult = serde_json::from_value(before).expect("decode broker info");
        assert_eq!(info.protocol_version, PROTOCOL_VERSION);
        assert_eq!(info.active_sessions, 0);
        assert_eq!(info.retained_sessions, 0);
        assert_eq!(
            info.cache.capacity_bytes,
            crate::BROKER_READ_CACHE_MAX_BYTES
        );

        test.stop().await;
    }

    #[tokio::test]
    async fn list_sessions_shows_callers_and_shutdown_needs_force_while_bees_run() {
        let harness = TestBroker::start().await;
        let repo = short_tempdir().expect("repo");
        let mut task = spawn_task("hold\nsecond line", repo.path(), None);
        task.work_id = Some("W-1".to_string());
        task.caller = Some(crate::protocol::CallerInfo {
            kind: crate::protocol::CallerKind::Mcp,
            client_name: Some("claude-code".to_string()),
            client_version: Some("2.0".to_string()),
            pid: 4242,
            parent_pid: Some(1),
            parent_name: Some("claude".to_string()),
            label: None,
        });
        let spawned = harness
            .client
            .spawn_session(SpawnSessionParams { task })
            .await
            .expect("spawn");

        let listed = harness
            .client
            .list_sessions(ListSessionsParams::default())
            .await
            .expect("list");
        assert_eq!(listed.sessions.len(), 1);
        let bee = &listed.sessions[0];
        assert_eq!(bee.session_id, spawned.session_id);
        assert_eq!(bee.work_id.as_deref(), Some("W-1"));
        assert_eq!(bee.prompt_preview.as_deref(), Some("hold"));
        assert_eq!(
            bee.caller.as_ref().map(|caller| caller.display_name()),
            Some("claude-code".to_string())
        );
        assert_eq!(bee.repo_root.as_deref(), Some(repo.path()));

        let refused = harness
            .client
            .shutdown(ShutdownParams { force: false })
            .await
            .expect_err("active sessions block a plain shutdown");
        assert!(
            refused.to_string().contains(error_code::SESSIONS_ACTIVE),
            "{refused}"
        );

        let stopped = harness
            .client
            .shutdown(ShutdownParams { force: true })
            .await
            .expect("forced shutdown");
        assert_eq!(stopped.cancelled, vec![spawned.session_id.clone()]);
        timeout(Duration::from_secs(5), harness.task)
            .await
            .expect("daemon stops after shutdown")
            .expect("join")
            .expect("run");
    }

    #[tokio::test]
    async fn the_daily_token_budget_is_seeded_from_telemetry_and_refuses_new_bees() {
        let harness = TestBroker::start_with(|mut config| {
            config.limits.daily_token_budget = Some(100);
            let today = Utc::now().to_rfc3339();
            let yesterday = (Utc::now() - chrono::Duration::days(1)).to_rfc3339();
            let current = [
                serde_json::json!({"endedAt": today, "tokens": {"input": 30, "output": 10}}),
                serde_json::json!({"endedAt": yesterday, "tokens": {"input": 9000, "output": 9000}}),
            ];
            // Today's earlier records already rotated into the backup still count.
            let rotated = [serde_json::json!({"endedAt": today, "tokens": {"input": 40, "output": 30}})];
            let lines = |records: &[serde_json::Value]| {
                records.iter().map(|line| format!("{line}\n")).collect::<String>()
            };
            std::fs::write(config.layout.telemetry_path(), lines(&current)).expect("seed telemetry");
            std::fs::write(config.layout.telemetry_backup_path(1), lines(&rotated))
                .expect("seed rotated telemetry");
            config
        })
        .await;
        let info = harness.client.broker_info().await.expect("info");
        assert_eq!(info.daily_tokens.used, 110);
        assert_eq!(info.daily_tokens.budget, Some(100));

        let repo = short_tempdir().expect("repo");
        let err = harness
            .client
            .spawn_session(SpawnSessionParams {
                task: spawn_task("work", repo.path(), None),
            })
            .await
            .expect_err("budget spent");
        assert!(
            err.to_string().contains(error_code::BUDGET_EXHAUSTED),
            "{err}"
        );
        harness.stop().await;
    }

    #[test]
    fn running_bees_are_charged_todays_average_before_another_is_admitted() {
        let usage = CostLedger::new(CostCaps::default(), Some(1_000));
        // Nothing finished yet: no estimate, so the first wave is admitted on the total alone.
        assert_eq!(usage.admit(1_000, 20), Admission::Admit);

        usage.settle("sess_1", 100, 0.0);
        usage.settle("sess_2", 300, 0.0);
        // used 400, average 200: 2 running + this one reserve 600 -> exactly 1_000 fits.
        assert_eq!(usage.admit(1_000, 2), Admission::Admit);
        // A third running bee would push the estimate past the budget.
        assert_eq!(
            usage.admit(1_000, 3),
            Admission::Refuse {
                used: 400,
                reserved: 800
            }
        );
        usage.settle("sess_3", 600, 0.0);
        assert_eq!(
            usage.admit(1_000, 0),
            Admission::Refuse {
                used: 1_000,
                reserved: 333
            }
        );
    }

    #[tokio::test]
    async fn non_git_editor_runs_in_place_by_default_and_respects_permission_toggle() {
        let dir = short_tempdir().expect("plain dir");

        let harness = TestBroker::start().await;
        let mut task = spawn_task("edit plain dir", dir.path(), Some(PolicyProfile::Editor));
        task.use_worktree = Some(true);
        let spawned = harness
            .client
            .spawn_session(SpawnSessionParams { task })
            .await
            .expect("non-git editor succeeds in place by default");
        assert!(spawned.worktree_path.is_none());
        assert!(spawned.branch_name.is_none());
        harness.stop().await;

        let strict = TestBroker::start_with(|mut config| {
            config.permissions.allow_non_git_editor = false;
            config
        })
        .await;
        let err = strict
            .client
            .spawn_session(SpawnSessionParams {
                task: spawn_task("edit plain dir", dir.path(), Some(PolicyProfile::Editor)),
            })
            .await
            .expect_err("non-git editor refused when disabled");
        assert!(
            err.to_string().contains("allow_non_git_editor"),
            "unexpected error: {err}"
        );
        strict.stop().await;
    }

    /// Spawns one session in `batch` and returns its admission receipt.
    async fn spawn_batch_bee(
        client: &mut BrokerClient,
        batch: &str,
        prompt: &str,
        cwd: &Path,
        keep_worktree: bool,
    ) -> SpawnSessionResult {
        let mut task = spawn_task(prompt, cwd, Some(PolicyProfile::Editor));
        task.batch_id = Some(batch.to_string());
        task.keep_worktree = Some(keep_worktree);
        client
            .spawn_session(SpawnSessionParams { task })
            .await
            .expect("spawn batch bee")
    }

    #[tokio::test]
    async fn batch_status_answers_compact_fan_in_with_deterministic_diffs() {
        let mut test = TestBroker::start().await;
        let repo = short_tempdir().expect("repo");
        init_repo(repo.path());
        let batch = "batch_fan_in";
        let first = spawn_batch_bee(
            &mut test.client,
            batch,
            "preset-and-edit",
            repo.path(),
            true,
        )
        .await;
        let second =
            spawn_batch_bee(&mut test.client, batch, "long-summary", repo.path(), false).await;

        let status = test
            .client
            .get_status(GetStatusParams {
                session_ids: Vec::new(),
                batch_id: Some(batch.to_string()),
                wait: true,
                wait_mode: WaitMode::All,
                wait_timeout_secs: Some(10),
                ..Default::default()
            })
            .await
            .expect("batch status");

        assert_eq!(
            status.detail,
            DetailLevel::Compact,
            "a batch query is compact by default"
        );
        assert_eq!(status.sessions.len(), 2);
        assert!(
            status.merge_conflicts.is_some(),
            "git on this host is new enough"
        );

        let edited = status
            .sessions
            .iter()
            .find(|session| session.session_id == first.session_id)
            .expect("edited bee");
        assert_eq!(edited.stop_reason, Some(StopReason::Completed));
        assert_eq!(
            edited.preset_runs,
            vec![
                protocol::PresetRun {
                    preset: "cargo check".to_string(),
                    exit_code: 0
                },
                protocol::PresetRun {
                    preset: "cargo test".to_string(),
                    exit_code: 101
                },
            ]
        );
        // The broker's diff is exactly what git reports in the kept worktree.
        let worktree = edited.worktree_path.as_deref().expect("kept worktree");
        let base = edited.base_commit.as_deref().expect("base commit");
        let expected: Vec<(String, u64, u64)> = numstat(worktree, base);
        let reported: Vec<(String, u64, u64)> = edited
            .changed_files
            .iter()
            .map(|file| (file.path.clone(), file.added, file.removed))
            .collect();
        assert_eq!(reported, expected);
        assert_eq!(expected, vec![("bee.txt".to_string(), 3, 0)]);

        // Compact keeps deterministic fields and drops prose.
        for session in &status.sessions {
            assert!(session.prompt_preview.is_none());
            assert!(session.telemetry_summary.is_none());
            assert!(session.caller.is_none());
            assert!(session.dependency_notes.is_empty());
            let summary = session.summary.as_deref().expect("summary kept");
            assert!(!summary.contains('\n'), "{summary}");
            assert!(summary.chars().count() <= 161, "{summary}");
        }
        let long = status
            .sessions
            .iter()
            .find(|session| session.session_id == second.session_id)
            .expect("long-summary bee");
        assert!(
            long.summary
                .as_deref()
                .is_some_and(|summary| summary.ends_with('…'))
        );
        test.stop().await;
    }

    #[tokio::test]
    async fn session_ids_keep_the_full_detail_and_batch_queries_never_mix_selectors() {
        let mut test = TestBroker::start().await;
        let repo = short_tempdir().expect("repo");
        init_repo(repo.path());
        let spawned = spawn_batch_bee(
            &mut test.client,
            "batch_selector",
            "fast",
            repo.path(),
            false,
        )
        .await;

        let full = test
            .client
            .get_status(GetStatusParams {
                session_ids: vec![spawned.session_id.clone()],
                ..Default::default()
            })
            .await
            .expect("session query");
        assert_eq!(full.detail, DetailLevel::Full, "legacy queries stay full");
        assert_eq!(full.sessions.len(), 1);

        let err = test
            .client
            .get_status(GetStatusParams {
                session_ids: vec![spawned.session_id.clone()],
                batch_id: Some("batch_selector".to_string()),
                ..Default::default()
            })
            .await
            .expect_err("both selectors");
        assert!(err.to_string().contains("not both"), "{err}");

        let unknown = test
            .client
            .get_status(GetStatusParams {
                session_ids: Vec::new(),
                batch_id: Some("batch_unknown".to_string()),
                ..Default::default()
            })
            .await
            .expect("unknown batch is an empty report");
        assert!(unknown.sessions.is_empty());
        test.stop().await;
    }

    #[tokio::test]
    async fn merge_conflicts_are_dry_run_without_touching_refs_or_worktrees() {
        let mut test = TestBroker::start().await;
        let repo = short_tempdir().expect("repo");
        init_repo(repo.path());

        let conflicting = "batch_conflicting";
        spawn_batch_bee(
            &mut test.client,
            conflicting,
            "conflict-left",
            repo.path(),
            false,
        )
        .await;
        spawn_batch_bee(
            &mut test.client,
            conflicting,
            "conflict-right",
            repo.path(),
            false,
        )
        .await;

        let clean = "batch_distinct";
        spawn_batch_bee(&mut test.client, clean, "distinct-a", repo.path(), false).await;
        spawn_batch_bee(&mut test.client, clean, "distinct-b", repo.path(), false).await;

        // Both batches are finished before the dry runs, so any later ref change would be ours.
        let wait_all = |batch: &str| GetStatusParams {
            session_ids: Vec::new(),
            batch_id: Some(batch.to_string()),
            wait: true,
            wait_mode: WaitMode::All,
            wait_timeout_secs: Some(10),
            ..Default::default()
        };
        test.client
            .get_status(wait_all(conflicting))
            .await
            .expect("wait conflicting");
        test.client
            .get_status(wait_all(clean))
            .await
            .expect("wait clean");

        let refs_before = git_text(repo.path(), &["for-each-ref"]);
        let head_before = git_text(repo.path(), &["rev-parse", "HEAD"]);
        let worktrees_before = git_text(repo.path(), &["worktree", "list", "--porcelain"]);

        let conflicts = test
            .client
            .get_status(wait_all(conflicting))
            .await
            .expect("conflicting status");
        let pairs = conflicts.merge_conflicts.expect("merge dry run available");
        assert_eq!(pairs.len(), 1, "{pairs:?}");
        assert_eq!(pairs[0].sessions.len(), 2);
        assert_eq!(pairs[0].files, vec!["README.md".to_string()]);

        let distinct = test
            .client
            .get_status(wait_all(clean))
            .await
            .expect("distinct status");
        assert_eq!(
            distinct.merge_conflicts,
            Some(Vec::new()),
            "different files never conflict"
        );

        assert_eq!(
            git_text(repo.path(), &["for-each-ref"]),
            refs_before,
            "no ref written"
        );
        assert_eq!(git_text(repo.path(), &["rev-parse", "HEAD"]), head_before);
        assert_eq!(
            git_text(repo.path(), &["worktree", "list", "--porcelain"]),
            worktrees_before,
            "no worktree touched"
        );
        test.stop().await;
    }

    #[tokio::test]
    async fn loop_breaker_stop_detail_reaches_the_status() {
        let mut test = TestBroker::start().await;
        let batch = "batch_breaker";
        let spawned =
            spawn_batch_bee(&mut test.client, batch, "fast", Path::new("/repo"), false).await;

        // The runner's real loop breaker fills `stopDetail`; the broker only carries it over.
        let record = {
            let mut sessions = test.broker.sessions();
            let entry = sessions.get_mut(&spawned.session_id).expect("session");
            entry.record.finish(SessionOutcome {
                stop_reason: StopReason::LoopBreaker,
                steps: 2,
                summary: Some("repeated tool error".to_string()),
                telemetry_summary: None,
                pr_url: None,
                structured_output: None,
                structured_output_error: None,
                stop_detail: Some(protocol::StopDetail {
                    cause: "loop_breaker".to_string(),
                    reason: "3 consecutive identical tool errors".to_string(),
                    failure_summary: Some("cargo test failed".to_string()),
                }),
            });
            entry.record.status()
        };
        assert_eq!(record.stop_reason, Some(StopReason::LoopBreaker));
        let detail = record.stop_detail.expect("stop detail");
        assert_eq!(detail.cause, "loop_breaker");
        assert_eq!(detail.failure_summary.as_deref(), Some("cargo test failed"));
        test.stop().await;
    }

    #[tokio::test]
    async fn reused_external_linked_worktree_prewarms_dependency_trees_without_sidecar() {
        let root_tmp = short_tempdir().expect("short /tmp test dir");
        let repo = root_tmp.path().join("repo");
        std::fs::create_dir_all(repo.join("node_modules/pkg")).expect("mkdir root node_modules");
        std::fs::write(
            repo.join("node_modules/pkg/index.js"),
            "module.exports = 1;\n",
        )
        .expect("write root pkg");
        std::fs::create_dir_all(repo.join("apps/web/node_modules/ui"))
            .expect("mkdir workspace node_modules");
        std::fs::write(
            repo.join("apps/web/node_modules/ui/index.js"),
            "export const ok = true;\n",
        )
        .expect("write workspace pkg");
        std::fs::write(repo.join(".gitignore"), "node_modules/\n").expect("write gitignore");
        init_repo(&repo);

        let linked = root_tmp.path().join("external-linked");
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "worktree",
                "add",
                "-b",
                "feat/external-prewarm",
                linked.to_str().expect("utf8 path"),
                "HEAD",
            ])
            .status()
            .expect("git worktree add");
        assert!(status.success(), "git worktree add failed");
        assert!(!linked.join("node_modules").exists());
        assert!(!linked.join("apps/web/node_modules").exists());

        let test = TestBroker::start_with(|mut config| {
            config.permissions.reuse_linked_worktree = true;
            config.worktree.dep_prewarm_fallback = workbee_core::DepPrewarmFallback::Copy;
            config
        })
        .await;

        let task = spawn_task("fast", &linked, Some(PolicyProfile::Editor));
        let session = test
            .client
            .spawn_session(SpawnSessionParams { task })
            .await
            .expect("spawn editor session in external linked worktree");
        assert!(
            session.worktree_path.is_none(),
            "reused external worktree must not be treated as broker-managed"
        );
        let settled = test
            .client
            .get_status(GetStatusParams {
                session_ids: vec![session.session_id],
                wait: true,
                wait_mode: WaitMode::All,
                wait_timeout_secs: Some(5),
                ..Default::default()
            })
            .await
            .expect("status")
            .sessions
            .remove(0);
        assert_eq!(settled.state, SessionState::Finished);

        assert!(
            linked.join("node_modules/pkg/index.js").is_file(),
            "root node_modules must be pre-warmed into reused linked worktree"
        );
        assert!(
            linked.join("apps/web/node_modules/ui/index.js").is_file(),
            "workspace node_modules must be pre-warmed into reused linked worktree"
        );
        assert!(
            !crate::worktree::dep_prewarm_marker(&linked).exists(),
            "external linked worktree must not leave a broker sidecar marker"
        );

        #[cfg(unix)]
        {
            let linked_symlink = root_tmp.path().join("external-linked-symlink");
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args([
                    "worktree",
                    "add",
                    "-b",
                    "feat/external-prewarm-symlink",
                    linked_symlink.to_str().expect("utf8 path"),
                    "HEAD",
                ])
                .status()
                .expect("git worktree add");
            assert!(status.success(), "git worktree add failed");
            std::os::unix::fs::symlink(
                repo.join("node_modules"),
                linked_symlink.join("node_modules"),
            )
            .expect("create existing symlink");

            let task = spawn_task("fast", &linked_symlink, Some(PolicyProfile::Editor));
            let session = test
                .client
                .spawn_session(SpawnSessionParams { task })
                .await
                .expect("spawn editor session with existing symlink");
            let _ = test
                .client
                .get_status(GetStatusParams {
                    session_ids: vec![session.session_id],
                    wait: true,
                    wait_mode: WaitMode::All,
                    wait_timeout_secs: Some(5),
                    ..Default::default()
                })
                .await
                .expect("status");
            let meta = std::fs::symlink_metadata(linked_symlink.join("node_modules"))
                .expect("symlink metadata");
            assert!(
                meta.file_type().is_symlink(),
                "pre-existing node_modules symlink must be preserved untouched"
            );
        }

        // Concurrent spawns targeting the same external linked worktree must serialize prewarm
        // without creating nested `node_modules/node_modules` or deleting each other's trees.
        let linked_concurrent = root_tmp.path().join("external-linked-concurrent");
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "worktree",
                "add",
                "-b",
                "feat/external-prewarm-concurrent",
                linked_concurrent.to_str().expect("utf8 path"),
                "HEAD",
            ])
            .status()
            .expect("git worktree add");
        assert!(status.success(), "git worktree add failed");

        let (res_a, res_b) = tokio::join!(
            test.client.spawn_session(SpawnSessionParams {
                task: spawn_task("fast", &linked_concurrent, Some(PolicyProfile::Editor)),
            }),
            test.client.spawn_session(SpawnSessionParams {
                task: spawn_task("fast", &linked_concurrent, Some(PolicyProfile::Editor)),
            }),
        );
        let sess_a = res_a.expect("spawn concurrent session A");
        let sess_b = res_b.expect("spawn concurrent session B");
        let _ = test
            .client
            .get_status(GetStatusParams {
                session_ids: vec![sess_a.session_id, sess_b.session_id],
                wait: true,
                wait_mode: WaitMode::All,
                wait_timeout_secs: Some(5),
                ..Default::default()
            })
            .await
            .expect("concurrent status");
        assert!(
            linked_concurrent
                .join("node_modules/pkg/index.js")
                .is_file(),
            "concurrent prewarm must leave node_modules intact"
        );
        assert!(
            !linked_concurrent.join("node_modules/node_modules").exists(),
            "concurrent prewarm must never create nested node_modules/node_modules"
        );

        // A linked worktree nested inside the primary checkout (`/repo/.worktrees/feat`) must not
        // recursively clone its own dependency trees on subsequent sessions.
        let nested_linked = repo.join(".worktrees/nested-feat");
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "worktree",
                "add",
                "-b",
                "feat/nested-worktree",
                nested_linked.to_str().expect("utf8 path"),
                "HEAD",
            ])
            .status()
            .expect("git worktree add nested");
        assert!(status.success(), "git worktree add nested failed");
        for _ in 0..2 {
            let sess = test
                .client
                .spawn_session(SpawnSessionParams {
                    task: spawn_task("fast", &nested_linked, Some(PolicyProfile::Editor)),
                })
                .await
                .expect("spawn in nested worktree");
            let _ = test
                .client
                .get_status(GetStatusParams {
                    session_ids: vec![sess.session_id],
                    wait: true,
                    wait_mode: WaitMode::All,
                    wait_timeout_secs: Some(5),
                    ..Default::default()
                })
                .await
                .expect("nested status");
        }
        assert!(nested_linked.join("node_modules/pkg/index.js").is_file());
        assert!(
            !nested_linked
                .join(".worktrees/nested-feat/node_modules")
                .exists(),
            "nested linked worktree must never clone its own tree into a nested path"
        );

        // A commit made inside a reused external linked worktree must populate
        // `SessionStatus.completed_commit` (used by `bee_status` and ACP `_meta.telemetry`).
        std::fs::write(linked.join("committed.txt"), "hello\n").expect("write committed.txt");
        let add_ok = std::process::Command::new("git")
            .arg("-C")
            .arg(&linked)
            .args(["add", "committed.txt"])
            .status()
            .expect("git add")
            .success();
        assert!(add_ok, "git add failed");
        let commit_ok = std::process::Command::new("git")
            .arg("-C")
            .arg(&linked)
            .args(["commit", "-m", "worktree commit"])
            .status()
            .expect("git commit")
            .success();
        assert!(commit_ok, "git commit failed");
        let expected_head = git_text(&linked, &["rev-parse", "HEAD"]);
        let record_status = {
            let mut sessions = test.broker.sessions();
            let entry = sessions
                .get_mut(&settled.session_id)
                .expect("settled session");
            entry.record.finish(SessionOutcome {
                stop_reason: StopReason::Completed,
                steps: 1,
                summary: Some("done".to_string()),
                telemetry_summary: None,
                pr_url: None,
                structured_output: None,
                structured_output_error: None,
                stop_detail: None,
            });
            entry.record.status()
        };
        assert_eq!(
            record_status.completed_commit.as_deref(),
            Some(expected_head.trim()),
            "SessionStatus.completed_commit must report the new HEAD for a reused external worktree"
        );

        test.stop().await;
    }
}
