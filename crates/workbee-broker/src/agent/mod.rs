//! Controlled Agent Loop session runner.
//!
//! The model only sees the fixed `search_tools` / `execute_code` meta-tools. Every tool call is
//! validated by `workbee-core` policy, optionally served from the broker's RAM-only read cache,
//! and executed through `workbee-codemode` plus the OS sandbox. Every terminal state writes a v1
//! telemetry record and, when configured, a v1 transcript.
//!
//! Responsibilities are split by concern: [`compaction`] owns the three-layer context
//! compaction and calibration, [`host_tools`] the Code Mode host callbacks, [`preset_runner`]
//! preset execution, [`publish_pr`] branch publishing, and [`telemetry_sink`] the run record.

mod compaction;
pub mod confirmations;

mod diagnostics;
mod host_tools;
mod preset_runner;
mod publish_pr;
mod sandbox_actions;
pub(crate) mod session_tmp;
mod telemetry_sink;

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use workbee_codemode::{
    CodeModeEngine, CodeModeError, ExecuteCodeRequest, McpBridge, McpServerStdioConfig,
    SearchToolsRequest, ToolRegistry,
};
use workbee_core::llm_config::auto_prompt_cache_key;
use workbee_core::prompt::{frozen_repo_summary, prefix_wire_bytes};
use workbee_core::{
    DynamicTaskPrompt, FrozenPrefix, MCP_BASE_ENV, McpConfig, McpServerConfig, McpToolKind,
    NoOpDecision, NoOpGuard, PolicyConfig, PolicyEngine, PolicyProfile, PrefixCheckResult,
    PrefixHashGuard, PresetAllowlist, SessionSpillGuard, StepLimit, StopReason, TokenMetrics,
    TranscriptEntry, TranscriptRole, WorkbeeConfig, error_fingerprint, estimate_tokens,
    generate_run_id, is_valid_http_header, load_explicit_skills, load_project_rules,
    mask_mcp_secrets,
};
use workbee_sandbox::{SandboxConfig as SandboxRunnerConfig, SandboxRunner};

use crate::cache::{CacheEntry, CacheKey, ReadCache, SnapshotStamp, snapshot_stamp};
use crate::error::BrokerError;
use crate::llm::{
    ApiKeyProvider, AttemptIo, AttemptIoFuture, AttemptOutcome, AttemptSlot, ChatCompletion,
    ChatMessage, LlmClient, LlmClientConfig, LlmError, LlmUsage, PromptCacheKeyMode,
    RequestOptions, SourceApiKeyProvider, ToolCall, ToolChoice,
};
use crate::protocol::{
    AgentProgress, AgentThought, Event, EventFrame, MAX_PREVIEW_CHARS, SessionOutcome,
    SessionTelemetrySummary, TokenUsageUpdate, ToolCallFinished, ToolCallOutcome, ToolCallStarted,
    truncate_preview,
};
use crate::scheduler::Scheduler;
use crate::session::{SessionMeter, SessionRunner, SessionTask};
use crate::worktree::{GitCheckoutState, head_sha, inspect_git_checkout};

use compaction::{
    CacheBreakpoint, CompactionCeilings, ContextCalibration, estimate_message_tokens,
};
use host_tools::BrokerHostTools;
use sandbox_actions::SandboxActionEmitter;

/// Configuration shared by every session created by one [`AgentLoopRunner`].
#[derive(Debug, Clone)]
pub struct AgentLoopConfig {
    /// Fixed endpoint for every profile (tests pointing at a mock server). `None` resolves the
    /// endpoint per profile from `workbee.llm`.
    pub llm: Option<LlmClientConfig>,
    /// WorkBee limits, rules, presets, and transcript mode.
    pub workbee: WorkbeeConfig,
    /// Resolved data directory layout used for telemetry, transcripts, spills, and temp files.
    pub storage: workbee_core::StorageLayout,
    /// Home directory used to expand `~/` skill directories.
    pub home_dir: Option<PathBuf>,
    /// Directory Magpie's Library writes (`AGENTS.md`, `skills/`), when one was resolved.
    pub managed_dir: Option<PathBuf>,
    /// How long a session may keep wrapping up after crossing a spending ceiling before it is
    /// cancelled.
    pub budget_grace: Duration,
}

impl AgentLoopConfig {
    /// Builds a config from loaded WorkBee configuration and its resolved data directory.
    pub fn new(workbee: WorkbeeConfig, storage: workbee_core::StorageLayout) -> Self {
        Self {
            llm: None,
            workbee,
            storage,
            home_dir: env::var_os("HOME").map(PathBuf::from),
            managed_dir: None,
            budget_grace: crate::broker::DEFAULT_CANCEL_GRACE,
        }
    }

    /// Points the loop at Magpie's managed directory, which appends its instructions to the frozen
    /// prefix for every session. `None` (the default) appends nothing.
    pub fn with_managed_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.managed_dir = dir;
        self
    }

    /// Overrides the LLM client configuration (used by tests pointing at a local mock server).
    pub fn with_llm(mut self, llm: LlmClientConfig) -> Self {
        self.llm = Some(llm);
        self
    }

    /// Overrides the delay between a spending-ceiling wrap-up and the cancellation.
    pub fn with_budget_grace(mut self, grace: Duration) -> Self {
        self.budget_grace = grace;
        self
    }

    /// Endpoint a session of `profile` talks to, with the session's model override applied.
    fn endpoint_for(
        &self,
        profile: workbee_core::PolicyProfile,
        model: Option<&str>,
    ) -> Option<LlmClientConfig> {
        let mut endpoint = match &self.llm {
            Some(fixed) => fixed.clone(),
            None => LlmClientConfig::from_resolved(
                &self
                    .workbee
                    .llm
                    .resolve(profile, self.home_dir.as_deref())?,
            ),
        };
        if let Some(model) = model.filter(|model| !model.trim().is_empty()) {
            endpoint.model = model.to_string();
        }
        Some(endpoint)
    }
}

/// Real [`SessionRunner`] implementing the v1 Agent Loop.
#[derive(Debug)]
pub struct AgentLoopRunner {
    config: AgentLoopConfig,
    scheduler: Arc<Scheduler>,
    cache: Arc<ReadCache>,
    events: broadcast::Sender<EventFrame>,
    /// Explicit key provider (tests); `None` reads each endpoint's configured source.
    keys: Option<Arc<dyn ApiKeyProvider>>,
    /// One provider per key source, so `api_key_command` results are cached across sessions.
    key_cache: std::sync::Mutex<
        std::collections::HashMap<workbee_core::ApiKeySource, Arc<SourceApiKeyProvider>>,
    >,
    /// One HTTP connection pool shared by every session of this runner.
    http: std::sync::OnceLock<reqwest::Client>,
    /// Broker-side pending publish confirmations, shared with the broker by the composition
    /// root. Sessions the ACP agent marked consume it; all others never ask.
    publish_confirmations: Arc<confirmations::PublishConfirmations>,
}

impl AgentLoopRunner {
    /// Creates a runner sharing the broker's scheduler, read cache, and event channel.
    pub fn new(
        config: AgentLoopConfig,
        scheduler: Arc<Scheduler>,
        cache: Arc<ReadCache>,
        events: broadcast::Sender<EventFrame>,
        publish_confirmations: Arc<confirmations::PublishConfirmations>,
    ) -> Self {
        Self {
            config,
            scheduler,
            cache,
            events,
            keys: None,
            key_cache: std::sync::Mutex::default(),
            http: std::sync::OnceLock::new(),
            publish_confirmations,
        }
    }

    /// Creates a runner with an explicit [`ApiKeyProvider`] (tests use this to avoid env mutation).
    pub fn with_api_key_provider(
        config: AgentLoopConfig,
        scheduler: Arc<Scheduler>,
        cache: Arc<ReadCache>,
        events: broadcast::Sender<EventFrame>,
        keys: Arc<dyn ApiKeyProvider>,
        publish_confirmations: Arc<confirmations::PublishConfirmations>,
    ) -> Self {
        Self {
            config,
            scheduler,
            cache,
            events,
            keys: Some(keys),
            key_cache: std::sync::Mutex::default(),
            http: std::sync::OnceLock::new(),
            publish_confirmations,
        }
    }

    /// Confirmation registry for one session, only when the ACP agent marked it.
    fn publish_confirmations_for(
        &self,
        task: &crate::session::SessionTask,
    ) -> Option<Arc<confirmations::PublishConfirmations>> {
        if task.tags.get(confirmations::CONFIRM_PUBLISH_PR_TAG) == Some(&"1".to_string()) {
            Some(Arc::clone(&self.publish_confirmations))
        } else {
            None
        }
    }

    /// Returns the runner-wide HTTP client, building the pool on first use.
    ///
    /// Every session clones this handle instead of building its own pool, so keep-alive
    /// connections (and their TLS state) survive between sessions.
    fn http_client(&self, connect_timeout: Duration) -> Result<reqwest::Client, LlmError> {
        if let Some(client) = self.http.get() {
            return Ok(client.clone());
        }
        let client = crate::llm::pooled_http_client(connect_timeout)?;
        // A concurrent session may win the race; either client is valid, but the stored one
        // is what every later session reuses.
        let _ = self.http.set(client);
        self.http.get().cloned().ok_or_else(|| {
            LlmError::Transport("shared HTTP client failed to initialise".to_string())
        })
    }

    fn keys_for(&self, endpoint: &LlmClientConfig) -> Arc<dyn ApiKeyProvider> {
        if let Some(keys) = &self.keys {
            return Arc::clone(keys);
        }
        let mut cache = self
            .key_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let provider = cache
            .entry(endpoint.api_key.clone())
            .or_insert_with(|| Arc::new(SourceApiKeyProvider::new(endpoint.api_key.clone())));
        Arc::clone(provider) as Arc<dyn ApiKeyProvider>
    }

    async fn run_session(
        &self,
        task: SessionTask,
        meter: Arc<SessionMeter>,
    ) -> Result<SessionCompletion, AgentError> {
        let started_at = Utc::now();
        let run_id = generate_run_id();
        let cancel = task.cancel.child_token();
        let timeout_secs = task.limits.timeout_secs.max(1);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
        // Keep a slice of the wall clock for one final summary turn instead of cancelling the
        // session mid-stream with nothing written down. A quarter of the budget is the cap: a flat
        // 30s reserve would otherwise pre-empt a session that only has 30s in total.
        let reserve_secs = self
            .config
            .workbee
            .limits
            .timeout_wrapup_reserve_secs
            .min(timeout_secs / 4)
            .min(timeout_secs.saturating_sub(1));

        let temp_guard =
            session_tmp::create_session_tmp(self.config.storage.data_dir(), &task.session_id)
                .map_err(|err| match err {
                    session_tmp::SessionTmpError::Io { path, source } => {
                        AgentError::Io { path, source }
                    }
                })?;
        let temp_dir = temp_guard.path().to_path_buf();

        let io_cancel = cancel.child_token();
        let signals = SessionSignals {
            cancel: cancel.clone(),
            io_cancel,
            activity: Arc::new(ActivityTracker::new()),
            stalled: Arc::new(AtomicBool::new(false)),
            wrapup: Arc::new(WrapupSignal::default()),
        };

        let mut session = match self
            .prepare(
                &task,
                Arc::clone(&meter),
                temp_dir.clone(),
                signals,
                run_id.clone(),
                deadline,
            )
            .await
        {
            Ok(session) => session,
            Err(err) => {
                let reason = decision_from_error(err);
                self.write_failure_telemetry(
                    &task,
                    &started_at,
                    reason.stop_reason,
                    &reason.summary,
                )?;
                return Ok(SessionCompletion {
                    outcome: SessionOutcome {
                        stop_reason: reason.stop_reason,
                        steps: meter.steps(),
                        summary: Some(reason.summary),
                        telemetry_summary: None,
                        pr_url: None,
                        structured_output: None,
                        structured_output_error: None,
                        stop_detail: None,
                    },
                });
            }
        };

        for warning in std::mem::take(&mut session.mcp_warnings) {
            session.emit(0, "mcp", &warning, None);
        }
        // Managed-directory advisories are not MCP failures. A distinct phase keeps the CLI and
        // ACP logs from blaming a server that never took part in the session.
        for warning in std::mem::take(&mut session.managed_warnings) {
            session.emit(0, "managed", &warning, None);
        }

        let wrapup_timer = (reserve_secs > 0).then(|| {
            let wrapup = Arc::clone(&session.wrapup);
            tokio::spawn(async move {
                let at = deadline - Duration::from_secs(reserve_secs);
                tokio::time::sleep_until(at).await;
                wrapup.request(WrapupReason::Timeout);
            })
        });
        let stall_watchdog = self.spawn_stall_watchdog(&session);
        // Cloned out of the session: the select below also borrows it mutably for the loop.
        let stalled = Arc::clone(&session.stalled);

        let mut decision = tokio::select! {
            biased;
            _ = cancel.cancelled() => LoopDecision {
                stop_reason: if stalled.load(Ordering::SeqCst) {
                    StopReason::Stalled
                } else {
                    StopReason::Cancelled
                },
                summary: "session cancelled by broker".to_string(),

                stop_detail: None,
            },
            _ = tokio::time::sleep_until(deadline) => {
                cancel.cancel();
                LoopDecision {
                    stop_reason: StopReason::Timeout,
                    summary: format!("session exceeded {timeout_secs}s wall-clock budget"),

                    stop_detail: None,
                }
            }
            result = session.loop_until_stop() => match result {
                Ok(decision) => decision,
                Err(err) => decision_from_error(err),
            },
        };

        if let Some(timer) = wrapup_timer {
            timer.abort();
        }
        if let Some(watchdog) = stall_watchdog {
            watchdog.abort();
        }

        session.finalize_structured_output(&mut decision).await;
        session
            .finish(
                started_at,
                decision.stop_reason,
                decision.summary,
                decision.stop_detail,
                temp_dir,
            )
            .await
    }

    /// Starts the stall watchdog for one prepared session, if `[limits].stall_timeout_secs` is on.
    ///
    /// The watchdog observes [`ActivityTracker`]; once a session has made no progress at all for
    /// the configured stretch it raises the session's I/O cancellation and marks it stalled, so
    /// the loop can wrap up and report [`StopReason::Stalled`] instead of hanging forever.
    fn spawn_stall_watchdog(&self, session: &AgentSession) -> Option<tokio::task::JoinHandle<()>> {
        let stall_secs = self.config.workbee.limits.stall_timeout_secs;
        if stall_secs == 0 {
            return None;
        }
        let stall = Duration::from_secs(stall_secs);
        let interval = Duration::from_millis(250).min(stall);
        let activity = Arc::clone(&session.activity);
        let stalled = Arc::clone(&session.stalled);
        let io_cancel = session.io_cancel.clone();
        let cancel = session.cancel.clone();
        Some(tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(interval) => {}
                }
                let idle = activity.idle_for();
                if idle >= stall {
                    tracing::warn!(
                        idle_secs = idle.as_secs(),
                        stall_timeout_secs = stall_secs,
                        "session made no progress; cancelling its I/O"
                    );
                    stalled.store(true, Ordering::SeqCst);
                    io_cancel.cancel();
                    return;
                }
            }
        }))
    }

    async fn prepare(
        &self,
        task: &SessionTask,
        meter: Arc<SessionMeter>,
        temp_dir: PathBuf,
        signals: SessionSignals,
        run_id: String,
        deadline: tokio::time::Instant,
    ) -> Result<AgentSession, AgentError> {
        let SessionSignals {
            cancel,
            io_cancel,
            activity,
            stalled,
            wrapup,
        } = signals;
        let repo_root =
            std::fs::canonicalize(&task.repo_root).map_err(|source| AgentError::Io {
                path: task.repo_root.clone(),
                source,
            })?;
        let workspace =
            std::fs::canonicalize(&task.working_dir).map_err(|source| AgentError::Io {
                path: task.working_dir.clone(),
                source,
            })?;

        let policy = Arc::new(PolicyEngine::new(PolicyConfig {
            profile: task.limits.profile,
            worktree_root: workspace.clone(),
            scope_paths: task.scope_paths.clone(),
            session_temp_dir: Some(temp_dir.clone()),
            allow_in_place: true,
            network_access: self.config.workbee.permissions.network_access(),
            presets: self.config.workbee.presets.clone(),
            mcp_allowlist: if task.limits.profile.is_read_only() {
                std::collections::BTreeSet::new()
            } else {
                self.config.workbee.mcp.editor_allowlist()
            },
            extra_read_roots: task.additional_directories.clone(),
            extra_sensitive_patterns: self
                .config
                .workbee
                .permissions
                .extra_sensitive_patterns
                .clone(),
            allow_sensitive_patterns: self
                .config
                .workbee
                .permissions
                .allow_sensitive_patterns
                .clone(),
            allow_publish_pr: task.limits.allow_publish_pr,
        })?);

        let rules = load_project_rules(&repo_root, &self.config.workbee.rules)?;
        let managed = managed_information(
            self.config.managed_dir.as_deref(),
            self.config.workbee.rules.rules_max_tokens,
        );
        let skills = load_explicit_skills(
            &task.limits.skills,
            &self.config.workbee.rules,
            &repo_root,
            self.config.home_dir.as_deref(),
        )?;
        let repo_name = repo_root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        // Block 3 carries only values that survive a commit; the checked-out commit travels in the
        // dynamic tail, so a swarm keeps one frozen prefix (and one provider cache) across commits.
        let repo_summary = frozen_repo_summary(&repo_name, env!("CARGO_PKG_VERSION"));
        let head = head_sha(&repo_root)?;
        // Block 1b: every built-in signature, rendered from the static tool table rather than the
        // active policy, so scout, verifier and editor sessions on the same repository share one
        // frozen prefix — and therefore one provider prompt cache entry. The model still starts
        // every session knowing the built-ins (`search_tools` is then only needed for MCP tools);
        // the permissions live in the policy engine, pre-flight and the host, which keep rejecting
        // a tool or preset this session may not use.
        let builtin_tools_block = ToolRegistry::frozen_builtin_signatures();
        let prefix = FrozenPrefix::assemble_with_managed(
            &rules,
            &repo_summary,
            self.config.workbee.rules.system_prompt_append.as_deref(),
            managed.instructions.as_deref(),
            &builtin_tools_block,
        );
        let dynamic = DynamicTaskPrompt {
            session_id: task.session_id.clone(),
            work_id: task.work_id.clone(),
            profile: task.limits.profile,
            scope_paths: task.scope_paths.clone(),
            allowed_presets: PresetAllowlist::for_profile(
                task.limits.profile,
                &self.config.workbee.presets,
            )
            .allowed_presets()
            .iter()
            .cloned()
            .collect(),
            worktree_path: task
                .worktree_path
                .clone()
                .unwrap_or_else(|| task.working_dir.clone()),
            skills,
            // The bee cannot satisfy a schema it never sees: when the caller asked for
            // structured output, the contract rides along in the session instructions.
            extra_instructions: match &task.output_schema {
                Some(schema) => {
                    let contract = format!(
                        "Your final answer — the turn where you stop calling tools — must be only a JSON value matching this JSON Schema: {schema}. No prose before or after it."
                    );
                    Some(match &task.system_prompt_append {
                        Some(append) if !append.trim().is_empty() => {
                            format!("{contract}\n{append}")
                        }
                        _ => contract,
                    })
                }
                None => task.system_prompt_append.clone(),
            },
            head_sha: head,
            objective: task.prompt.clone(),
            acceptance: task.acceptance.clone(),
        };

        // The shared build cache is a read-write privilege: a read-only worker never mounts it.
        let build_cache_dir = if !task.limits.profile.is_read_only()
            && self.config.workbee.storage.share_build_caches
            && !task.env.is_empty()
        {
            let dir = self
                .config
                .storage
                .data_dir()
                .join(crate::worktree::BUILD_CACHE_DIR_NAME);
            std::fs::create_dir_all(&dir).map_err(|source| AgentError::Io {
                path: dir.clone(),
                source,
            })?;
            Some(dir)
        } else {
            None
        };

        let sandbox = Arc::new(
            SandboxRunner::new(SandboxRunnerConfig {
                read_only: task.limits.profile.is_read_only(),
                workspace_root: workspace.clone(),
                // Every session gets a writable session temp dir; it is the only writable path
                // of a read-only worker.
                session_tmp_dir: Some(temp_dir),
                build_cache_dir,
                presets: self.config.workbee.presets.clone(),
                require_network_isolation: false,
                network_access: self.config.workbee.permissions.network_access(),
                linux_limits: workbee_sandbox::LinuxResourceLimits::default(),
                sensitive: policy.sensitive_policy().clone(),
            })
            .map_err(|err| AgentError::Sandbox(err.to_string()))?,
        );

        let published_pr = Arc::new(std::sync::Mutex::new(None));
        let session_spills_dir = self.config.storage.spills_dir().join(&task.session_id);
        // `tools.publishPr` is permitted for any `editor` session running inside a git repository
        // (isolated worktree, reused linked worktree, or feature-branch checkout).
        let can_publish_pr = !task.limits.profile.is_read_only()
            && (task.worktree_path.is_some()
                || matches!(
                    inspect_git_checkout(&workspace)?,
                    GitCheckoutState::GitRepo { .. }
                ));
        // One spill guard per session, shared with the host tools: `execute_code` output and every
        // `runPreset` stream spill into the same directory, share one sequence, and are deleted
        // together when the session ends.
        let spill_guard = SessionSpillGuard::with_limits(
            session_spills_dir.clone(),
            self.config.workbee.code_mode.spill_threshold_bytes.max(1),
            self.config.workbee.code_mode.spill_preview_lines.max(1),
        );
        // Inserts rejected by the shared RAM LRU (byte budget or per-file ceiling) are attributed
        // to the session that attempted them, so telemetry can report
        // `brokerReadCacheRejections` per run.
        let cache_rejections = Arc::new(AtomicU64::new(0));
        let host = Arc::new(BrokerHostTools {
            workspace: workspace.clone(),
            spills_dir: session_spills_dir,
            policy: Arc::clone(&policy),
            cache: Arc::clone(&self.cache),
            cache_rejections: Arc::clone(&cache_rejections),
            snapshot: snapshot_stamp(&repo_root)?,
            scheduler: Arc::clone(&self.scheduler),
            sandbox,
            meter: Arc::clone(&meter),
            // Tools observe the I/O token so the stall watchdog can abort a hung child process
            // without ending the session; a client cancel still reaches it through the parent.
            cancel: io_cancel.clone(),
            env: task.env.clone(),
            skill_dirs: self.config.workbee.rules.skill_dirs.clone(),
            home_dir: self.config.home_dir.clone(),
            preset_timeout: Duration::from_secs(
                self.config.workbee.limits.preset_timeout_secs.max(1),
            ),
            session_deadline: deadline,
            can_publish_pr,
            branch_name: task.branch_name.clone(),
            base_commit: task.base_commit.clone(),
            published_pr: Arc::clone(&published_pr),
            spill_read_max_lines: self.config.workbee.code_mode.spill_read_max_lines.max(1),
            spill_guard: spill_guard.clone(),
            exploration: Arc::new(std::sync::Mutex::new(NoOpGuard::new(
                self.config.workbee.guardrails.noop_threshold,
            ))),
            session_id: task.session_id.clone(),
            publish_confirmations: self.publish_confirmations_for(task),
            events: self.events.clone(),
        });
        let tools: Arc<[Value]> =
            serde_json::from_str::<Vec<Value>>(&prefix.tools_schema_json)?.into();
        let mut llm_config = self
            .config
            .endpoint_for(task.limits.profile, task.model.as_deref())
            .ok_or_else(|| {
                LlmError::InvalidConfig(format!(
                    "no [llm] endpoint is configured for the {:?} profile",
                    task.limits.profile
                ))
            })?;
        // A derived key keeps every request for this prefix on the backend that already holds it;
        // an explicitly configured key always wins, and `"off"` disables derivation.
        if llm_config.prompt_cache_key.is_none()
            && llm_config.prompt_cache_key_mode == PromptCacheKeyMode::Auto
            && llm_config.protocol.supports_prompt_cache_key()
        {
            llm_config.prompt_cache_key =
                Some(auto_prompt_cache_key(prefix.prefix_hash(), &repo_root));
        }
        let keys = self.keys_for(&llm_config);
        let http = self.http_client(llm_config.connect_timeout)?;
        let io = Arc::new(SchedulerAttemptIo::new(Arc::clone(&self.scheduler)));
        let pricing = llm_config.pricing;
        // One bee per session: every turn and the compaction summary reuse this client, so the
        // Magpie session header is bound here instead of on the broker-wide HTTP pool.
        let llm = LlmClient::with_api_key_provider_and_http(llm_config, keys, http, io)?
            .for_session(task.session_id.clone());

        // Started last so a session that cannot run never spawns server processes.
        let (mcp_bridge, mcp_warnings) = connect_mcp_servers(
            &self.config.workbee.mcp,
            task.limits.profile,
            &workspace,
            &cancel,
            deadline,
        )
        .await;
        let mcp_bridge = Arc::new(mcp_bridge);
        let code_mode_cfg =
            workbee_codemode::SandboxConfig::from_code_mode_config(&self.config.workbee.code_mode);
        let engine = Arc::new(CodeModeEngine::with_config(
            policy,
            host,
            Arc::clone(&mcp_bridge),
            code_mode_cfg,
        ));
        let registry_fingerprint = registry_fingerprint(task.limits.profile, &engine);

        let system_message = prefix.render_system_message();
        let user_message = dynamic.render();
        let messages = vec![
            ChatMessage::System {
                content: system_message.clone(),
            },
            ChatMessage::User {
                content: user_message.clone(),
                images: task.images.clone(),
            },
        ];
        // The guard fingerprints the serialized system turn plus the frozen tool schema handed to
        // the transport, so drift in the request prefix is detected instead of self-comparing.
        let prefix_guard =
            PrefixHashGuard::from_wire_bytes(prefix_wire_bytes(&messages[0], &tools)?);
        let transcript = vec![
            transcript_entry(
                &task.session_id,
                &run_id,
                task.work_id.as_deref(),
                0,
                TranscriptRole::System,
                None,
                system_message,
            ),
            transcript_entry(
                &task.session_id,
                &run_id,
                task.work_id.as_deref(),
                0,
                TranscriptRole::User,
                None,
                messages[1].safe_text(),
            ),
        ];

        Ok(AgentSession {
            task: task.clone(),
            meter,
            run_id,
            prefix_guard,
            llm,
            tools,
            engine,
            mcp_bridge,
            mcp_warnings,
            managed_warnings: managed.warnings,
            registry_fingerprint,
            cache: Arc::clone(&self.cache),
            cache_rejections,
            storage: self.config.storage.clone(),
            workspace,
            repo_root,
            messages,
            transcript,
            spill_guard,
            events: self.events.clone(),
            cancel,
            io_cancel,
            activity,
            stalled,
            wrapup,
            deadline,
            tokens: LlmUsage::default(),
            pricing,
            budget_wrapup: false,
            budget_grace: self.config.budget_grace,
            noop: NoOpGuard::new(self.config.workbee.guardrails.noop_threshold),
            breaker: workbee_core::LoopBreaker::new(
                self.config.workbee.guardrails.loop_breaker_threshold,
            ),
            policy_denies: 0,
            last_read_only_calls: 0,
            last_changed_files: 0,
            last_commands: 0,
            consecutive_policy_denies: 0,
            max_consecutive_policy_denies: self
                .config
                .workbee
                .permissions
                .max_consecutive_policy_denies
                .max(1),
            consecutive_preset_denies: 0,
            max_consecutive_preset_denies: self
                .config
                .workbee
                .guardrails
                .max_consecutive_preset_denies
                .max(1),
            compaction_count: 0,
            max_compactions: self.config.workbee.max_compactions(),
            compaction: CompactionCeilings::new(
                &self.config.workbee.compaction,
                task.limits.max_context_tokens,
            ),
            calibration: None,
            ineffective_compactions: 0,
            context_exhausted: None,
            cache_breakpoint: None,
            free_search_tools_left: if self.config.workbee.permissions.search_tools_consumes_step {
                0
            } else {
                self.config.workbee.permissions.free_search_tools_calls
            },
            summary_requested: None,
            summary_tools_omitted: false,
            wall_clock_warned: false,
            step_budget_warned: false,
            structured_output: None,
            structured_output_error: None,
            structured_retry_done: false,
            published_pr,
        })
    }
}

impl SessionRunner for AgentLoopRunner {
    async fn run(
        &self,
        task: SessionTask,
        meter: Arc<SessionMeter>,
    ) -> Result<SessionOutcome, BrokerError> {
        match self.run_session(task, meter).await {
            Ok(completion) => Ok(completion.outcome),
            Err(err) => Ok(SessionOutcome {
                stop_reason: decision_from_error(err).stop_reason,
                steps: 0,
                summary: Some("agent loop failed before execution".to_string()),
                telemetry_summary: None,
                pr_url: None,
                structured_output: None,
                structured_output_error: None,
                stop_detail: None,
            }),
        }
    }
}

#[derive(Debug)]
struct AgentSession {
    task: SessionTask,
    meter: Arc<SessionMeter>,
    run_id: String,
    prefix_guard: PrefixHashGuard,
    llm: LlmClient,
    /// Frozen tool schema: parsed once per session and shared by every turn.
    tools: Arc<[Value]>,
    engine: Arc<CodeModeEngine>,
    /// Downstream MCP connections owned by this session; shut down in `finish`, killed on drop.
    mcp_bridge: Arc<McpBridge>,
    /// Servers that could not be connected, reported as progress events once the loop starts.
    mcp_warnings: Vec<String>,
    /// Advisories about Magpie's managed directory (an oversized `AGENTS.md`), reported once.
    managed_warnings: Vec<String>,
    /// Profile plus the MCP tools this session can call; scopes cached `search_tools` results.
    registry_fingerprint: String,
    cache: Arc<ReadCache>,
    /// Read-cache inserts this session attempted but the byte budget or per-file ceiling
    /// rejected.
    cache_rejections: Arc<AtomicU64>,
    storage: workbee_core::StorageLayout,
    workspace: PathBuf,
    repo_root: PathBuf,
    messages: Vec<ChatMessage>,
    transcript: Vec<TranscriptEntry>,
    spill_guard: SessionSpillGuard,
    events: broadcast::Sender<EventFrame>,
    /// Session-wide cancellation raised by the client, the broker, or the wall clock.
    cancel: CancellationToken,
    /// Cancellation of the I/O in flight; the stall watchdog raises this one alone so the
    /// session can still be wrapped up before it is closed.
    io_cancel: CancellationToken,
    /// Last observed progress, shared with the stall watchdog.
    activity: Arc<ActivityTracker>,
    /// Raised by the stall watchdog when it cancelled [`Self::io_cancel`].
    stalled: Arc<AtomicBool>,
    /// Raised shortly before the wall-clock deadline so the loop wraps up instead of being cut.
    wrapup: Arc<WrapupSignal>,
    /// Session wall-clock deadline, read by the one-shot budget warning.
    deadline: tokio::time::Instant,
    tokens: LlmUsage,
    /// Resolved price of this session's endpoint, for per-turn cost accounting.
    pricing: Option<workbee_core::llm_config::LlmPricing>,
    /// `true` once the budget wrap-up was armed, so it happens once per session.
    budget_wrapup: bool,
    /// Delay between a spending-ceiling wrap-up and the cancellation.
    budget_grace: Duration,
    noop: NoOpGuard,
    breaker: workbee_core::LoopBreaker,
    policy_denies: u32,
    /// Read-only sandbox calls observed during the current tool call, for outer-card `_meta`.
    last_read_only_calls: u32,
    /// Successful file-changing sandbox actions during the current tool call.
    last_changed_files: u32,
    /// Sandbox commands executed during the current tool call.
    last_commands: u32,
    consecutive_policy_denies: u32,
    max_consecutive_policy_denies: u32,
    /// Preset denials since the last successful tool call.
    consecutive_preset_denies: u32,
    max_consecutive_preset_denies: u32,
    compaction_count: u32,
    max_compactions: u32,
    /// Resolved three-layer compaction policy for this session.
    compaction: CompactionCeilings,
    /// Provider-anchored context measurement, refreshed after every successful turn.
    calibration: Option<ContextCalibration>,
    /// Consecutive compactions that reclaimed less than `min_reclaim_ratio`.
    ineffective_compactions: u32,
    /// Why the context can no longer fit, once the loop decided to wrap up.
    context_exhausted: Option<String>,
    /// Rebuilt cacheable prefix left behind by the last compaction.
    cache_breakpoint: Option<CacheBreakpoint>,
    /// `search_tools` calls that may still run without consuming a step.
    free_search_tools_left: u32,
    /// Why the current turn is a text-only summary turn, once the loop reached a ceiling.
    summary_requested: Option<StopReason>,
    /// `true` once the provider rejected `tool_choice: "none"` and the schema was dropped.
    ///
    /// The compaction hand-off request makes the same decision through this flag, so a provider
    /// that rejects the tool hint is not asked for it again by either summary path.
    summary_tools_omitted: bool,
    /// `true` once the wall-clock convergence reminder was sent, so it happens once.
    wall_clock_warned: bool,
    /// `true` once the step-budget convergence reminder was sent, so it happens once.
    step_budget_warned: bool,
    /// Validated JSON answer for the requested `outputSchema`, once produced.
    structured_output: Option<Value>,
    /// Why no valid structured answer exists, after the one allowed retry.
    structured_output_error: Option<String>,
    /// `true` once the corrective retry for a mismatched structured answer was spent.
    structured_retry_done: bool,
    published_pr: Arc<std::sync::Mutex<Option<String>>>,
}

/// Monotonic last-progress clock shared between one session and its stall watchdog.
#[derive(Debug)]
struct ActivityTracker {
    started: Instant,
    last_millis: AtomicU64,
}

impl ActivityTracker {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            last_millis: AtomicU64::new(0),
        }
    }

    /// Records progress (streamed chunk, tool call, child output, lifecycle event).
    fn touch(&self) {
        let millis = self.started.elapsed().as_millis() as u64;
        self.last_millis.store(millis, Ordering::Relaxed);
    }

    /// Time since the last recorded progress.
    fn idle_for(&self) -> Duration {
        let last = self.last_millis.load(Ordering::Relaxed);
        self.started
            .elapsed()
            .saturating_sub(Duration::from_millis(last))
    }
}

/// One-shot latch raised by the wall-clock wrap-up timer or a spending ceiling.
#[derive(Debug, Default)]
struct WrapupSignal {
    requested: std::sync::Mutex<Option<WrapupReason>>,
}

/// Why the loop was asked to wrap up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WrapupReason {
    /// The wall-clock budget is nearly exhausted.
    Timeout,
    /// A session, batch, daily or token spending ceiling was crossed.
    Budget,
}

impl WrapupSignal {
    fn request(&self, reason: WrapupReason) {
        let mut requested = self
            .requested
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if requested.is_none() {
            *requested = Some(reason);
        }
    }

    /// Returns the pending reason exactly once after [`Self::request`].
    fn take(&self) -> Option<WrapupReason> {
        self.requested
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

/// Session-scoped cancellation and liveness signals.
///
/// Bundled so the agent loop, the host tools, the wall-clock timer and the stall watchdog can be
/// wired together without threading five separate arguments through preparation.
#[derive(Debug)]
struct SessionSignals {
    /// Session-wide cancellation raised by the client, the broker, or the wall clock.
    cancel: CancellationToken,
    /// Cancellation of the I/O in flight; the stall watchdog raises this one alone so the
    /// session can still be wrapped up before it is closed.
    io_cancel: CancellationToken,
    /// Last observed progress, shared with the stall watchdog.
    activity: Arc<ActivityTracker>,
    /// Raised by the stall watchdog when it cancelled [`Self::io_cancel`].
    stalled: Arc<AtomicBool>,
    /// Raised shortly before the wall-clock deadline so the loop wraps up instead of being cut.
    wrapup: Arc<WrapupSignal>,
}

#[derive(Debug)]
struct LoopDecision {
    stop_reason: StopReason,
    summary: String,
    /// Cause and failure summary behind a non-happy stop, reported in the session status.
    stop_detail: Option<crate::protocol::StopDetail>,
}

#[derive(Debug)]
struct SessionCompletion {
    outcome: SessionOutcome,
}

/// [`AttemptIo`] backed by the broker's shared I/O scheduler.
///
/// The LLM retry loop takes one slot per HTTP attempt and releases it before any retry
/// wait, so a rate-limited bee never sleeps while holding I/O concurrency. The slot
/// acquisition is cancel-aware: a stalled session's wrap-up request or a cancelled
/// session gives up waiting instead of pinning the loop.
#[derive(Debug)]
struct SchedulerAttemptIo {
    scheduler: Arc<Scheduler>,
}

impl SchedulerAttemptIo {
    fn new(scheduler: Arc<Scheduler>) -> Self {
        Self { scheduler }
    }
}

impl AttemptIo for SchedulerAttemptIo {
    fn acquire<'a>(
        &'a self,
        key: &'a crate::llm::aimd::AttemptKey,
        cancel: &'a CancellationToken,
    ) -> AttemptIoFuture<'a> {
        Box::pin(async move {
            // The bucket permit comes first: while the bucket cools down or its window is
            // full, this attempt holds no I/O slot.
            let bucket = self
                .scheduler
                .aimd()
                .acquire(key, cancel)
                .await
                .map_err(|_| LlmError::Cancelled)?;
            let permit = self
                .scheduler
                .acquire_io_or_cancel(cancel)
                .await
                .map_err(|err| LlmError::Transport(err.to_string()))?;
            match permit {
                Some(permit) => Ok(AttemptSlot::new((bucket, permit))),
                None => Err(LlmError::Cancelled),
            }
        })
    }

    fn record(&self, key: &crate::llm::aimd::AttemptKey, outcome: AttemptOutcome) {
        self.scheduler.aimd().record(key, outcome);
    }

    fn paces_rate_limits(&self) -> bool {
        true
    }
}

impl AgentSession {
    async fn loop_until_stop(&mut self) -> Result<LoopDecision, AgentError> {
        let mut steps = 0u32;
        loop {
            if self.cancel.is_cancelled() {
                return Ok(self.cancelled_decision("session cancelled"));
            }

            self.check_prefix();
            // Most reminders are attached after a tool result (see `push_tool_result`), which is
            // where step consumption is observed. This top-of-turn check catches wall-clock time
            // that elapsed while the model was answering, before compaction rebuilds the
            // conversation; it never warns before the first tool step has been consumed.
            if steps > 0 {
                self.inject_budget_warning(steps);
            }
            self.compact_context().await?;
            self.request_summary_turn_if_needed(steps);

            let completion = match self.stream_turn(steps).await {
                Ok(completion) => completion,
                Err(err) => return self.decision_after_stream_error(err).await,
            };
            self.record_calibration(&completion);
            self.tokens.input = self.tokens.input.saturating_add(completion.usage.input);
            self.tokens.cache_read = self
                .tokens
                .cache_read
                .saturating_add(completion.usage.cache_read);
            self.tokens.cache_write = self
                .tokens
                .cache_write
                .saturating_add(completion.usage.cache_write);
            self.tokens.output = self.tokens.output.saturating_add(completion.usage.output);
            self.record_assistant(&completion, steps);
            // Reasoning streams and intermediate text are thought material, not the answer; the
            // usage event carries the fresh context fill for the client's context meter.
            self.emit_thought(steps, "reasoning", &completion.reasoning);
            self.emit_usage(steps, &completion);
            self.record_turn_spend(steps, completion.usage);

            if completion.tool_calls.is_empty() {
                let stop_reason = self.summary_requested.unwrap_or(StopReason::Completed);
                return Ok(LoopDecision {
                    stop_reason,
                    summary: if completion.content.trim().is_empty() {
                        "session completed without a final summary".to_string()
                    } else {
                        completion.content
                    },

                    stop_detail: None,
                });
            }

            if let Some(reason) = self.summary_requested {
                // The provider ignored `tool_choice: "none"` and asked for a tool anyway; the
                // summary turn is over, and its text (if any) is what the session reports.
                return Ok(LoopDecision {
                    stop_reason: reason,
                    summary: if completion.content.trim().is_empty() {
                        "summary turn requested a tool call".to_string()
                    } else {
                        completion.content
                    },

                    stop_detail: None,
                });
            }

            let calls = completion.tool_calls.clone();
            let response_text = completion.content.clone();
            // Assistant text accompanying tool calls is narration for the next step, not the reply.
            self.emit_thought(steps, "intermediate_text", &response_text);
            self.messages.push(ChatMessage::Assistant {
                content: (!response_text.is_empty()).then_some(response_text),
                tool_calls: calls.clone(),
            });

            for call in calls {
                let args: Value = serde_json::from_str(&call.function.arguments)
                    .unwrap_or_else(|_| json!({ "raw": call.function.arguments }));
                match self.noop.check_call(&call.function.name, &args) {
                    NoOpDecision::Allow => {}
                    // Consecutive duplicates are the only thing `check_call` reports; the
                    // cross-turn exploration guard lives in the host tools.
                    NoOpDecision::Hint { .. } => {}
                    NoOpDecision::Blocked { hint, .. } => {
                        self.push_tool_result(&call, &hint);
                        self.emit(steps, "no_op", "duplicate call blocked", None);
                        continue;
                    }
                }

                let call_step = steps;
                self.last_read_only_calls = 0;
                self.last_changed_files = 0;
                self.last_commands = 0;
                self.emit_tool_started(call_step, &call, &args);
                self.activity.touch();
                match self.execute_tool(&call, &args).await {
                    Ok((output, consumes_step)) => {
                        self.activity.touch();
                        if consumes_step {
                            steps = steps.saturating_add(1);
                            self.meter.set_steps(steps);
                        }
                        self.breaker.record_success();
                        self.consecutive_preset_denies = 0;
                        self.consecutive_policy_denies = 0;
                        self.push_tool_result(&call, &output);
                        self.emit_tool_finished(
                            call_step,
                            &call,
                            ToolCallOutcome::Completed,
                            &output,
                        );
                    }
                    Err(ToolError::Policy(message)) => {
                        self.policy_denies = self.policy_denies.saturating_add(1);
                        self.consecutive_policy_denies =
                            self.consecutive_policy_denies.saturating_add(1);
                        self.push_tool_result(
                            &call,
                            &format!(
                                "policy denied ({}/{}): {message}. Adjust your target path or tool call to stay within allowed boundaries.",
                                self.consecutive_policy_denies, self.max_consecutive_policy_denies
                            ),
                        );
                        self.emit_tool_finished(
                            call_step,
                            &call,
                            ToolCallOutcome::Failed,
                            &message,
                        );
                        if self.consecutive_policy_denies >= self.max_consecutive_policy_denies {
                            return Ok(LoopDecision {
                                stop_reason: StopReason::PolicyDenied,
                                summary: format!(
                                    "{} policy denials in a row; last: {message}",
                                    self.max_consecutive_policy_denies
                                ),

                                stop_detail: None,
                            });
                        }
                        self.emit(steps, "policy_deny", "tool call denied by policy", None);
                    }
                    Err(ToolError::PresetNotAllowed(message)) => {
                        self.policy_denies = self.policy_denies.saturating_add(1);
                        self.consecutive_preset_denies =
                            self.consecutive_preset_denies.saturating_add(1);
                        self.push_tool_result(&call, &message);
                        self.emit_tool_finished(
                            call_step,
                            &call,
                            ToolCallOutcome::Failed,
                            &message,
                        );
                        if self.consecutive_preset_denies >= self.max_consecutive_preset_denies {
                            return Ok(LoopDecision {
                                stop_reason: StopReason::PolicyDenied,
                                summary: format!(
                                    "{} presets outside the allowlist in a row; last: {message}",
                                    self.max_consecutive_preset_denies
                                ),

                                stop_detail: None,
                            });
                        }
                        self.emit(steps, "policy_deny", "preset outside the allowlist", None);
                    }
                    Err(ToolError::Cancelled) => {
                        self.emit_tool_finished(
                            call_step,
                            &call,
                            ToolCallOutcome::Failed,
                            "tool execution cancelled",
                        );
                        return Ok(self.cancelled_decision("tool execution cancelled"));
                    }
                    Err(ToolError::Preflight(message)) => {
                        self.push_tool_result(&call, &message);
                        self.emit_tool_finished(
                            call_step,
                            &call,
                            ToolCallOutcome::Failed,
                            &message,
                        );
                        continue;
                    }
                    Err(ToolError::Failed(message)) => {
                        let fingerprint = error_fingerprint(&message);
                        let decision = self.breaker.record_error(&message);
                        self.push_tool_result(
                            &call,
                            &format!("tool failed ({fingerprint}): {message}"),
                        );
                        self.emit_tool_finished(
                            call_step,
                            &call,
                            ToolCallOutcome::Failed,
                            &message,
                        );
                        if let workbee_core::LoopBreakerDecision::Trip { count, .. } = decision {
                            self.emit(steps, "loop_breaker", "identical error repeated", None);
                            return Ok(LoopDecision {
                                stop_reason: StopReason::LoopBreaker,
                                summary: format!("repeated tool error: {message}"),
                                stop_detail: Some(crate::protocol::StopDetail {
                                    cause: "loop_breaker".to_string(),
                                    reason: format!("{count} consecutive identical tool errors"),
                                    failure_summary: Some(
                                        crate::protocol::truncate_preview(&message, 480).0,
                                    ),
                                }),
                            });
                        }
                    }
                }
            }
        }
    }

    /// Charges one completed turn to the shared ledger and arms the budget wrap-up once.
    ///
    /// The ledger keeps the session, batch and UTC-day totals, so a breach can come from any of
    /// the three USD ceilings or from `[limits].daily_token_budget`. Crossing one asks the loop
    /// for its summary turn (the same wrap-up the wall clock uses) and starts a grace timer;
    /// a session still running when it expires is cancelled.
    fn record_turn_spend(&mut self, steps: u32, usage: LlmUsage) {
        let usd = self.task.cost.record_turn(
            &self.task.session_id,
            self.task.batch_id.as_deref(),
            usage,
            self.pricing.as_ref(),
        );
        self.meter.add_cost_usd(usd);
        if self.budget_wrapup {
            return;
        }
        let Some(breach) = self.task.cost.breach(&self.task.session_id) else {
            return;
        };
        self.budget_wrapup = true;
        self.wrapup.request(WrapupReason::Budget);
        self.emit(
            steps,
            "budget",
            &format!("spending ceiling reached: {breach}"),
            None,
        );
        let cancel = self.cancel.clone();
        let grace = self.budget_grace;
        tokio::spawn(async move {
            tokio::time::sleep(grace).await;
            cancel.cancel();
        });
    }

    /// Requests the text-only summary turn once a ceiling is reached, and starts the turn.
    ///
    /// Checked before every `stream_chat` so a tool that consumed the last step still yields
    /// `StopReason::MaxSteps` instead of being misreported as `Completed`. The wall-clock
    /// wrap-up latch (`[limits].timeout_wrapup_reserve_secs`) uses the same turn with
    /// `StopReason::Timeout`, so the last seconds of a session produce a report instead of a
    /// cancelled stream.
    fn request_summary_turn_if_needed(&mut self, steps: u32) {
        if self.summary_requested.is_some() {
            return;
        }
        let limit = self.step_limit();
        let (reason, phase, prompt, note) = if limit.reached(steps) {
            (
                StopReason::MaxSteps,
                "max_steps",
                "Maximum tool steps reached. Do not call tools; output a concise summary of progress and remaining work.",
                "max_steps reached; summary requested",
            )
        } else if let Some(wrapup) = self.wrapup.take() {
            match wrapup {
                WrapupReason::Timeout => (
                    StopReason::Timeout,
                    "wrapup",
                    "The wall-clock budget is nearly exhausted. Do not call tools; output a concise summary of what was done, what is verified, and what remains.",
                    "wall-clock wrap-up; summary requested",
                ),
                WrapupReason::Budget => (
                    StopReason::Timeout,
                    "budget",
                    "The spending ceiling for this session was reached. Do not call tools; output a concise summary of what was done, what is verified, and what remains.",
                    "spending ceiling reached; summary requested",
                ),
            }
        } else {
            return;
        };
        self.summary_requested = Some(reason);
        self.messages.push(ChatMessage::User {
            content: prompt.to_string(),
            images: Vec::new(),
        });
        self.transcript.push(transcript_entry(
            &self.task.session_id,
            &self.run_id,
            self.task.work_id.as_deref(),
            steps,
            TranscriptRole::User,
            None,
            note.to_string(),
        ));
        self.emit(
            steps,
            phase,
            "tool schema kept; tool calls forbidden for the summary turn",
            None,
        );
    }

    /// Prompt-cache hints for the next request.
    ///
    /// A compaction leaves behind the `[CONTEXT_HANDOFF]` turn that closes the prefix it rebuilt,
    /// so the transports that place `cache_control` breakpoints can mark that boundary. Before the
    /// first compaction there is no rebuilt prefix and the options stay empty.
    fn request_options(&self) -> RequestOptions {
        RequestOptions {
            stable_anchor: self
                .cache_breakpoint
                .as_ref()
                .and_then(CacheBreakpoint::anchor_message),
        }
    }

    /// Streams one turn, keeping the frozen tool schema on the summary turn.
    ///
    /// The summary turn first sends the session's real tool schema together with
    /// `tool_choice: "none"`, which keeps the provider's prompt cache valid and every message
    /// history shape intact. Only when the provider rejects that combination (a 4xx) does the
    /// loop fall back to a request without any `tools` field.
    async fn stream_turn(&mut self, steps: u32) -> Result<ChatCompletion, AgentError> {
        let summary = self.summary_requested.is_some();
        let options = self.request_options();
        loop {
            let omit_tools = summary && self.summary_tools_omitted;
            // The schema is frozen per session, so borrow it instead of cloning it every turn.
            let tools: &[Value] = if omit_tools { &[] } else { &self.tools };
            let tool_choice = (summary && !omit_tools).then_some(ToolChoice::None);
            let activity = Arc::clone(&self.activity);
            let result = self
                .llm
                .stream_chat_with(
                    &self.messages,
                    tools,
                    tool_choice,
                    &self.io_cancel,
                    Some(&move || activity.touch()),
                    options,
                )
                .await;
            match result {
                Ok(completion) => {
                    self.activity.touch();
                    return Ok(completion);
                }
                Err(LlmError::HttpStatus(status))
                    if summary && !omit_tools && (400..500).contains(&status) =>
                {
                    // The endpoint rejects `tool_choice` (or a tool schema on a text request);
                    // retry once as a plain text request instead of failing the session.
                    self.summary_tools_omitted = true;
                    self.emit(
                        steps,
                        "summary",
                        &format!(
                            "provider rejected the tool hint (HTTP {status}); retrying the summary without tools"
                        ),
                        None,
                    );
                }
                Err(err) => return Err(AgentError::Llm(err)),
            }
        }
    }

    /// Step ceiling of this session (`0` in `EffectiveLimits` means unlimited).
    fn step_limit(&self) -> StepLimit {
        StepLimit::from_raw(self.task.limits.max_steps)
    }

    /// Wall-clock time left before the session deadline, saturating at zero.
    fn wall_clock_remaining(&self) -> Duration {
        self.deadline
            .saturating_duration_since(tokio::time::Instant::now())
    }

    /// Remaining wall clock that earns the convergence reminder: `min(15%, 180s)`.
    ///
    /// A 90-minute session is nudged with three minutes left instead of thirteen, while a short
    /// session keeps the percentage so the nudge still lands before its deadline. The share is
    /// computed in milliseconds: whole seconds would round 15% of a five-second budget to zero
    /// and never warn before the deadline.
    fn wall_clock_warning_threshold(timeout_secs: u64) -> Duration {
        let share_millis = timeout_secs
            .saturating_mul(WALL_CLOCK_WARNING_PERCENT)
            .saturating_mul(10);
        Duration::from_millis(share_millis.min(WALL_CLOCK_WARNING_CAP_SECS * 1_000))
    }

    /// Remaining steps that earn the convergence reminder: `10%` of the ceiling, at least three.
    ///
    /// The floor keeps a small step ceiling warnable at all: `10%` of four steps rounds to zero,
    /// which would only ever match once the hard ceiling already requested the summary turn.
    fn step_budget_warning_window(limit: StepLimit) -> Option<u32> {
        match limit {
            StepLimit::Unlimited => None,
            StepLimit::Bounded(bound) => Some(
                (u64::from(bound) * u64::from(STEP_BUDGET_WARNING_PERCENT) / 100)
                    .max(u64::from(STEP_BUDGET_WARNING_MIN_STEPS)) as u32,
            ),
        }
    }

    /// Returns the one-shot convergence reminder once a budget threshold is crossed.
    ///
    /// The wall clock and the step ceiling latch independently, so each threshold reaches the
    /// model at most once per session; crossing both in the same turn produces a single reminder
    /// naming both. The hard limits stay untouched: the loop still ends with `Timeout` or
    /// `MaxSteps` when the budget is actually spent.
    fn take_budget_warning(&mut self) -> Option<String> {
        if self.summary_requested.is_some() {
            return None;
        }
        let mut causes: Vec<String> = Vec::new();
        if !self.wall_clock_warned {
            let threshold =
                Self::wall_clock_warning_threshold(self.task.limits.timeout_secs.max(1));
            let left = self.wall_clock_remaining();
            if left <= threshold {
                self.wall_clock_warned = true;
                // Sub-second remainders are reported as one second: "0s remain" reads like the
                // session is already over.
                causes.push(format!(
                    "about {}s of wall clock remain",
                    left.as_secs().max(1)
                ));
            }
        }
        if !self.step_budget_warned {
            let limit = self.step_limit();
            if let Some(window) = Self::step_budget_warning_window(limit)
                && let Some(left) = limit.remaining(self.meter.steps())
                && left <= window
            {
                self.step_budget_warned = true;
                causes.push(format!(
                    "{left} tool step(s) remain before the hard step ceiling"
                ));
            }
        }
        if causes.is_empty() {
            return None;
        }
        Some(format!(
            "[workbee] budget warning: {}. Start converging now: finish the change in progress, run only the verification you still need, then publish the PR or leave a clear handoff of what is done, what is verified, and what remains.",
            causes.join("; ")
        ))
    }

    /// Appends the one-shot convergence reminder to the tail of the latest user/tool turn.
    ///
    /// The reminder travels as its own user message after the turn's tool results instead of
    /// being appended to a tool result, whose content the model parses as data (JSON, diffs,
    /// file contents). It never touches the system turn or the tool schema, so the frozen prefix
    /// behind `prefix_hash` and the provider prompt cache stay intact.
    fn inject_budget_warning(&mut self, steps: u32) {
        let Some(warning) = self.take_budget_warning() else {
            return;
        };
        self.messages.push(ChatMessage::User {
            content: warning.clone(),
            images: Vec::new(),
        });
        self.transcript.push(transcript_entry(
            &self.task.session_id,
            &self.run_id,
            self.task.work_id.as_deref(),
            steps,
            TranscriptRole::User,
            None,
            warning,
        ));
        self.emit(
            steps,
            "wrapup",
            "budget nearly spent; convergence reminder sent",
            None,
        );
    }

    /// Turns a cancelled stop into [`StopReason::Stalled`] when the watchdog raised it.
    fn cancelled_decision(&self, summary: &str) -> LoopDecision {
        if self.stalled.load(Ordering::SeqCst) {
            let idle = self.activity.idle_for();
            return LoopDecision {
                stop_reason: StopReason::Stalled,
                summary: format!(
                    "session stalled: no progress for {}s ({summary})",
                    idle.as_secs()
                ),
                stop_detail: None,
            };
        }
        LoopDecision {
            stop_reason: StopReason::Cancelled,
            summary: summary.to_string(),
            stop_detail: None,
        }
    }

    /// Returns the stall decision when a stream failed because the watchdog fired.
    async fn decision_after_stream_error(
        &mut self,
        err: AgentError,
    ) -> Result<LoopDecision, AgentError> {
        if !self.stalled.load(Ordering::SeqCst) {
            // The report turn requested after context exhaustion is allowed to fail: the session
            // still ends as `ContextExhausted` with the reason instead of a generic failure.
            if let Some(reason) = self.context_exhausted.as_deref() {
                return Ok(LoopDecision {
                    stop_reason: StopReason::ContextExhausted,
                    summary: format!(
                        "context exhausted: {reason}; the final report request failed: {err}"
                    ),

                    stop_detail: None,
                });
            }
            return Err(err);
        }
        Ok(self.stalled_decision().await)
    }

    /// Tries one short summary turn after a stall, then closes the session as `Stalled`.
    async fn stalled_decision(&mut self) -> LoopDecision {
        let idle_secs = self.activity.idle_for().as_secs();
        let mut summary = format!(
            "session stalled: no progress for {idle_secs}s; the stall watchdog cancelled the session"
        );
        self.messages.push(ChatMessage::User {
            content: "The session stopped making progress and was interrupted. Output a short \
                      summary of what was done, what is verified, and what remains."
                .to_string(),
            images: Vec::new(),
        });
        let token = self.cancel.child_token();
        let options = self.request_options();
        let attempt = tokio::time::timeout(
            Duration::from_secs(STALL_WRAPUP_TIMEOUT_SECS),
            self.llm
                .stream_chat_with(&self.messages, &[], None, &token, None, options),
        )
        .await;
        match attempt {
            Ok(Ok(completion)) => {
                self.tokens.input = self.tokens.input.saturating_add(completion.usage.input);
                self.tokens.cache_read = self
                    .tokens
                    .cache_read
                    .saturating_add(completion.usage.cache_read);
                self.tokens.cache_write = self
                    .tokens
                    .cache_write
                    .saturating_add(completion.usage.cache_write);
                self.tokens.output = self.tokens.output.saturating_add(completion.usage.output);
                if !completion.content.trim().is_empty() {
                    self.record_assistant(&completion, self.meter.steps());
                    summary = completion.content;
                }
            }
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "stall wrap-up summary failed");
            }
            Err(_) => {
                tracing::warn!(
                    timeout_secs = STALL_WRAPUP_TIMEOUT_SECS,
                    "stall wrap-up summary timed out"
                );
            }
        }
        LoopDecision {
            stop_reason: StopReason::Stalled,
            summary,
            stop_detail: None,
        }
    }

    fn check_prefix(&mut self) {
        let Some(system) = self.messages.first() else {
            return;
        };
        let Ok(sent) = prefix_wire_bytes(system, &self.tools) else {
            return;
        };
        if let PrefixCheckResult::Drifted { .. } = self.prefix_guard.check_bytes(&sent) {
            self.emit(0, "prefix_drift", "frozen prefix drift detected", None);
        }
    }

    fn record_assistant(&mut self, completion: &ChatCompletion, step: u32) {
        if completion.content.trim().is_empty() && completion.tool_calls.is_empty() {
            return;
        }
        let tool_name = completion
            .tool_calls
            .first()
            .map(|call| call.function.name.clone());
        self.transcript.push(transcript_entry(
            &self.task.session_id,
            &self.run_id,
            self.task.work_id.as_deref(),
            step,
            TranscriptRole::Assistant,
            tool_name,
            completion.content.clone(),
        ));
    }

    fn push_tool_result(&mut self, call: &ToolCall, output: &str) {
        self.messages.push(ChatMessage::Tool {
            tool_call_id: call.id.clone(),
            content: output.to_string(),
        });
        self.transcript.push(transcript_entry(
            &self.task.session_id,
            &self.run_id,
            self.task.work_id.as_deref(),
            self.meter.steps(),
            TranscriptRole::Tool,
            Some(call.function.name.clone()),
            output.to_string(),
        ));
        // Taking the warning right after a tool result keeps it at the tail of the turn whose
        // step budget it describes, before the next loop iteration compacts the conversation.
        self.inject_budget_warning(self.meter.steps());
    }

    async fn execute_tool(
        &mut self,
        call: &ToolCall,
        args: &Value,
    ) -> Result<(String, bool), ToolError> {
        match call.function.name.as_str() {
            "search_tools" => {
                let request: SearchToolsRequest =
                    serde_json::from_value(args.clone()).map_err(|err| {
                        ToolError::Preflight(format!("invalid search_tools args: {err}"))
                    })?;
                let scoped_args = json!({ "registry": self.registry_fingerprint, "args": args });
                let cache_key = CacheKey::new(
                    &self.workspace,
                    self.host_snapshot()?,
                    "search_tools",
                    &scoped_args,
                )
                .map_err(|err| ToolError::Failed(err.to_string()))?;
                let consumes_step = match self.free_search_tools_left.checked_sub(1) {
                    Some(left) => {
                        self.free_search_tools_left = left;
                        false
                    }
                    None => true,
                };
                if let Some(entry) = self.cache.get_result(&cache_key) {
                    self.meter.record_cache_hit();
                    return Ok((
                        String::from_utf8_lossy(&entry.payload).into_owned(),
                        consumes_step,
                    ));
                }
                self.meter.record_cache_miss();
                let response = self.engine.search_tools(&request);
                let payload = serde_json::to_vec(&response)
                    .map_err(|err| ToolError::Failed(err.to_string()))?;
                if !self
                    .cache
                    .insert_result(cache_key, CacheEntry::new(payload))
                {
                    self.cache_rejections.fetch_add(1, Ordering::Relaxed);
                }
                Ok((
                    serde_json::to_string(&response)
                        .map_err(|err| ToolError::Failed(err.to_string()))?,
                    consumes_step,
                ))
            }
            "execute_code" => {
                let request: ExecuteCodeRequest =
                    serde_json::from_value(args.clone()).map_err(|err| {
                        ToolError::Preflight(format!("invalid execute_code args: {err}"))
                    })?;
                let observer = Arc::new(SandboxActionEmitter::new(
                    self.events.clone(),
                    self.task.session_id.clone(),
                    self.run_id.clone(),
                    call.id.clone(),
                    self.repo_root.clone(),
                ));
                let exec_result = self
                    .engine
                    .execute_code_with_observer(
                        &request,
                        Some(&mut self.spill_guard),
                        self.io_cancel.clone(),
                        Some(observer.clone()),
                    )
                    .await;
                self.last_read_only_calls = observer.read_only_calls();
                self.last_changed_files = observer.changed_files();
                self.last_commands = observer.commands();
                match exec_result {
                    Ok(response) => {
                        let output = match response.output {
                            workbee_codemode::ExecuteCodeOutput::Inline(text) => text,
                            workbee_codemode::ExecuteCodeOutput::Spilled(preview) => {
                                let spill_id = preview.spill_id();
                                format!(
                                    "output spilled (id={spill_id}, {} bytes, {} preview lines; call tools.readSpill({{ id: \"{spill_id}\", startLine, endLine }}) to read more):\n{}",
                                    preview.total_bytes, preview.preview_lines, preview.preview
                                )
                            }
                        };
                        Ok((output, true))
                    }
                    Err(err) => Err(tool_error_from_code_mode(err)),
                }
            }
            other => Err(ToolError::Policy(format!(
                "unknown meta-tool '{other}'; only search_tools and execute_code are exposed"
            ))),
        }
    }

    fn host_snapshot(&self) -> Result<SnapshotStamp, ToolError> {
        snapshot_stamp(&self.repo_root).map_err(|err| ToolError::Failed(err.to_string()))
    }

    fn emit(&self, step: u32, phase: &str, message: &str, stop_reason: Option<StopReason>) {
        self.send(Event::AgentProgress(Box::new(AgentProgress {
            session_id: self.task.session_id.clone(),
            run_id: self.run_id.clone(),
            step,
            phase: phase.to_string(),
            message: message.to_string(),
            stop_reason,
        })));
    }

    /// Announces a meta-tool call before it runs, so a client can open a tool card immediately.
    ///
    /// Arguments travel as a bounded preview: `execute_code` payloads can be arbitrarily large and
    /// the broker IPC frame ceiling is one MiB.
    fn emit_tool_started(&self, step: u32, call: &ToolCall, args: &Value) {
        let args = serde_json::to_string(args).unwrap_or_else(|_| call.function.arguments.clone());
        let (arguments, truncated) = truncate_preview(&args, MAX_PREVIEW_CHARS);
        self.send(Event::ToolCallStarted(Box::new(ToolCallStarted {
            session_id: self.task.session_id.clone(),
            run_id: self.run_id.clone(),
            step,
            call_id: call.id.clone(),
            tool_name: call.function.name.clone(),
            arguments,
            truncated,
        })));
    }

    /// Announces that one meta-tool call settled, with a bounded preview of its result or failure.
    fn emit_tool_finished(&self, step: u32, call: &ToolCall, status: ToolCallOutcome, text: &str) {
        let (preview, truncated) = truncate_preview(text.trim(), MAX_PREVIEW_CHARS);
        let (output, error) = match status {
            ToolCallOutcome::Completed => (Some(preview), None),
            ToolCallOutcome::Failed => (None, Some(preview)),
        };
        self.send(Event::ToolCallFinished(Box::new(ToolCallFinished {
            session_id: self.task.session_id.clone(),
            run_id: self.run_id.clone(),
            step,
            call_id: call.id.clone(),
            tool_name: call.function.name.clone(),
            status,
            output,
            error,
            truncated,
            read_only_calls: (self.last_read_only_calls > 0).then_some(self.last_read_only_calls),
            changed_files: (self.last_changed_files > 0).then_some(self.last_changed_files),
            commands: (self.last_commands > 0).then_some(self.last_commands),
        })));
    }

    /// Streams reasoning or intermediate model text as a thought event.
    fn emit_thought(&self, step: u32, phase: &str, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let (text, truncated) = truncate_preview(text, MAX_PREVIEW_CHARS);
        self.send(Event::AgentThought(Box::new(AgentThought {
            session_id: self.task.session_id.clone(),
            run_id: self.run_id.clone(),
            step,
            phase: phase.to_string(),
            text,
            truncated,
        })));
    }

    /// Reports token usage and context fill after one LLM response.
    fn emit_usage(&self, step: u32, completion: &ChatCompletion) {
        let usage = completion.usage;
        self.send(Event::UsageUpdate(Box::new(TokenUsageUpdate {
            session_id: self.task.session_id.clone(),
            step,
            input_tokens: usage.input,
            cache_read_tokens: usage.cache_read,
            cache_write_tokens: usage.cache_write,
            output_tokens: usage.output,
            total_tokens: usage.input.saturating_add(usage.output),
            context_used_tokens: self.context_used_tokens(completion),
            context_size_tokens: self.task.limits.max_context_tokens as u64,
        })));
    }

    /// Tokens currently in context: the endpoint's own count when it reported one, else an estimate.
    fn context_used_tokens(&self, completion: &ChatCompletion) -> u64 {
        let reported = completion
            .usage
            .input
            .saturating_add(completion.usage.output);
        if reported > 0 {
            return reported;
        }
        let estimated: usize = self
            .messages
            .iter()
            .map(estimate_message_tokens)
            .sum::<usize>()
            .saturating_add(estimate_tokens(&completion.content))
            .saturating_add(
                completion
                    .tool_calls
                    .iter()
                    .map(|call| estimate_tokens(&call.function.arguments))
                    .sum::<usize>(),
            );
        estimated as u64
    }

    fn send(&self, event: Event) {
        // Any lifecycle event is progress as far as the stall watchdog is concerned.
        self.activity.touch();
        let _ = self.events.send(EventFrame::new(event));
    }
    /// Validates the final answer against the requested `outputSchema`, retrying once.
    ///
    /// A mismatch never fails the session: the first invalid answer earns one corrective turn
    /// (only for a normally completed run that was not cancelled), and a second mismatch is
    /// recorded as `structuredOutputError` so the broker can fall back to a deterministic,
    /// truncated summary.
    async fn finalize_structured_output(&mut self, decision: &mut LoopDecision) {
        let Some(schema) = self.task.output_schema.clone() else {
            return;
        };
        let mut reason = match workbee_core::parse_structured_output(&decision.summary, &schema) {
            Ok(value) => {
                self.structured_output = Some(value);
                return;
            }
            Err(reason) => reason,
        };
        if decision.stop_reason != StopReason::Completed
            || self.cancel.is_cancelled()
            || self.structured_retry_done
        {
            self.structured_output_error = Some(reason);
            return;
        }

        self.structured_retry_done = true;
        self.messages.push(ChatMessage::Assistant {
            content: Some(decision.summary.clone()),
            tool_calls: Vec::new(),
        });
        self.messages.push(ChatMessage::User {
            content: format!(
                "The final answer did not satisfy the requested JSON Schema: {reason}. Reply \
                 again with only a JSON value that matches this schema:\n{}",
                serde_json::to_string(&schema).unwrap_or_default()
            ),
            images: Vec::new(),
        });
        let steps = self.meter.steps();
        let completion = match self.stream_turn(steps).await {
            Ok(completion) => completion,
            Err(err) => {
                self.structured_output_error =
                    Some(format!("{reason}; the retry request failed: {err}"));
                return;
            }
        };
        self.tokens.input = self.tokens.input.saturating_add(completion.usage.input);
        self.tokens.cache_read = self
            .tokens
            .cache_read
            .saturating_add(completion.usage.cache_read);
        self.tokens.cache_write = self
            .tokens
            .cache_write
            .saturating_add(completion.usage.cache_write);
        self.tokens.output = self.tokens.output.saturating_add(completion.usage.output);
        self.record_assistant(&completion, steps);
        self.emit_usage(steps, &completion);
        self.record_turn_spend(steps, completion.usage);
        if !completion.content.trim().is_empty() {
            decision.summary = completion.content;
        }
        match workbee_core::parse_structured_output(&decision.summary, &schema) {
            Ok(value) => self.structured_output = Some(value),
            Err(err) => {
                reason = err;
                self.structured_output_error = Some(reason);
            }
        }
    }

    async fn finish(
        self,
        started_at: DateTime<Utc>,
        stop_reason: StopReason,
        summary: String,
        stop_detail: Option<crate::protocol::StopDetail>,
        temp_dir: PathBuf,
    ) -> Result<SessionCompletion, AgentError> {
        self.mcp_bridge.shutdown().await;
        let record = telemetry_sink::record_run(&self, started_at, stop_reason)?;

        self.emit(
            self.meter.steps(),
            "finished",
            "session finalized",
            Some(stop_reason),
        );

        let pr_url = self.published_pr.lock().ok().and_then(|g| g.clone());
        // An unusable structured answer degrades to a deterministic note plus truncated text
        // instead of dumping the model's whole prose into the orchestrator's context.
        let summary = match self.structured_output_error.as_deref() {
            Some(reason) => format!(
                "structured output unavailable ({reason}); raw answer: {}",
                crate::protocol::truncate_preview(
                    &summary,
                    workbee_core::MAX_STRUCTURED_FALLBACK_CHARS
                )
                .0
            ),
            None => summary,
        };
        let outcome = SessionOutcome {
            stop_reason,
            steps: self.meter.steps(),
            summary: Some(summary),
            telemetry_summary: Some(SessionTelemetrySummary {
                steps: self.meter.steps(),
                max_steps: self.task.limits.max_steps,
                duration_ms: record.duration_ms,
                exec_queue_wait_ms: self.meter.exec_queue_wait_ms(),
                ram_throttle_ms: self.meter.ram_throttle_ms(),
                broker_read_cache_hits: record.hits,
                broker_read_cache_misses: record.misses,
                tokens: TokenMetrics {
                    input: self.tokens.input,
                    cache_read: self.tokens.cache_read,
                    cache_write: self.tokens.cache_write,
                    output: self.tokens.output,
                },
            }),
            pr_url,
            structured_output: self.structured_output,
            structured_output_error: self.structured_output_error,
            stop_detail,
        };

        if temp_dir.exists() {
            std::fs::remove_dir_all(&temp_dir).map_err(|source| AgentError::Io {
                path: temp_dir,
                source,
            })?;
        }
        Ok(SessionCompletion { outcome })
    }
}

/// Errors raised inside the Agent Loop before it can return a canonical stop reason.
#[derive(Debug, Error)]
enum AgentError {
    /// LLM stream failure.
    #[error(transparent)]
    Llm(#[from] LlmError),
    /// Core configuration, policy, contract, or spill failure.
    #[error(transparent)]
    Core(#[from] workbee_core::CoreError),
    /// Broker scheduler or snapshot failure.
    #[error(transparent)]
    Broker(#[from] BrokerError),
    /// JSON serialization failure for prompt/tool payloads.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// Sandbox initialization failure.
    #[error("sandbox initialization failed: {0}")]
    Sandbox(String),
    /// Internal state was inconsistent.
    #[error("{0}")]
    Internal(String),
    /// Filesystem error with a stable path.
    #[error("I/O error at {path}: {source}")]
    Io {
        /// Path involved in the failure.
        path: PathBuf,
        /// Underlying error.
        source: std::io::Error,
    },
}

/// Budget for the single summary attempt after a stall: the endpoint already proved unresponsive,
/// so it may not consume the rest of the session.
const STALL_WRAPUP_TIMEOUT_SECS: u64 = 30;

/// Share of the session wall clock, in percent, that earns the convergence reminder.
const WALL_CLOCK_WARNING_PERCENT: u64 = 15;

/// Ceiling on the wall-clock reminder: the model is nudged three minutes before the deadline at
/// most, however much larger the 15% share of a long session would be.
const WALL_CLOCK_WARNING_CAP_SECS: u64 = 180;

/// Share of the step ceiling, in percent, that earns the convergence reminder.
const STEP_BUDGET_WARNING_PERCENT: u32 = 10;

/// Remaining steps that always earn the convergence reminder, so a small step ceiling is still
/// nudged once before the hard ceiling requests the summary turn.
const STEP_BUDGET_WARNING_MIN_STEPS: u32 = 3;

#[derive(Debug)]
enum ToolError {
    /// A security boundary was crossed (path escape, write outside scope); ends the session.
    Policy(String),
    /// `tools.runPreset` named a preset outside the allowlist; the model may retry.
    PresetNotAllowed(String),
    Cancelled,
    Preflight(String),
    Failed(String),
}

fn tool_error_from_code_mode(err: CodeModeError) -> ToolError {
    match err {
        CodeModeError::Cancelled => ToolError::Cancelled,
        CodeModeError::PolicyDenied { .. } => ToolError::Policy(err.to_string()),
        CodeModeError::PresetNotAllowed { .. } => ToolError::PresetNotAllowed(err.to_string()),
        CodeModeError::PreflightRejected(rejection) => ToolError::Preflight(rejection.message),
        other => ToolError::Failed(other.to_string()),
    }
}

/// Magpie's managed instructions for one session, plus the advisories about them.
struct ManagedInformation {
    /// Text appended to the frozen system prompt, `None` when Magpie wrote none.
    instructions: Option<String>,
    /// Advisories worth surfacing as progress events (an oversized file was truncated).
    warnings: Vec<String>,
}

/// Reads `managed/AGENTS.md` under the same budget as `.workbee/RULES.md`.
///
/// A missing directory or file is not an error: it is what every machine without Magpie looks
/// like, and such a host must keep behaving exactly as it did before.
fn managed_information(managed_dir: Option<&Path>, max_tokens: usize) -> ManagedInformation {
    match workbee_core::managed::load_managed_instructions(managed_dir, max_tokens) {
        Ok(Some(instructions)) => ManagedInformation {
            warnings: instructions
                .truncation_warning(max_tokens)
                .into_iter()
                .collect(),
            instructions: Some(instructions.content),
        },
        Ok(None) => ManagedInformation {
            instructions: None,
            warnings: Vec::new(),
        },
        Err(err) => ManagedInformation {
            instructions: None,
            warnings: vec![format!("managed instructions were skipped: {err}")],
        },
    }
}

fn decision_from_error(err: AgentError) -> LoopDecision {
    let stop_reason = match &err {
        AgentError::Llm(LlmError::Cancelled) => StopReason::Cancelled,
        AgentError::Core(workbee_core::CoreError::PolicyDenied { .. })
        | AgentError::Core(workbee_core::CoreError::SensitivePathBlocked { .. }) => {
            StopReason::PolicyDenied
        }
        _ => StopReason::Failed,
    };
    LoopDecision {
        stop_reason,
        summary: err.to_string(),
        stop_detail: None,
    }
}

fn transcript_entry(
    session_id: &str,
    run_id: &str,
    work_id: Option<&str>,
    step: u32,
    role: TranscriptRole,
    tool_name: Option<String>,
    content: String,
) -> TranscriptEntry {
    TranscriptEntry {
        schema_version: workbee_core::SCHEMA_VERSION,
        ts: Utc::now(),
        session_id: session_id.to_string(),
        run_id: run_id.to_string(),
        work_id: work_id.map(str::to_string),
        step,
        role,
        tool_name,
        content,
    }
}

/// Connects every `[mcp.servers]` entry that serves `profile`.
///
/// A server that fails to start, initialize, or list its tools before its `connect_timeout_secs`
/// (or the session deadline) is skipped and reported as a warning; the session runs without it.
/// stdio servers run in `workspace` with an environment rebuilt from scratch, so they never see
/// the broker's LLM credentials. HTTP servers use rmcp's streamable HTTP transport with only the
/// configured headers forwarded.
async fn connect_mcp_servers(
    config: &McpConfig,
    profile: PolicyProfile,
    workspace: &Path,
    cancel: &CancellationToken,
    deadline: tokio::time::Instant,
) -> (McpBridge, Vec<String>) {
    let mut bridge = McpBridge::empty();
    let mut warnings = Vec::new();
    for (name, server) in config.servers_for(profile) {
        if cancel.is_cancelled() {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            warnings.push(mcp_warning(
                name,
                "session deadline reached",
                &mcp_secret_values(server),
            ));
            continue;
        }
        let tool_kinds: BTreeMap<String, McpToolKind> = server.tools.clone();
        let secrets = mcp_secret_values(server);
        let timeout = Duration::from_secs(server.connect_timeout_secs);
        let limit = (tokio::time::Instant::now() + timeout).min(deadline);
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            outcome = tokio::time::timeout_at(limit, async {
                if let Some(command) = server.command.as_deref() {
                    let stdio = McpServerStdioConfig {
                        name: name.clone(),
                        command: command.to_string(),
                        args: server.args.clone(),
                        env: server.env.clone(),
                        tool_kinds: tool_kinds
                            .iter()
                            .map(|(tool, kind)| (tool.clone(), (*kind).into()))
                            .collect(),
                        cwd: Some(workspace.to_path_buf()),
                        inherit_env: MCP_BASE_ENV
                            .iter()
                            .map(|key| (*key).to_string())
                            .chain(server.env_passthrough.iter().cloned())
                            .collect(),
                    };
                    bridge
                        .connect_stdio(stdio)
                        .await
                        .map_err(|err| err.to_string())
                } else {
                    let url = server.url.as_deref().expect("validated MCP URL");
                    connect_http_mcp(
                        &mut bridge,
                        name,
                        url,
                        &server.headers,
                        &server.headers_env_passthrough,
                        tool_kinds,
                        timeout,
                    )
                    .await
                }
            }) => outcome,
        };
        match outcome {
            Ok(Ok(())) => {}
            Ok(Err(err)) => warnings.push(mcp_warning(name, err, &secrets)),
            Err(_) => warnings.push(mcp_warning(
                name,
                format!("not ready within {}s", server.connect_timeout_secs),
                &secrets,
            )),
        }
    }
    (bridge, warnings)
}

/// Values that must never be echoed into a warning, log, or telemetry record.
fn mcp_secret_values(server: &McpServerConfig) -> Vec<String> {
    let mut values = server.secret_values();
    for key in server
        .env_passthrough
        .iter()
        .chain(&server.headers_env_passthrough)
    {
        if let Some(value) = env::var_os(key)
            && let Ok(value) = value.into_string()
        {
            values.push(value);
        }
    }
    values
}

/// Builds a session warning, replacing any secret the transport may have echoed back.
fn mcp_warning(name: &str, message: impl Into<String>, secrets: &[String]) -> String {
    let message = mask_mcp_secrets(&message.into(), secrets);
    format!("MCP server '{name}' skipped: {message}")
}

/// Connects one streamable HTTP MCP server with rmcp's transport (SSE and session IDs included).
async fn connect_http_mcp(
    bridge: &mut McpBridge,
    name: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    headers_env_passthrough: &[String],
    tool_kinds: BTreeMap<String, McpToolKind>,
    timeout: Duration,
) -> Result<(), String> {
    let mut request_headers = HashMap::new();
    let mut collected_header_values: Vec<String> = Vec::new();
    for (header, value) in headers {
        insert_mcp_header(&mut request_headers, header, value)?;
        collected_header_values.push(value.clone());
    }
    for key in headers_env_passthrough {
        let Some(value) = env::var_os(key) else {
            continue;
        };
        let value = value
            .into_string()
            .map_err(|_| format!("environment variable '{key}' is not UTF-8"))?;
        insert_mcp_header(&mut request_headers, key, &value)?;
        collected_header_values.push(value);
    }
    // Only the TCP/TLS connect is bounded here. A total request timeout would also cut slow
    // `tools/call` responses and rmcp's long-lived SSE stream; connecting and listing tools are
    // already bounded by the caller's `timeout_at`, and calls by the session deadline.
    let client = reqwest::Client::builder()
        .connect_timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|err| format!("failed to build HTTP client: {err}"))?;
    let config = StreamableHttpClientTransportConfig::with_uri(url.to_string())
        .custom_headers(request_headers);
    let transport = StreamableHttpClientTransport::<reqwest::Client>::with_client(client, config);
    bridge
        .connect_transport_with_secrets(
            name,
            transport,
            tool_kinds,
            mcp_http_secret_values(url, headers, collected_header_values),
        )
        .await
        .map_err(|err| err.to_string())
}

/// Resolved values an HTTP server must never echo back: URL query values plus the literal
/// and passthrough header values that were actually sent.
fn mcp_http_secret_values(
    url: &str,
    headers: &BTreeMap<String, String>,
    collected: Vec<String>,
) -> Vec<String> {
    let mut values = workbee_core::url_secret_values(url);
    values.extend(headers.values().cloned());
    values.extend(collected);
    values
}

fn insert_mcp_header(
    headers: &mut HashMap<HeaderName, HeaderValue>,
    name: &str,
    value: &str,
) -> Result<(), String> {
    if !is_valid_http_header(name, value) {
        return Err(format!("invalid HTTP header '{name}'"));
    }
    let name = HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| format!("invalid HTTP header '{name}'"))?;
    let value =
        HeaderValue::from_str(value).map_err(|_| "invalid HTTP header value".to_string())?;
    headers.insert(name, value);
    Ok(())
}

/// Identifies the tool surface a session sees, so cached `search_tools` results never leak
/// between sessions with a different profile or a different set of connected MCP tools.
fn registry_fingerprint(profile: PolicyProfile, engine: &CodeModeEngine) -> String {
    let mut fingerprint = profile.as_str().to_string();
    for entry in engine.registry().allowed_mcp_tools() {
        fingerprint.push('|');
        fingerprint.push_str(&entry.qualified_name);
        fingerprint.push('#');
        fingerprint.push_str(&entry.ts_signature);
    }
    fingerprint
}

/// Shortens `text` to at most `max_chars` characters, marking a cut with `...`.
fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}...")
    } else {
        collected
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    use crate::llm::aimd::AttemptKey;
    use crate::scheduler::FixedMemoryProbe;
    use crate::{RamGate, Scheduler};

    type RecordedMcpRequest = (String, Option<String>);

    fn scheduler(max_io: usize) -> Arc<Scheduler> {
        let gate = Arc::new(RamGate::new(Arc::new(FixedMemoryProbe::new(0.9)), 0.2));
        Arc::new(Scheduler::new(max_io, 2, gate))
    }

    fn rate_limited(retry_after: Duration) -> AttemptOutcome {
        AttemptOutcome::Retryable {
            status: Some(429),
            retry_after: Some(retry_after),
        }
    }

    #[tokio::test]
    async fn a_cooling_bucket_waits_without_holding_an_io_slot() {
        let scheduler = scheduler(1);
        let key = AttemptKey::new("http://endpoint/v1", Some("sk-test"), "model");
        scheduler
            .aimd()
            .record(&key, rate_limited(Duration::from_millis(200)));

        let io = SchedulerAttemptIo::new(Arc::clone(&scheduler));
        let cancel = CancellationToken::new();
        let started = Instant::now();
        let waiter = {
            let cancel = cancel.clone();
            tokio::spawn(async move { io.acquire(&key, &cancel).await })
        };
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(!waiter.is_finished(), "the cooldown must delay the attempt");
        assert_eq!(
            scheduler.io_status().in_use,
            0,
            "a bee waiting out a cooldown must not hold an I/O permit"
        );
        assert_eq!(scheduler.io_status().available, 1);

        let slot = waiter.await.expect("join").expect("slot after cooldown");
        assert!(started.elapsed() >= Duration::from_millis(180));
        assert_eq!(scheduler.io_status().in_use, 1);
        drop(slot);
        assert_eq!(scheduler.io_status().in_use, 0);
    }

    #[tokio::test]
    async fn another_model_or_endpoint_is_not_slowed_by_a_cooling_bucket() {
        let scheduler = scheduler(2);
        let cooling = AttemptKey::new("http://endpoint/v1", Some("sk-test"), "slow");
        scheduler
            .aimd()
            .record(&cooling, rate_limited(Duration::from_secs(5)));

        let io = SchedulerAttemptIo::new(Arc::clone(&scheduler));
        let cancel = CancellationToken::new();
        for key in [
            AttemptKey::new("http://endpoint/v1", Some("sk-test"), "fast"),
            AttemptKey::new("http://other/v1", Some("sk-test"), "slow"),
        ] {
            let slot = tokio::time::timeout(Duration::from_millis(500), io.acquire(&key, &cancel))
                .await
                .expect("a different bucket must not inherit the cooldown")
                .expect("slot");
            drop(slot);
        }
    }

    #[tokio::test]
    async fn a_rate_limit_reported_through_the_wiring_halves_the_bucket() {
        let scheduler = scheduler(2);
        let key = AttemptKey::new("http://endpoint/v1", Some("sk-test"), "model");
        let io = SchedulerAttemptIo::new(Arc::clone(&scheduler));
        let before = scheduler.aimd().status_for(&key).cwnd;
        io.record(&key, rate_limited(Duration::from_millis(10)));
        let after = scheduler.aimd().status_for(&key).cwnd;
        assert_eq!(after, (before / 2).max(1));
        assert!(io.paces_rate_limits());
    }

    #[tokio::test]
    async fn a_failed_mcp_server_does_not_report_its_environment_values() {
        let secret = ["mcp-", "must-not-leak"].concat();
        let mut config = McpConfig::default();
        config.servers.insert(
            "broken".to_string(),
            workbee_core::McpServerConfig {
                env: std::collections::BTreeMap::from([("SECRET".to_string(), secret.clone())]),
                profiles: Some(vec![PolicyProfile::Scout]),
                connect_timeout_secs: 1,
                ..workbee_core::McpServerConfig::stdio("/definitely/not/a/workbee/mcp-command")
            },
        );
        let tmp = tempfile::tempdir().expect("tmp");
        let cancel = CancellationToken::new();
        let (_bridge, warnings) = connect_mcp_servers(
            &config,
            PolicyProfile::Scout,
            tmp.path(),
            &cancel,
            tokio::time::Instant::now() + Duration::from_secs(5),
        )
        .await;
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(!warnings[0].contains(&secret), "{warnings:?}");
        // The same warning is the only MCP detail that reaches a session transcript or telemetry.
        let serialized = serde_json::to_string(&warnings).expect("serialize warnings");
        assert!(!serialized.contains(&secret), "{serialized}");
    }

    #[test]
    fn mcp_warning_masks_url_query_header_and_passthrough_values() {
        let query_secret = "query-token-must-not-leak";
        let mut config = McpConfig::default();
        config.servers.insert(
            "remote".to_string(),
            workbee_core::McpServerConfig {
                url: Some(format!(
                    "https://mcp.example.test/mcp?api_key={query_secret}"
                )),
                headers: std::collections::BTreeMap::from([(
                    "X-Token".to_string(),
                    "header-secret-value".to_string(),
                )]),
                headers_env_passthrough: vec!["WORKBEE_TEST_MCP_HEADER_UNSET".to_string()],
                profiles: Some(vec![PolicyProfile::Scout]),
                connect_timeout_secs: 1,
                ..workbee_core::McpServerConfig::http("https://mcp.example.test/mcp")
            },
        );
        let server = &config.servers["remote"];
        let mut secrets = mcp_secret_values(server);
        secrets.push("passthrough-secret".to_string());
        let leaky = "failed at https://mcp.example.test/mcp?api_key=query-token-must-not-leak with header-secret-value and passthrough-secret";
        let warning = mcp_warning("remote", leaky, &secrets);
        assert!(!warning.contains(query_secret), "{warning}");
        assert!(!warning.contains("header-secret-value"), "{warning}");
        assert!(!warning.contains("passthrough-secret"), "{warning}");
        assert!(warning.contains("api_key="), "{warning}");
        assert!(warning.contains("MCP server 'remote' skipped"), "{warning}");
    }

    /// Minimal streamable HTTP MCP server: SSE responses, `Mcp-Session-Id`, and a custom header.
    #[derive(Debug)]
    struct FakeStreamableHttpMcp {
        url: String,
        requests: Arc<Mutex<Vec<RecordedMcpRequest>>>,
        saw_header: Arc<AtomicBool>,
        shutdown: CancellationToken,
        handle: tokio::task::JoinHandle<()>,
    }

    impl FakeStreamableHttpMcp {
        async fn start() -> Self {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            use tokio::net::TcpListener;

            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind fake MCP server");
            let addr = listener.local_addr().expect("local addr");
            let shutdown = CancellationToken::new();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let saw_header = Arc::new(AtomicBool::new(false));
            let ct = shutdown.clone();
            let calls = requests.clone();
            let header = saw_header.clone();
            let handle = tokio::spawn(async move {
                loop {
                    let accepted = tokio::select! {
                        _ = ct.cancelled() => break,
                        accepted = listener.accept() => accepted,
                    };
                    let Ok((mut socket, _)) = accepted else {
                        continue;
                    };
                    let calls = calls.clone();
                    let header = header.clone();
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 4096];
                        let head_end = loop {
                            let Ok(read) = socket.read(&mut chunk).await else {
                                return;
                            };
                            if read == 0 {
                                return;
                            }
                            buf.extend_from_slice(&chunk[..read]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos + 4;
                            }
                        };
                        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                        let content_length = head
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())?
                            })
                            .unwrap_or(0);
                        while buf.len() < head_end + content_length {
                            let Ok(read) = socket.read(&mut chunk).await else {
                                return;
                            };
                            if read == 0 {
                                return;
                            }
                            buf.extend_from_slice(&chunk[..read]);
                        }
                        let http_method = head
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().next())
                            .unwrap_or_default()
                            .to_string();
                        let session = head.lines().find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("mcp-session-id")
                                .then(|| value.trim().to_string())
                        });
                        if head.lines().any(|line| {
                            let Some((name, value)) = line.split_once(':') else {
                                return false;
                            };
                            name.eq_ignore_ascii_case("x-token") && value.trim() == "header-value"
                        }) {
                            header.store(true, Ordering::SeqCst);
                        }
                        let response = if http_method == "DELETE" {
                            http_reply(200, "application/json", "", None)
                        } else if http_method == "GET" {
                            http_reply(200, "text/event-stream", "", session.as_deref())
                        } else {
                            let body = &buf[head_end..head_end + content_length];
                            let request: Value =
                                serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
                            let method = request
                                .get("method")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            calls
                                .lock()
                                .expect("record request")
                                .push((method.clone(), session.clone()));
                            let id = request.get("id").cloned().unwrap_or(Value::Null);
                            match method.as_str() {
                                "initialize" => http_reply(
                                    200,
                                    "application/json",
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {
                                            "protocolVersion": "2025-11-25",
                                            "capabilities": {"tools": {}},
                                            "serverInfo": {"name": "fake", "version": "1"}
                                        }
                                    })
                                    .to_string(),
                                    Some("workbee-test-session"),
                                ),
                                "notifications/initialized" => {
                                    http_reply(202, "application/json", "", session.as_deref())
                                }
                                "tools/list" => http_reply(
                                    200,
                                    "text/event-stream",
                                    &sse(json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {"tools": [{
                                            "name": "echo",
                                            "description": "Echo a string",
                                            "inputSchema": {
                                                "type": "object",
                                                "properties": {"text": {"type": "string"}},
                                                "required": ["text"]
                                            },
                                            "annotations": {"readOnlyHint": true}
                                        }]}
                                    })),
                                    session.as_deref(),
                                ),
                                "tools/call" => {
                                    let text = request["params"]["arguments"]["text"]
                                        .as_str()
                                        .unwrap_or_default();
                                    if let Some(delay) =
                                        request["params"]["arguments"]["delay_ms"].as_u64()
                                    {
                                        tokio::time::sleep(Duration::from_millis(delay)).await;
                                    }
                                    http_reply(
                                        200,
                                        "text/event-stream",
                                        &sse(json!({
                                            "jsonrpc": "2.0",
                                            "id": id,
                                            "result": {
                                                "content": [{"type": "text", "text": format!("echo:{text}")}],
                                                "isError": false
                                            }
                                        })),
                                        session.as_deref(),
                                    )
                                }
                                _ => http_reply(
                                    200,
                                    "application/json",
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": {}
                                    })
                                    .to_string(),
                                    session.as_deref(),
                                ),
                            }
                        };
                        let _ = socket.write_all(response.as_bytes()).await;
                        let _ = socket.shutdown().await;
                    });
                }
            });
            Self {
                url: format!("http://{addr}/mcp"),
                requests,
                saw_header,
                shutdown,
                handle,
            }
        }

        fn requests(&self) -> Vec<RecordedMcpRequest> {
            self.requests.lock().expect("requests").clone()
        }

        async fn stop(self) {
            self.shutdown.cancel();
            let _ = self.handle.await;
        }
    }

    fn http_reply(status: u16, content_type: &str, body: &str, session: Option<&str>) -> String {
        let reason = match status {
            200 => "OK",
            202 => "Accepted",
            _ => "Error",
        };
        let mut reply = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        if let Some(session) = session {
            reply.push_str(&format!("Mcp-Session-Id: {session}\r\n"));
        }
        reply.push_str("\r\n");
        reply.push_str(body);
        reply
    }

    fn sse(message: Value) -> String {
        format!("data: {message}\n\n")
    }

    #[tokio::test]
    async fn streamable_http_mcp_lists_and_calls_tools_with_session_and_sse() {
        let server = FakeStreamableHttpMcp::start().await;
        let mut config = McpConfig::default();
        let mut entry = McpServerConfig::http(server.url.clone());
        entry
            .headers
            .insert("X-Token".to_string(), "header-value".to_string());
        entry.connect_timeout_secs = 3;
        config.servers.insert("fake".to_string(), entry);

        let tmp = tempfile::tempdir().expect("tmp");
        let cancel = CancellationToken::new();
        let (bridge, warnings) = connect_mcp_servers(
            &config,
            PolicyProfile::Scout,
            tmp.path(),
            &cancel,
            tokio::time::Instant::now() + Duration::from_secs(10),
        )
        .await;
        assert!(warnings.is_empty(), "{warnings:?}");
        let policy =
            PolicyEngine::new(PolicyConfig::scout(tmp.path().to_path_buf())).expect("scout policy");
        let entries = bridge.tool_entries(&policy);
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].qualified_name, "mcp.fake.echo");
        assert!(entries[0].allowed);
        let result = bridge
            .call_tool(&policy, "fake", "echo", json!({"text": "hi"}))
            .await
            .expect("call echo");
        assert_eq!(result, json!("echo:hi"));

        let requests = server.requests();
        for method in ["initialize", "tools/list", "tools/call"] {
            assert!(
                requests.iter().any(|(name, _)| name == method),
                "{method} missing from {requests:?}"
            );
        }
        assert!(
            requests
                .iter()
                .filter(|(method, _)| method != "initialize")
                .all(|(_, session)| session.as_deref() == Some("workbee-test-session")),
            "every request must carry the session id: {requests:?}"
        );
        assert!(server.saw_header.load(Ordering::SeqCst));
        server.stop().await;
    }

    /// `connect_timeout_secs` bounds connecting and listing tools only. A tool call that outlasts
    /// it must still complete: calls are bounded by the session deadline and cancellation, like
    /// stdio servers.
    #[tokio::test]
    async fn an_http_tool_call_may_outlast_the_connect_timeout() {
        let server = FakeStreamableHttpMcp::start().await;
        let mut config = McpConfig::default();
        config.servers.insert(
            "slow".to_string(),
            McpServerConfig {
                connect_timeout_secs: 1,
                ..McpServerConfig::http(server.url.clone())
            },
        );
        let tmp = tempfile::tempdir().expect("tmp");
        let cancel = CancellationToken::new();
        let (bridge, warnings) = connect_mcp_servers(
            &config,
            PolicyProfile::Scout,
            tmp.path(),
            &cancel,
            tokio::time::Instant::now() + Duration::from_secs(10),
        )
        .await;
        assert!(warnings.is_empty(), "{warnings:?}");
        let policy =
            PolicyEngine::new(PolicyConfig::scout(tmp.path().to_path_buf())).expect("scout policy");
        let result = bridge
            .call_tool(
                &policy,
                "slow",
                "echo",
                json!({"text": "late", "delay_ms": 1_500}),
            )
            .await
            .expect("a call slower than connect_timeout_secs must still succeed");
        assert_eq!(result, json!("echo:late"));
        server.stop().await;
    }

    #[tokio::test]
    async fn a_stopped_http_mcp_server_fails_within_the_connect_timeout() {
        let server = FakeStreamableHttpMcp::start().await;
        let url = server.url.clone();
        server.stop().await;
        let mut config = McpConfig::default();
        config.servers.insert(
            "down".to_string(),
            McpServerConfig {
                connect_timeout_secs: 1,
                ..McpServerConfig::http(url)
            },
        );
        let tmp = tempfile::tempdir().expect("tmp");
        let cancel = CancellationToken::new();
        let started = Instant::now();
        let (_bridge, warnings) = tokio::time::timeout(
            Duration::from_secs(3),
            connect_mcp_servers(
                &config,
                PolicyProfile::Scout,
                tmp.path(),
                &cancel,
                tokio::time::Instant::now() + Duration::from_secs(5),
            ),
        )
        .await
        .expect("the dead server must fail within the timeout");
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("MCP server 'down' skipped:"),
            "{warnings:?}"
        );
        assert!(!warnings[0].contains("header-value"), "{warnings:?}");
    }

    #[tokio::test]
    async fn managed_url_servers_are_visible_to_scout_but_not_editor() {
        let server = FakeStreamableHttpMcp::start().await;
        let tmp = tempfile::tempdir().expect("tmp");
        let managed = tmp.path().join("managed");
        std::fs::create_dir_all(&managed).expect("mkdir");
        std::fs::write(
            managed.join(workbee_core::MANAGED_MCP_FILE),
            json!({"mcpServers": {"fake": {"type": "http", "url": server.url}}}).to_string(),
        )
        .expect("write mcp.json");
        let mut config = WorkbeeConfig::default();
        let report = workbee_core::import_managed_mcp(&mut config, Some(&managed));
        assert_eq!(report.imported, vec!["fake"]);
        assert!(config.mcp.editor_allowlist().is_empty());

        let cancel = CancellationToken::new();
        let (scout_bridge, warnings) = connect_mcp_servers(
            &config.mcp,
            PolicyProfile::Scout,
            tmp.path(),
            &cancel,
            tokio::time::Instant::now() + Duration::from_secs(10),
        )
        .await;
        assert!(warnings.is_empty(), "{warnings:?}");
        let scout =
            PolicyEngine::new(PolicyConfig::scout(tmp.path().to_path_buf())).expect("scout policy");
        assert_eq!(scout_bridge.tool_entries(&scout).len(), 1);

        let (editor_bridge, warnings) = connect_mcp_servers(
            &config.mcp,
            PolicyProfile::Editor,
            tmp.path(),
            &cancel,
            tokio::time::Instant::now() + Duration::from_secs(10),
        )
        .await;
        assert!(warnings.is_empty(), "{warnings:?}");
        let editor = PolicyEngine::new(PolicyConfig {
            profile: PolicyProfile::Editor,
            ..PolicyConfig::scout(tmp.path().to_path_buf())
        })
        .expect("editor policy");
        assert!(editor_bridge.tool_entries(&editor).is_empty());
        server.stop().await;
    }

    /// Live smoke test for the no-auth Context7 streamable HTTP endpoint. Ignored by default so the
    /// normal suite stays offline; run explicitly with `cargo test -p workbee-broker --lib
    /// live_context7_read_only_tool_call -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "live network call to https://mcp.context7.com/mcp"]
    async fn live_context7_read_only_tool_call() {
        let mut config = McpConfig::default();
        let mut entry = McpServerConfig::http("https://mcp.context7.com/mcp");
        entry
            .tools
            .insert("resolve-library-id".to_string(), McpToolKind::ReadOnly);
        entry.connect_timeout_secs = 20;
        config.servers.insert("context7".to_string(), entry);

        let tmp = tempfile::tempdir().expect("tmp");
        let cancel = CancellationToken::new();
        let (bridge, warnings) = connect_mcp_servers(
            &config,
            PolicyProfile::Scout,
            tmp.path(),
            &cancel,
            tokio::time::Instant::now() + Duration::from_secs(30),
        )
        .await;
        assert!(warnings.is_empty(), "{warnings:?}");
        let policy =
            PolicyEngine::new(PolicyConfig::scout(tmp.path().to_path_buf())).expect("scout policy");
        let names: Vec<String> = bridge
            .tool_entries(&policy)
            .into_iter()
            .map(|entry| entry.qualified_name)
            .collect();
        println!("listed tools: {names:?}");
        assert!(
            names
                .iter()
                .any(|name| name == "mcp.context7.resolve_library_id"),
            "{names:?}"
        );
        let result = bridge
            .call_tool(
                &policy,
                "context7",
                "resolve_library_id",
                json!({"query": "How to use the Tokio async runtime", "libraryName": "tokio"}),
            )
            .await
            .expect("read-only resolve-library-id call");
        let rendered = serde_json::to_string_pretty(&result).expect("render result");
        println!("tool result: {rendered}");
        assert!(rendered.to_lowercase().contains("tokio"), "{rendered}");
    }

    #[test]
    fn budget_warning_thresholds_prefer_the_smaller_time_share() {
        // A 90-minute session: 15% would be 810s, so the 180s cap wins.
        assert_eq!(
            AgentSession::wall_clock_warning_threshold(5400),
            Duration::from_secs(180)
        );
        // 15% of 1200s is exactly the cap.
        assert_eq!(
            AgentSession::wall_clock_warning_threshold(1200),
            Duration::from_secs(180)
        );
        // Shorter sessions keep the share, so the reminder still precedes the deadline.
        assert_eq!(
            AgentSession::wall_clock_warning_threshold(600),
            Duration::from_secs(90)
        );
        assert_eq!(
            AgentSession::wall_clock_warning_threshold(20),
            Duration::from_secs(3)
        );
        assert_eq!(
            AgentSession::wall_clock_warning_threshold(5),
            Duration::from_millis(750),
            "a short budget keeps its sub-second share instead of rounding to zero"
        );
        assert_eq!(
            AgentSession::wall_clock_warning_threshold(u64::MAX),
            Duration::from_secs(180),
            "the cap holds for any budget without overflowing"
        );
    }

    #[test]
    fn step_budget_warning_window_is_ten_percent_with_a_three_step_floor() {
        assert_eq!(
            AgentSession::step_budget_warning_window(StepLimit::Unlimited),
            None,
            "an unlimited session has no step threshold to warn about"
        );
        assert_eq!(
            AgentSession::step_budget_warning_window(StepLimit::Bounded(40)),
            Some(4)
        );
        assert_eq!(
            AgentSession::step_budget_warning_window(StepLimit::Bounded(30)),
            Some(3)
        );
        assert_eq!(
            AgentSession::step_budget_warning_window(StepLimit::Bounded(4)),
            Some(3),
            "10% of four rounds to zero, so the floor keeps the reminder reachable"
        );
        assert_eq!(
            AgentSession::step_budget_warning_window(StepLimit::Bounded(u32::MAX)),
            Some(429_496_729),
            "a huge ceiling must not saturate the share"
        );
    }
}
