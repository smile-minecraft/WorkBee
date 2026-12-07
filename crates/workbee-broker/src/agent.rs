//! Controlled Agent Loop session runner.
//!
//! The model only sees the fixed `search_tools` / `execute_code` meta-tools. Every tool call is
//! validated by `workbee-core` policy, optionally served from the broker's RAM-only read cache,
//! and executed through `workbee-codemode` plus the OS sandbox. Every terminal state writes a v1
//! telemetry record and, when configured, a v1 transcript.

use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use workbee_codemode::host::{
    EditOperation, FindSymbolsRequest, GetOutlineRequest, GitDiffRequest, GitLogRequest,
    OutlineLanguage, ReadFilesRequest, parse_outline, split_patch_sections, validate_git_revision,
};
use workbee_codemode::{
    ApplyPatchRequest, CodeModeEngine, CodeModeError, DeleteFileRequest, EditFileRequest,
    ExecuteCodeRequest, HostFuture, HostTools, ListFilesRequest, McpBridge, McpServerStdioConfig,
    MoveFileRequest, PublishPrRequest, ReadFileRequest, ReadSkillRequest, ReadSpillRequest,
    RunPresetRequest, SearchTextRequest, SearchToolsRequest, WriteFileRequest,
};
use workbee_core::llm_config::auto_prompt_cache_key;
use workbee_core::prompt::{frozen_repo_summary, prefix_wire_bytes};
use workbee_core::{
    CacheMetrics, CodeModeMetrics, CompactionConfig, CompactionMode, DynamicTaskPrompt,
    FrozenPrefix, GuardrailMetrics, LoadedRules, MCP_BASE_ENV, McpConfig, NoOpDecision, NoOpGuard,
    PolicyConfig, PolicyEngine, PolicyProfile, PrefixCheckResult, PrefixHashGuard, PresetAllowlist,
    PresetsConfig, RulesSource, RunTelemetry, SessionSpillGuard, SpillOutcome, StepLimit,
    StopReason, TelemetryWriter, TokenMetrics, TranscriptEntry, TranscriptRole, TranscriptWriter,
    WorkbeeConfig, error_fingerprint, estimate_tokens, format_blake3_hash, generate_run_id,
    load_explicit_skills, load_project_rules, truncate_to_tokens,
};
use workbee_sandbox::{
    DEFAULT_MAX_OUTPUT_BYTES, PresetRequest, SandboxConfig as SandboxRunnerConfig, SandboxRunner,
};

use crate::cache::{
    CacheEntry, CacheKey, FileKey, FileStamp, ReadCache, SnapshotStamp, snapshot_stamp,
};
use crate::error::BrokerError;
use crate::llm::{
    ApiKeyProvider, ChatCompletion, ChatMessage, LlmClient, LlmClientConfig, LlmError, LlmUsage,
    PromptCacheKeyMode, SourceApiKeyProvider, ToolCall, ToolChoice,
};
use crate::protocol::{
    AgentProgress, AgentThought, Event, EventFrame, MAX_PREVIEW_CHARS, SessionOutcome,
    SessionTelemetrySummary, TokenUsageUpdate, ToolCallFinished, ToolCallOutcome, ToolCallStarted,
    truncate_preview,
};
use crate::scheduler::Scheduler;
use crate::session::{SessionMeter, SessionRunner, SessionTask};
use crate::worktree::{GitCheckoutState, completed_commit, head_sha, inspect_git_checkout};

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
}

impl AgentLoopConfig {
    /// Builds a config from loaded WorkBee configuration and its resolved data directory.
    pub fn new(workbee: WorkbeeConfig, storage: workbee_core::StorageLayout) -> Self {
        Self {
            llm: None,
            workbee,
            storage,
            home_dir: env::var_os("HOME").map(PathBuf::from),
        }
    }

    /// Overrides the LLM client configuration (used by tests pointing at a local mock server).
    pub fn with_llm(mut self, llm: LlmClientConfig) -> Self {
        self.llm = Some(llm);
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
}

impl AgentLoopRunner {
    /// Creates a runner sharing the broker's scheduler, read cache, and event channel.
    pub fn new(
        config: AgentLoopConfig,
        scheduler: Arc<Scheduler>,
        cache: Arc<ReadCache>,
        events: broadcast::Sender<EventFrame>,
    ) -> Self {
        Self {
            config,
            scheduler,
            cache,
            events,
            keys: None,
            key_cache: std::sync::Mutex::default(),
            http: std::sync::OnceLock::new(),
        }
    }

    /// Creates a runner with an explicit [`ApiKeyProvider`] (tests use this to avoid env mutation).
    pub fn with_api_key_provider(
        config: AgentLoopConfig,
        scheduler: Arc<Scheduler>,
        cache: Arc<ReadCache>,
        events: broadcast::Sender<EventFrame>,
        keys: Arc<dyn ApiKeyProvider>,
    ) -> Self {
        Self {
            config,
            scheduler,
            cache,
            events,
            keys: Some(keys),
            key_cache: std::sync::Mutex::default(),
            http: std::sync::OnceLock::new(),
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

        let temp_root = self.config.storage.data_dir().join("session-tmp");
        std::fs::create_dir_all(&temp_root).map_err(|source| AgentError::Io {
            path: temp_root.clone(),
            source,
        })?;
        let temp_dir = temp_root.join(&task.session_id);
        std::fs::create_dir_all(&temp_dir).map_err(|source| AgentError::Io {
            path: temp_dir.clone(),
            source,
        })?;
        let _temp_guard = DirectoryGuard(temp_dir.clone());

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
                temp_dir,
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
                    },
                });
            }
        };

        for warning in std::mem::take(&mut session.mcp_warnings) {
            session.emit(0, "mcp", &warning, None);
        }

        let wrapup_timer = (reserve_secs > 0).then(|| {
            let wrapup = Arc::clone(&session.wrapup);
            tokio::spawn(async move {
                let at = deadline - Duration::from_secs(reserve_secs);
                tokio::time::sleep_until(at).await;
                wrapup.request();
            })
        });
        let stall_watchdog = self.spawn_stall_watchdog(&session);
        // Cloned out of the session: the select below also borrows it mutably for the loop.
        let stalled = Arc::clone(&session.stalled);

        let decision = tokio::select! {
            biased;
            _ = cancel.cancelled() => LoopDecision {
                stop_reason: if stalled.load(Ordering::SeqCst) {
                    StopReason::Stalled
                } else {
                    StopReason::Cancelled
                },
                summary: "session cancelled by broker".to_string(),
            },
            _ = tokio::time::sleep_until(deadline) => {
                cancel.cancel();
                LoopDecision {
                    stop_reason: StopReason::Timeout,
                    summary: format!("session exceeded {timeout_secs}s wall-clock budget"),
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

        session
            .finish(
                started_at,
                decision.stop_reason,
                decision.summary,
                temp_root,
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

    /// Writes a minimal, valid v1 record when a run fails before the loop can start.
    ///
    /// The frozen prefix was never assembled, so the record carries the deterministic default
    /// prefix hash and zeroed counters rather than fabricating observed values.
    fn write_failure_telemetry(
        &self,
        task: &SessionTask,
        started_at: &DateTime<Utc>,
        stop_reason: StopReason,
        summary: &str,
    ) -> Result<(), AgentError> {
        let ended_at = Utc::now();
        let empty_rules = LoadedRules {
            source: RulesSource::None,
            path: None,
            content: String::new(),
            content_hash: format_blake3_hash(b""),
            estimated_tokens: 0,
            truncated: false,
            warnings: Vec::new(),
        };
        let default_prefix = FrozenPrefix::assemble_default(&empty_rules, "");
        let prefix_hash = PrefixHashGuard::new(&default_prefix)
            .expected_hash()
            .to_string();
        let telemetry = RunTelemetry {
            schema_version: workbee_core::SCHEMA_VERSION,
            run_id: generate_run_id(),
            session_id: task.session_id.clone(),
            project_id: task.project_id.clone(),
            work_id: task.work_id.clone(),
            project_root: task.repo_root.to_string_lossy().into_owned(),
            worktree_path: task
                .worktree_path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            branch_name: task.branch_name.clone(),
            base_commit: task.base_commit.clone(),
            completed_commit: task
                .worktree_path
                .as_deref()
                .and_then(|path| completed_commit(path, task.base_commit.as_deref())),
            tags: task.tags.clone(),
            harness: "workbee".to_string(),
            harness_version: env!("CARGO_PKG_VERSION").to_string(),
            model: self
                .config
                .endpoint_for(task.limits.profile, task.model.as_deref())
                .map(|endpoint| endpoint.model)
                .unwrap_or_else(|| task.model.clone().unwrap_or_default()),
            profile: task.limits.profile,
            prompt_prefix_hash: prefix_hash,
            started_at: *started_at,
            ended_at,
            duration_ms: (ended_at - *started_at).num_milliseconds().max(0) as u64,
            stop_reason,
            steps: 0,
            max_steps: task.limits.max_steps,
            tokens: TokenMetrics::default(),
            cache: CacheMetrics::default(),
            code_mode: CodeModeMetrics::default(),
            guardrails: GuardrailMetrics {
                policy_denies: u32::from(stop_reason == StopReason::PolicyDenied),
                ..GuardrailMetrics::default()
            },
        };
        telemetry.validate()?;
        let retention = self.config.storage.retention();
        TelemetryWriter::new(
            self.config.storage.data_dir().join("telemetry.jsonl"),
            retention,
        )
        .append(&telemetry)?;
        let transcript = vec![transcript_entry(
            &task.session_id,
            &telemetry.run_id,
            task.work_id.as_deref(),
            0,
            TranscriptRole::System,
            None,
            format!("session failed before the agent loop started: {summary}"),
        )];
        TranscriptWriter::new(
            self.config.storage.transcripts_dir(),
            retention.transcripts_mode,
        )
        .write_session(&task.session_id, stop_reason, &transcript)?;
        Ok(())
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

        let rules = load_project_rules(&repo_root, &self.config.workbee.rules)?;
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
        let prefix = FrozenPrefix::assemble_with_append(
            &rules,
            &repo_summary,
            self.config.workbee.rules.system_prompt_append.as_deref(),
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
            extra_instructions: task.system_prompt_append.clone(),
            head_sha: head,
            objective: task.prompt.clone(),
            acceptance: task.acceptance.clone(),
        };

        let policy = Arc::new(PolicyEngine::new(PolicyConfig {
            profile: task.limits.profile,
            worktree_root: workspace.clone(),
            scope_paths: task.scope_paths.clone(),
            session_temp_dir: Some(temp_dir.clone()),
            allow_in_place: true,
            allow_network: self.config.workbee.permissions.allow_network,
            presets: self.config.workbee.presets.clone(),
            mcp_allowlist: if task.limits.profile == PolicyProfile::Editor {
                self.config.workbee.mcp.editor_allowlist()
            } else {
                std::collections::BTreeSet::new()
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
        })?);
        let build_cache_dir = if task.limits.profile == PolicyProfile::Editor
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
                profile: task.limits.profile,
                workspace_root: workspace.clone(),
                session_tmp_dir: (task.limits.profile != PolicyProfile::Scout).then_some(temp_dir),
                build_cache_dir,
                presets: self.config.workbee.presets.clone(),
                require_network_isolation: false,
                allow_network: self.config.workbee.permissions.allow_network,
                linux_limits: workbee_sandbox::LinuxResourceLimits::default(),
                sensitive: policy.sensitive_policy().clone(),
            })
            .map_err(|err| AgentError::Sandbox(err.to_string()))?,
        );

        let published_pr = Arc::new(std::sync::Mutex::new(None));
        let session_spills_dir = self.config.storage.spills_dir().join(&task.session_id);
        // `tools.publishPr` is permitted for any `editor` session running inside a git repository
        // (isolated worktree, reused linked worktree, or feature-branch checkout).
        let can_publish_pr = task.limits.profile == PolicyProfile::Editor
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
        let llm = LlmClient::with_api_key_provider_and_http(llm_config, keys, http)?;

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
                user_message,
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
            registry_fingerprint,
            cache: Arc::clone(&self.cache),
            cache_rejections,
            scheduler: Arc::clone(&self.scheduler),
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
            tokens: LlmUsage::default(),
            noop: NoOpGuard::new(self.config.workbee.guardrails.noop_threshold),
            breaker: workbee_core::LoopBreaker::new(
                self.config.workbee.guardrails.loop_breaker_threshold,
            ),
            policy_denies: 0,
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
            wrapup_hinted: false,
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
    /// Profile plus the MCP tools this session can call; scopes cached `search_tools` results.
    registry_fingerprint: String,
    cache: Arc<ReadCache>,
    /// Read-cache inserts this session attempted but the byte budget or per-file ceiling
    /// rejected.
    cache_rejections: Arc<AtomicU64>,
    scheduler: Arc<Scheduler>,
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
    tokens: LlmUsage,
    noop: NoOpGuard,
    breaker: workbee_core::LoopBreaker,
    policy_denies: u32,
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
    summary_tools_omitted: bool,
    /// `true` once the proactive wrap-up hint was attached to a tool result.
    wrapup_hinted: bool,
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

/// One-shot latch raised by the wall-clock wrap-up timer.
#[derive(Debug, Default)]
struct WrapupSignal {
    requested: AtomicBool,
}

impl WrapupSignal {
    fn request(&self) {
        self.requested.store(true, Ordering::SeqCst);
    }

    /// Returns `true` exactly once after [`Self::request`].
    fn take(&self) -> bool {
        self.requested.swap(false, Ordering::SeqCst)
    }
}

/// Marker prefix of a tool result the pruning layer replaced with a stub.
const PRUNED_TOOL_MARKER: &str = "[pruned tool output]";
/// Tool results below this estimated size are never pruned.
const PRUNE_MIN_TOKENS: usize = 256;
/// Marker prefix of the hand-off summary a compaction leaves in the conversation.
const HANDOFF_MARKER: &str = "[CONTEXT_HANDOFF]";
/// Consecutive compactions that each reclaimed less than `min_reclaim_ratio` before the session
/// gives the context up as exhausted.
const INEFFECTIVE_COMPACTION_LIMIT: u32 = 2;
/// Budget for one model-written hand-off summary.
const HANDOFF_SUMMARY_TIMEOUT_SECS: u64 = 60;
/// Most characters of the deterministic summary sent to the model as source material.
const HANDOFF_SOURCE_MAX_CHARS: usize = 24_000;
/// Longest hand-off summary kept in the conversation.
const HANDOFF_MAX_TOKENS: usize = 2_400;
/// Final report turn requested once the context can no longer be compacted safely.
const CONTEXT_EXHAUSTED_PROMPT: &str = "The context window is exhausted and can no longer be \
     compacted safely. Do not call tools; output a concise hand-off report of what was done, what \
     is verified, and what remains.";

/// Three-layer compaction thresholds resolved for one context ceiling.
#[derive(Debug, Clone, Copy)]
struct CompactionCeilings {
    /// Layers enabled for this session.
    mode: CompactionMode,
    /// Fill at which stale tool output is pruned.
    prune_at: u64,
    /// Fill at which older turns are folded into a hand-off summary.
    compact_at: u64,
    /// Most recent turns kept verbatim.
    keep_recent_turns: usize,
    /// Token budget of the verbatim tail.
    tail_budget: u64,
    /// Reclaim below which one compaction counts as ineffective.
    min_reclaim_tokens: u64,
}

impl CompactionCeilings {
    /// Resolves the configured ratios against the session's effective context ceiling.
    fn new(config: &CompactionConfig, ceiling: usize) -> Self {
        let tokens_at = |ratio: f64| config.tokens_at(ceiling, ratio);
        Self {
            mode: config.mode,
            prune_at: tokens_at(config.prune_trigger_ratio),
            compact_at: tokens_at(config.compact_trigger_ratio),
            keep_recent_turns: config.keep_recent_turns.max(1),
            tail_budget: tokens_at(config.tail_budget_ratio),
            min_reclaim_tokens: tokens_at(config.min_reclaim_ratio),
        }
    }
}

/// Provider-anchored context measurement for one session.
///
/// `tokens` is the provider's own input count for the prompt of the last request; only messages
/// appended after `verified_through` are estimated incrementally. A provider that reports no
/// usage leaves the previous anchor in place.
#[derive(Debug, Clone, Copy)]
struct ContextCalibration {
    /// Number of messages covered by `tokens` (the prompt of the last request).
    verified_through: usize,
    /// Provider-counted input tokens for that prompt.
    tokens: u64,
}

/// Rebuilt cacheable prefix left behind by a compaction.
#[derive(Debug, Clone)]
struct CacheBreakpoint {
    /// Messages before this index form the stable prefix shared with the next requests.
    stable_through: usize,
}

/// What one pruning pass freed.
#[derive(Debug, Default, Clone, Copy)]
struct PruneOutcome {
    /// Estimated tokens freed in total.
    total: usize,
    /// Part of `total` the last provider count already covers, so the calibration can be rebased
    /// without double counting.
    in_baseline: usize,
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
}

#[derive(Debug)]
struct SessionCompletion {
    outcome: SessionOutcome,
}

impl AgentSession {
    async fn loop_until_stop(&mut self) -> Result<LoopDecision, AgentError> {
        let mut steps = 0u32;
        loop {
            if self.cancel.is_cancelled() {
                return Ok(self.cancelled_decision("session cancelled"));
            }

            self.check_prefix();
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

            if completion.tool_calls.is_empty() {
                let stop_reason = self.summary_requested.unwrap_or(StopReason::Completed);
                return Ok(LoopDecision {
                    stop_reason,
                    summary: if completion.content.trim().is_empty() {
                        "session completed without a final summary".to_string()
                    } else {
                        completion.content
                    },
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
                        if let workbee_core::LoopBreakerDecision::Trip { .. } = decision {
                            self.emit(steps, "loop_breaker", "identical error repeated", None);
                            return Ok(LoopDecision {
                                stop_reason: StopReason::LoopBreaker,
                                summary: format!("repeated tool error: {message}"),
                            });
                        }
                    }
                }
            }
        }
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
        } else if self.wrapup.take() {
            (
                StopReason::Timeout,
                "wrapup",
                "The wall-clock budget is nearly exhausted. Do not call tools; output a concise summary of what was done, what is verified, and what remains.",
                "wall-clock wrap-up; summary requested",
            )
        } else {
            return;
        };
        self.summary_requested = Some(reason);
        self.messages.push(ChatMessage::User {
            content: prompt.to_string(),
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

    /// Streams one turn, keeping the frozen tool schema on the summary turn.
    ///
    /// The summary turn first sends the session's real tool schema together with
    /// `tool_choice: "none"`, which keeps the provider's prompt cache valid and every message
    /// history shape intact. Only when the provider rejects that combination (a 4xx) does the
    /// loop fall back to a request without any `tools` field.
    async fn stream_turn(&mut self, steps: u32) -> Result<ChatCompletion, AgentError> {
        let summary = self.summary_requested.is_some();
        loop {
            let omit_tools = summary && self.summary_tools_omitted;
            // The schema is frozen per session, so borrow it instead of cloning it every turn.
            let tools: &[Value] = if omit_tools { &[] } else { &self.tools };
            let tool_choice = (summary && !omit_tools).then_some(ToolChoice::None);
            let activity = Arc::clone(&self.activity);
            let _permit = self.scheduler_io_permit().await?;
            let result = self
                .llm
                .stream_chat_with(
                    &self.messages,
                    tools,
                    tool_choice,
                    &self.io_cancel,
                    Some(&move || activity.touch()),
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

    /// Number of trailing steps that earn a proactive wrap-up hint (`max(3, 15%)`).
    fn wrapup_window(limit: StepLimit) -> Option<u32> {
        match limit {
            StepLimit::Unlimited => None,
            StepLimit::Bounded(bound) => Some(bound.saturating_mul(15).div_euclid(100).max(3)),
        }
    }

    /// Returns the one-shot wrap-up hint once the remaining step budget is nearly spent.
    fn take_wrapup_hint(&mut self) -> Option<String> {
        if self.wrapup_hinted || self.summary_requested.is_some() {
            return None;
        }
        let limit = self.step_limit();
        let window = Self::wrapup_window(limit)?;
        let remaining = limit.remaining(self.meter.steps())?;
        if remaining > window {
            return None;
        }
        self.wrapup_hinted = true;
        Some(format!(
            "\n\n[workbee] {remaining} tool step(s) remain before the hard step ceiling. Start wrapping up: finish the current change, run only the verification you still need, then summarize progress and remaining work."
        ))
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
            };
        }
        LoopDecision {
            stop_reason: StopReason::Cancelled,
            summary: summary.to_string(),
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
        });
        let token = self.cancel.child_token();
        let attempt = tokio::time::timeout(
            Duration::from_secs(STALL_WRAPUP_TIMEOUT_SECS),
            self.llm
                .stream_chat_with(&self.messages, &[], None, &token, None),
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
        }
    }

    async fn scheduler_io_permit(&self) -> Result<crate::scheduler::IoPermit, AgentError> {
        Ok(self.scheduler.acquire_io().await?)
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

    /// Applies the three layers of context compaction before a turn is sent.
    ///
    /// Layer 1 (`prune_trigger_ratio`) replaces stale tool output with stubs, which frees the most
    /// space per prefix invalidation and postpones the full compaction. Layer 2
    /// (`compact_trigger_ratio`) folds the older turns into one structured hand-off summary -
    /// written by the model when `[compaction].mode` allows it, and by the deterministic
    /// summarizer otherwise or when that request fails. Layer 3 rebuilds the cacheable prefix with
    /// the hand-off directly behind the frozen system turn and the task tail.
    ///
    /// Fill is measured from the provider's own count for the previous turn plus an incremental
    /// estimate, so a conversation written in another script is not misjudged by `bytes / 4`.
    async fn compact_context(&mut self) -> Result<(), AgentError> {
        if self.summary_requested.is_some() || self.context_exhausted.is_some() {
            return Ok(());
        }
        let ceils = self.compaction;
        if self.context_fill_tokens() < ceils.prune_at {
            return Ok(());
        }

        // Layer 1: prune stale tool output first; it only touches the oldest messages, so the
        // prefix up to the first pruned result stays cached. `llm_summary` deliberately skips it.
        if ceils.mode != CompactionMode::LlmSummary {
            let pruned = self.prune_stale_tool_results();
            if pruned.total > 0 {
                if let Some(calibration) = self.calibration.as_mut() {
                    calibration.tokens =
                        calibration.tokens.saturating_sub(pruned.in_baseline as u64);
                }
                self.emit(
                    self.meter.steps(),
                    "prune",
                    &format!(
                        "stale tool output pruned (~{} tokens); fill is ~{} of {}",
                        pruned.total,
                        self.context_fill_tokens(),
                        self.task.limits.max_context_tokens
                    ),
                    None,
                );
            }
        }
        if self.context_fill_tokens() < ceils.compact_at {
            return Ok(());
        }

        if self.max_compactions != 0 && self.compaction_count >= self.max_compactions {
            self.mark_context_exhausted(format!(
                "max_compactions = {} reached while the context stayed above the compaction trigger",
                self.max_compactions
            ));
            return Ok(());
        }

        let Some(system) = self.messages.first().cloned() else {
            return Err(AgentError::Internal(
                "chat message list is empty".to_string(),
            ));
        };
        let task_tail = self.messages.get(1).cloned();

        // Everything that borrows the message list is resolved in this block, because the
        // hand-off summary request below needs the session mutably.
        let (digest, rules_summary, kept_tail) = {
            // Group messages[2..] into atomic turn units so an Assistant message with tool_calls
            // is never separated from its matching Tool responses.
            let groups = group_conversation_turns(&self.messages[2..]);
            if groups.is_empty() {
                return Ok(());
            }

            // Keep the newest turns that fit the tail budget, bounded by `keep_recent_turns`, and
            // always drop at least one group so a compaction always frees something.
            let mut keep_groups = 0usize;
            let mut tail_tokens = 0u64;
            for group in groups.iter().rev() {
                if keep_groups >= ceils.keep_recent_turns
                    || keep_groups >= groups.len().saturating_sub(1)
                {
                    break;
                }
                let group_tokens: u64 = group
                    .iter()
                    .copied()
                    .map(|message| estimate_message_tokens(message) as u64)
                    .sum();
                if keep_groups > 0 && tail_tokens.saturating_add(group_tokens) > ceils.tail_budget {
                    break;
                }
                tail_tokens = tail_tokens.saturating_add(group_tokens);
                keep_groups += 1;
            }

            let split_at = groups.len().saturating_sub(keep_groups);
            let dropped: Vec<&ChatMessage> = groups[..split_at]
                .iter()
                .flat_map(|group| group.iter())
                .copied()
                .collect();
            if dropped.is_empty() {
                return Ok(());
            }
            let digest = format_blake3_hash(serde_json::to_string(&dropped)?.as_bytes());
            let rules_summary = build_handoff_summary(&dropped, &digest, &self.task.prompt);
            let kept_tail: Vec<ChatMessage> = groups[split_at..]
                .iter()
                .flat_map(|group| group.iter())
                .map(|message| (*message).clone())
                .collect();
            (digest, rules_summary, kept_tail)
        };

        let (summary, source) = match ceils.mode {
            CompactionMode::Heuristic => (rules_summary, "rules"),
            CompactionMode::Hybrid | CompactionMode::LlmSummary => {
                match self.handoff_summary_from_llm(&rules_summary, &digest).await {
                    Some(summary) => (summary, "llm"),
                    None => (rules_summary, "rules"),
                }
            }
        };

        let before = self.raw_context_tokens();
        let mut compacted = vec![system];
        if let Some(task_tail) = task_tail {
            compacted.push(task_tail);
        }
        compacted.push(ChatMessage::User {
            content: summary.clone(),
        });
        compacted.extend(kept_tail);
        self.messages = compacted;
        // A rebuild reorders history, so the provider's next count becomes the new baseline.
        self.calibration = None;
        self.compaction_count = self.compaction_count.saturating_add(1);

        let after = self.raw_context_tokens();
        let reclaimed = before.saturating_sub(after);
        if reclaimed < ceils.min_reclaim_tokens {
            self.ineffective_compactions = self.ineffective_compactions.saturating_add(1);
            if self.ineffective_compactions >= INEFFECTIVE_COMPACTION_LIMIT {
                self.mark_context_exhausted(format!(
                    "{} consecutive compactions reclaimed less than {} tokens each",
                    self.ineffective_compactions, ceils.min_reclaim_tokens
                ));
            }
        } else {
            self.ineffective_compactions = 0;
        }

        // Layer 3: the frozen system turn and the task tail stay byte-identical and the hand-off
        // sits right behind them, so the transports' cache breakpoints land on the rebuilt prefix
        // instead of the dropped history.
        self.mark_cache_breakpoint();

        self.transcript.push(transcript_entry(
            &self.task.session_id,
            &self.run_id,
            self.task.work_id.as_deref(),
            self.meter.steps(),
            TranscriptRole::User,
            None,
            summary,
        ));
        self.emit(
            self.meter.steps(),
            "compaction",
            &format!(
                "context compacted ({source} hand-off #{}, reclaimed ~{reclaimed} tokens)",
                self.compaction_count
            ),
            None,
        );
        Ok(())
    }

    /// Replaces stale, bulky tool results with compact stubs and reports the tokens freed.
    ///
    /// Only tool results older than the `keep_recent_turns` window (and outside the rebuilt cache
    /// prefix) are touched. The stub keeps the facts the model needs to avoid re-reading: the tool
    /// name, file paths with line ranges, and the spill id holding the full output.
    fn prune_stale_tool_results(&mut self) -> PruneOutcome {
        let keeps = self.compaction.keep_recent_turns;
        let groups = group_conversation_turns(&self.messages[2..]);
        let mut split_at = 2 + groups[..groups.len().saturating_sub(keeps)]
            .iter()
            .map(|group| group.len())
            .sum::<usize>();
        if let Some(breakpoint) = &self.cache_breakpoint {
            split_at = split_at.max(breakpoint.stable_through.min(self.messages.len()));
        }
        let verified_through = self
            .calibration
            .map(|calibration| calibration.verified_through)
            .unwrap_or_default();
        let mut tool_names: BTreeMap<String, String> = BTreeMap::new();
        for message in &self.messages[..split_at] {
            if let ChatMessage::Assistant { tool_calls, .. } = message {
                for call in tool_calls {
                    tool_names.insert(call.id.clone(), call.function.name.clone());
                }
            }
        }

        let mut outcome = PruneOutcome::default();
        for (index, message) in self.messages.iter_mut().enumerate().take(split_at).skip(2) {
            let ChatMessage::Tool {
                content,
                tool_call_id,
            } = message
            else {
                continue;
            };
            if content.starts_with(PRUNED_TOOL_MARKER) {
                continue;
            }
            let tokens = estimate_tokens(content);
            if tokens < PRUNE_MIN_TOKENS {
                continue;
            }
            let stub = pruned_tool_stub(tool_names.get(tool_call_id).map(String::as_str), content);
            let freed = tokens.saturating_sub(estimate_tokens(&stub));
            outcome.total = outcome.total.saturating_add(freed);
            if index < verified_through {
                outcome.in_baseline = outcome.in_baseline.saturating_add(freed);
            }
            *content = stub;
        }
        outcome
    }

    /// Asks the model to rewrite the deterministic hand-off into its structured form.
    ///
    /// The request reuses the session's frozen system turn and sends only the bounded
    /// deterministic summary as source material, so the compaction call itself cannot overflow the
    /// window. Any failure, timeout, or empty answer returns `None` and the loop keeps the
    /// deterministic summary.
    async fn handoff_summary_from_llm(
        &mut self,
        rules_summary: &str,
        digest: &str,
    ) -> Option<String> {
        let system = self.messages.first().cloned()?;
        let request = vec![
            system,
            ChatMessage::User {
                content: handoff_summary_prompt(rules_summary, digest),
            },
        ];
        let _permit = self.scheduler_io_permit().await.ok()?;
        let activity = Arc::clone(&self.activity);
        let timeout = Duration::from_secs(HANDOFF_SUMMARY_TIMEOUT_SECS);
        let outcome = tokio::time::timeout(
            timeout,
            self.llm.stream_chat_with(
                &request,
                &[],
                None,
                &self.io_cancel,
                Some(&move || activity.touch()),
            ),
        )
        .await;
        let completion = match outcome {
            Ok(Ok(completion)) => completion,
            Ok(Err(err)) => {
                self.emit(
                    self.meter.steps(),
                    "compaction",
                    &format!("hand-off summary failed ({err}); using the deterministic summary"),
                    None,
                );
                return None;
            }
            Err(_) => {
                self.emit(
                    self.meter.steps(),
                    "compaction",
                    &format!(
                        "hand-off summary timed out after {}s; using the deterministic summary",
                        timeout.as_secs()
                    ),
                    None,
                );
                return None;
            }
        };
        self.activity.touch();
        // The hand-off request is real spend, so its usage joins the session totals.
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

        let text = completion.content.trim();
        if text.is_empty() {
            self.emit(
                self.meter.steps(),
                "compaction",
                "hand-off summary came back empty; using the deterministic summary",
                None,
            );
            return None;
        }
        let (capped, truncated) = truncate_to_tokens(text, HANDOFF_MAX_TOKENS);
        if truncated {
            self.emit(
                self.meter.steps(),
                "compaction",
                "hand-off summary truncated to its token budget",
                None,
            );
        }
        Some(format!(
            "{HANDOFF_MARKER} source=llm digest={digest}\n{capped}"
        ))
    }

    /// Records the compacted prefix as the cacheable boundary the next requests continue from.
    ///
    /// The hand-off summary sits directly behind the frozen system turn and the task tail, so the
    /// longest common prefix of every later request covers it and the transports that inject
    /// `cache_control` breakpoints keep that rebuilt prefix warm instead of the dropped history.
    /// The boundary also shields the prefix from the pruning layer.
    fn mark_cache_breakpoint(&mut self) {
        let stable_through = self
            .messages
            .iter()
            .position(|message| {
                matches!(message, ChatMessage::User { content } if content.starts_with(HANDOFF_MARKER))
            })
            .map(|index| index + 1)
            .unwrap_or(self.messages.len());
        let digest = format_blake3_hash(
            serde_json::to_string(&self.messages[..stable_through])
                .unwrap_or_default()
                .as_bytes(),
        );
        self.cache_breakpoint = Some(CacheBreakpoint { stable_through });
        self.emit(
            self.meter.steps(),
            "cache_breakpoint",
            &format!(
                "compacted prefix marked as the cache breakpoint ({stable_through} messages, {digest})"
            ),
            None,
        );
    }

    /// Closes the context question for this session: one final report turn is requested and the
    /// loop then ends with [`StopReason::ContextExhausted`] instead of a provider HTTP 400.
    fn mark_context_exhausted(&mut self, reason: String) {
        if self.context_exhausted.is_some() {
            return;
        }
        self.emit(
            self.meter.steps(),
            "context_exhausted",
            &reason,
            Some(StopReason::ContextExhausted),
        );
        self.context_exhausted = Some(reason);
        if self.summary_requested.is_none() {
            self.summary_requested = Some(StopReason::ContextExhausted);
            self.messages.push(ChatMessage::User {
                content: CONTEXT_EXHAUSTED_PROMPT.to_string(),
            });
            self.transcript.push(transcript_entry(
                &self.task.session_id,
                &self.run_id,
                self.task.work_id.as_deref(),
                self.meter.steps(),
                TranscriptRole::User,
                None,
                CONTEXT_EXHAUSTED_PROMPT.to_string(),
            ));
        }
    }

    /// Anchors the context measurement on the provider's own count for the request it just
    /// answered. Only messages appended after this point are estimated incrementally.
    fn record_calibration(&mut self, completion: &ChatCompletion) {
        if completion.usage.input == 0 {
            return;
        }
        self.calibration = Some(ContextCalibration {
            verified_through: self.messages.len(),
            tokens: completion.usage.input,
        });
    }

    /// Current context fill: the provider's last count plus an estimate of what was appended
    /// since, or a pure estimate before the first count.
    fn context_fill_tokens(&self) -> u64 {
        match &self.calibration {
            Some(calibration) => {
                let start = calibration.verified_through.min(self.messages.len());
                calibration.tokens
                    + self.messages[start..]
                        .iter()
                        .map(|message| estimate_message_tokens(message) as u64)
                        .sum::<u64>()
            }
            None => self.raw_context_tokens(),
        }
    }

    /// Estimate of the whole message list, used before the first provider count and to measure
    /// what a compaction reclaimed with one consistent estimator.
    fn raw_context_tokens(&self) -> u64 {
        self.messages
            .iter()
            .map(|message| estimate_message_tokens(message) as u64)
            .sum()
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
        // The wrap-up nudge travels as its own user message instead of being appended to the tool
        // result: tool output is data the model parses (JSON, diffs, file contents), and appending
        // prose to it corrupts structured results.
        if let Some(hint) = self.take_wrapup_hint() {
            self.messages.push(ChatMessage::User {
                content: hint.clone(),
            });
            self.transcript.push(transcript_entry(
                &self.task.session_id,
                &self.run_id,
                self.task.work_id.as_deref(),
                self.meter.steps(),
                TranscriptRole::User,
                None,
                hint,
            ));
            self.emit(
                self.meter.steps(),
                "wrapup",
                "step budget nearly spent; wrap-up reminder sent",
                None,
            );
        }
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
                match self
                    .engine
                    .execute_code(
                        &request,
                        Some(&mut self.spill_guard),
                        self.io_cancel.clone(),
                    )
                    .await
                {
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

    async fn finish(
        self,
        started_at: DateTime<Utc>,
        stop_reason: StopReason,
        summary: String,
        temp_root: PathBuf,
    ) -> Result<SessionCompletion, AgentError> {
        self.mcp_bridge.shutdown().await;
        let ended_at = Utc::now();
        let duration_ms = (ended_at - started_at).num_milliseconds().max(0) as u64;
        let (hits, misses) = self.meter.cache_counts();
        let cache_rejections = self.cache_rejections.load(Ordering::Relaxed);
        let code_mode = self.engine.metrics();
        let retention = self.storage.retention().clone();
        let telemetry = RunTelemetry {
            schema_version: workbee_core::SCHEMA_VERSION,
            run_id: self.run_id.clone(),
            session_id: self.task.session_id.clone(),
            project_id: self.task.project_id.clone(),
            work_id: self.task.work_id.clone(),
            project_root: self.repo_root.to_string_lossy().into_owned(),
            worktree_path: self
                .task
                .worktree_path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            branch_name: self.task.branch_name.clone(),
            base_commit: self.task.base_commit.clone(),
            completed_commit: self
                .task
                .worktree_path
                .as_deref()
                .and_then(|path| completed_commit(path, self.task.base_commit.as_deref())),
            tags: self.task.tags.clone(),
            harness: "workbee".to_string(),
            harness_version: env!("CARGO_PKG_VERSION").to_string(),
            model: self.llm.config().model.clone(),
            profile: self.task.limits.profile,
            prompt_prefix_hash: self.prefix_guard.expected_hash().to_string(),
            started_at,
            ended_at,
            duration_ms,
            stop_reason,
            steps: self.meter.steps(),
            max_steps: self.task.limits.max_steps,
            tokens: TokenMetrics {
                input: self.tokens.input,
                cache_read: self.tokens.cache_read,
                cache_write: self.tokens.cache_write,
                output: self.tokens.output,
            },
            cache: CacheMetrics::new(
                self.tokens.input,
                self.tokens.cache_read,
                self.prefix_guard.drift_count(),
                hits,
                misses,
                cache_rejections,
            ),
            code_mode: CodeModeMetrics {
                output_spill_count: self
                    .spill_guard
                    .spill_count()
                    .max(code_mode.output_spill_count),
                ..code_mode
            },
            guardrails: GuardrailMetrics {
                policy_denies: self.policy_denies,
                loop_breaker_trips: self.breaker.trips(),
                compaction_count: self.compaction_count,
                exec_queue_wait_ms: self.meter.exec_queue_wait_ms(),
                ram_throttle_ms: self.meter.ram_throttle_ms(),
            },
        };
        telemetry.validate()?;

        let telemetry_path = self.storage.data_dir().join("telemetry.jsonl");
        TelemetryWriter::new(telemetry_path, &retention).append(&telemetry)?;
        TranscriptWriter::new(self.storage.transcripts_dir(), retention.transcripts_mode)
            .write_session(&self.task.session_id, stop_reason, &self.transcript)?;

        self.emit(
            self.meter.steps(),
            "finished",
            "session finalized",
            Some(stop_reason),
        );

        let pr_url = self.published_pr.lock().ok().and_then(|g| g.clone());
        let outcome = SessionOutcome {
            stop_reason,
            steps: self.meter.steps(),
            summary: Some(summary),
            telemetry_summary: Some(SessionTelemetrySummary {
                steps: self.meter.steps(),
                max_steps: self.task.limits.max_steps,
                duration_ms,
                exec_queue_wait_ms: self.meter.exec_queue_wait_ms(),
                ram_throttle_ms: self.meter.ram_throttle_ms(),
                broker_read_cache_hits: hits,
                broker_read_cache_misses: misses,
                tokens: TokenMetrics {
                    input: self.tokens.input,
                    cache_read: self.tokens.cache_read,
                    cache_write: self.tokens.cache_write,
                    output: self.tokens.output,
                },
            }),
            pr_url,
        };

        let session_dir = temp_root.join(&self.task.session_id);
        if session_dir.exists() {
            std::fs::remove_dir_all(&session_dir).map_err(|source| AgentError::Io {
                path: session_dir,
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

/// Timeout for one `tools.runPreset`: the configured ceiling, cut to what is left of the session.
fn preset_timeout(ceiling: Duration, session_deadline: tokio::time::Instant) -> Duration {
    ceiling
        .min(session_deadline.saturating_duration_since(tokio::time::Instant::now()))
        .max(Duration::from_secs(1))
}

/// Budget for the single summary attempt after a stall: the endpoint already proved unresponsive,
/// so it may not consume the rest of the session.
const STALL_WRAPUP_TIMEOUT_SECS: u64 = 30;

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
/// Each server runs in `workspace` with an environment rebuilt from scratch, so it never sees the
/// broker's LLM credentials.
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
            warnings.push(format!(
                "MCP server '{name}' skipped: session deadline reached"
            ));
            continue;
        }
        let stdio = McpServerStdioConfig {
            name: name.clone(),
            command: server.command.clone(),
            args: server.args.clone(),
            env: server.env.clone(),
            tool_kinds: server
                .tools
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
        let limit = (tokio::time::Instant::now()
            + Duration::from_secs(server.connect_timeout_secs))
        .min(deadline);
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            outcome = tokio::time::timeout_at(limit, bridge.connect_stdio(stdio)) => outcome,
        };
        match outcome {
            Ok(Ok(())) => {}
            Ok(Err(err)) => warnings.push(format!("MCP server '{name}' skipped: {err}")),
            Err(_) => warnings.push(format!(
                "MCP server '{name}' skipped: not ready within {}s",
                server.connect_timeout_secs
            )),
        }
    }
    (bridge, warnings)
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

/// Removes a per-session temp directory when the run ends, even on cancellation.
#[derive(Debug)]
struct DirectoryGuard(PathBuf);

impl Drop for DirectoryGuard {
    fn drop(&mut self) {
        if self.0.exists() {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// Estimates tokens for a single chat message.
fn estimate_message_tokens(message: &ChatMessage) -> usize {
    match message {
        ChatMessage::System { content } | ChatMessage::User { content } => estimate_tokens(content),
        ChatMessage::Assistant {
            content,
            tool_calls,
        } => {
            estimate_tokens(content.as_deref().unwrap_or(""))
                + tool_calls
                    .iter()
                    .map(|call| estimate_tokens(&call.function.arguments))
                    .sum::<usize>()
        }
        ChatMessage::Tool { content, .. } => estimate_tokens(content),
    }
}

/// Groups conversation messages after the initial system+task pair into atomic turn units so an
/// `Assistant` message with `tool_calls` is never separated from its subsequent `Tool` responses.
fn group_conversation_turns(messages: &[ChatMessage]) -> Vec<Vec<&ChatMessage>> {
    let mut groups: Vec<Vec<&ChatMessage>> = Vec::new();
    let mut idx = 0usize;
    while idx < messages.len() {
        let mut group = vec![&messages[idx]];
        if matches!(
            messages[idx],
            ChatMessage::Assistant { ref tool_calls, .. } if !tool_calls.is_empty()
        ) {
            idx += 1;
            while idx < messages.len() && matches!(messages[idx], ChatMessage::Tool { .. }) {
                group.push(&messages[idx]);
                idx += 1;
            }
        } else {
            idx += 1;
        }
        groups.push(group);
    }
    groups
}

/// Builds the deterministic, structured hand-off that replaces the dropped turns.
///
/// It keeps the facts a resumed model needs: the objective, the files already read with their
/// line windows (so nothing is read twice), the files written, the latest verification lines,
/// open errors, recent tool calls, the last plan note, and the previous hand-off when one is
/// folded into this one.
fn build_handoff_summary(dropped: &[&ChatMessage], digest: &str, objective: &str) -> String {
    const MAX_VERIFICATION: usize = 5;
    const MAX_ERRORS: usize = 5;
    const MAX_ACTIONS: usize = 8;
    const MAX_NOTES: usize = 3;

    let mut read_files: Vec<String> = Vec::new();
    let mut modified_files: Vec<String> = Vec::new();
    let mut verification: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut actions: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut prior: Option<String> = None;

    for message in dropped {
        match message {
            ChatMessage::Assistant {
                content,
                tool_calls,
            } => {
                if let Some(text) = content.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    notes.push(truncate_chars(text.lines().next().unwrap_or(text), 160));
                }
                for call in tool_calls {
                    let arg_preview =
                        truncate_chars(call.function.arguments.lines().next().unwrap_or(""), 100);
                    actions.push(format!("{}({})", call.function.name, arg_preview));
                }
            }
            ChatMessage::Tool { content, .. } => {
                if content.starts_with(PRUNED_TOOL_MARKER) {
                    collect_stub_index(content, &mut read_files);
                    continue;
                }
                if let Ok(value) = serde_json::from_str::<Value>(content) {
                    collect_read_index(&value, &mut read_files, 0);
                    collect_modified_files(&value, &mut modified_files, 0);
                }
                for line in content
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                {
                    if is_error_line(line) {
                        push_recent(&mut errors, truncate_chars(line, 200), MAX_ERRORS);
                    } else if is_verification_line(line) {
                        push_recent(
                            &mut verification,
                            truncate_chars(line, 200),
                            MAX_VERIFICATION,
                        );
                    }
                }
            }
            ChatMessage::User { content } if content.starts_with(HANDOFF_MARKER) => {
                prior = Some(truncate_chars(content, 1_200));
            }
            ChatMessage::System { .. } | ChatMessage::User { .. } => {}
        }
    }

    let mut out = format!(
        "{HANDOFF_MARKER} source=rules digest={digest} dropped={} messages",
        dropped.len()
    );
    out.push_str(&format!(
        "\nobjective: {}",
        truncate_chars(objective.lines().next().unwrap_or(objective), 200)
    ));
    if !read_files.is_empty() {
        out.push_str(&format!("\nread_files: {}", read_files.join(", ")));
    }
    if !modified_files.is_empty() {
        out.push_str(&format!("\nmodified_files: {}", modified_files.join(", ")));
    }
    for (name, items) in [("verification", &verification), ("open_errors", &errors)] {
        if !items.is_empty() {
            out.push_str(&format!("\n{name}:\n- {}", items.join("\n- ")));
        }
    }
    if !actions.is_empty() {
        let recent: Vec<&str> = actions
            .iter()
            .rev()
            .take(MAX_ACTIONS)
            .rev()
            .map(String::as_str)
            .collect();
        out.push_str(&format!("\nrecent_tool_calls: {}", recent.join("; ")));
    }
    if !notes.is_empty() {
        let recent: Vec<&str> = notes
            .iter()
            .rev()
            .take(MAX_NOTES)
            .rev()
            .map(String::as_str)
            .collect();
        out.push_str(&format!("\nlast_plan:\n- {}", recent.join("\n- ")));
    }
    if let Some(prior) = prior {
        out.push_str(&format!("\nprior_handoff: {prior}"));
    }
    out
}

/// Instruction that turns the deterministic hand-off into the model-written structured one.
fn handoff_summary_prompt(rules_summary: &str, digest: &str) -> String {
    let source = truncate_chars(rules_summary, HANDOFF_SOURCE_MAX_CHARS);
    format!(
        "The conversation is being compacted to stay inside the context window. Rewrite the \
         factual notes below as the hand-off that replaces the dropped turns.\n\
         Rules:\n\
         - Keep every file path together with its line range, every symbol location, modified \
         file, verification result and open error exactly as recorded.\n\
         - Do not invent facts, do not mention the compaction itself, and do not address the user.\n\
         - Be terse; the whole answer must stay under {HANDOFF_MAX_TOKENS} tokens.\n\
         - Use exactly these sections in this order, writing `none` for an empty one:\n\
         objective: <one line>\n\
         confirmed_facts: <facts with symbol locations, one per line>\n\
         read_files: <path:startLine-endLine, ... so no file is read twice>\n\
         modified_files: <path, ...>\n\
         verification: <latest test or build result>\n\
         open_errors: <unresolved errors>\n\
         next_steps: <what remains>\n\
         \n\
         Notes (digest {digest}):\n{source}"
    )
}

/// Collects a file window (`path:startLine-endLine`) from a JSON tool result into a bounded,
/// deduplicated read index.
fn collect_read_index(value: &Value, index: &mut Vec<String>, depth: usize) {
    const MAX_READ_FILES: usize = 40;
    if depth > 4 {
        return;
    }
    match value {
        Value::Object(map) => {
            if let Some(path) = map.get("path").and_then(Value::as_str) {
                let start = map.get("startLine").and_then(Value::as_u64);
                let end = map.get("endLine").and_then(Value::as_u64);
                let entry = match (start, end) {
                    (Some(start), Some(end)) => format!("{path}:{start}-{end}"),
                    _ => path.to_string(),
                };
                push_index(index, entry, MAX_READ_FILES);
            }
            for nested in map.values() {
                collect_read_index(nested, index, depth + 1);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_read_index(item, index, depth + 1);
            }
        }
        _ => {}
    }
}

/// Collects written files (a `path` next to a write marker) from a JSON tool result.
fn collect_modified_files(value: &Value, files: &mut Vec<String>, depth: usize) {
    const MAX_MODIFIED_FILES: usize = 20;
    if depth > 4 {
        return;
    }
    match value {
        Value::Object(map) => {
            let touched = map.contains_key("replacements")
                || map.contains_key("bytes")
                || map.get("created").is_some()
                || map.get("deleted").is_some();
            if touched && let Some(path) = map.get("path").and_then(Value::as_str) {
                push_index(files, path.to_string(), MAX_MODIFIED_FILES);
            }
            for nested in map.values() {
                collect_modified_files(nested, files, depth + 1);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_modified_files(item, files, depth + 1);
            }
        }
        _ => {}
    }
}

/// Adds an entry to a bounded, deduplicated index.
fn push_index(index: &mut Vec<String>, entry: String, max: usize) {
    if index.len() < max && !index.iter().any(|existing| existing == &entry) {
        index.push(entry);
    }
}

/// Adds an entry to a bounded list that keeps the most recent items.
fn push_recent(items: &mut Vec<String>, entry: String, max: usize) {
    if items.iter().any(|existing| existing == &entry) {
        return;
    }
    items.push(entry);
    if items.len() > max {
        items.remove(0);
    }
}

/// Returns `true` for a tool-output line that reports a verification outcome.
fn is_verification_line(line: &str) -> bool {
    line.starts_with("test result:")
        || line.contains(" tests passed")
        || line.contains(" tests failed")
        || line.starts_with("FAILED ")
        || line.contains("cargo test")
        || line.contains("cargo clippy")
        || line.contains("cargo fmt")
        || line.contains("All tests passed")
        || line.contains("checks passed")
        || line.starts_with("ok:")
        || line.starts_with("PASS ")
        || line.starts_with("FAIL ")
}

/// Returns `true` for a tool-output line that reports a failure.
fn is_error_line(line: &str) -> bool {
    line.starts_with("tool failed")
        || line.starts_with("error[E")
        || line.starts_with("error:")
        || line.starts_with("Error:")
        || line.contains("panicked at")
        || line.contains("mismatch")
        || line.contains("FAILED")
}

/// Re-reads the path index a pruned stub kept, so a later hand-off still lists those files.
fn collect_stub_index(stub: &str, index: &mut Vec<String>) {
    for line in stub.lines() {
        if let Some(paths) = line.strip_prefix("paths: ") {
            for path in paths.split(", ") {
                push_index(index, path.to_string(), 40);
            }
        }
    }
}

/// Builds the stub that replaces one stale tool result, keeping its recoverable facts.
fn pruned_tool_stub(tool: Option<&str>, content: &str) -> String {
    let mut hints: Vec<String> = Vec::new();
    let mut spill: Option<String> = None;
    if let Ok(value) = serde_json::from_str::<Value>(content) {
        collect_read_index(&value, &mut hints, 0);
        collect_spill_ids(&value, &mut spill, 0);
    }
    if spill.is_none() {
        spill = find_spill_id(content);
    }
    let mut stub = format!(
        "{PRUNED_TOOL_MARKER} tool={} bytes={} est_tokens={}",
        tool.unwrap_or("unknown"),
        content.len(),
        estimate_tokens(content),
    );
    if !hints.is_empty() {
        stub.push_str(&format!("\npaths: {}", hints.join(", ")));
    }
    if let Some(id) = spill {
        stub.push_str(&format!(
            "\nspill: {id} (recover with tools.readSpill({{ id: \"{id}\" }}))"
        ));
    }
    stub
}

/// Collects spill ids from a JSON tool result (`spillId`, `spill_id`, ...).
fn collect_spill_ids(value: &Value, spill: &mut Option<String>, depth: usize) {
    if depth > 4 {
        return;
    }
    match value {
        Value::Object(map) => {
            for (key, nested) in map {
                if key.to_ascii_lowercase().contains("spill")
                    && let Some(id) = nested.as_str()
                {
                    spill.get_or_insert_with(|| id.to_string());
                }
                collect_spill_ids(nested, spill, depth + 1);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_spill_ids(item, spill, depth + 1);
            }
        }
        _ => {}
    }
}

/// Extracts the spill id from a spilled-output preview (`output spilled (id=spill_...`).
fn find_spill_id(content: &str) -> Option<String> {
    let anchor = content.find("spill").unwrap_or(0);
    let start = content[anchor..].find("id=")? + anchor + 3;
    let id: String = content[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .collect();
    (!id.is_empty()).then_some(id)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}...")
    } else {
        collected
    }
}

/// Broker-backed implementation of the Code Mode host callbacks.
#[derive(Debug)]
struct BrokerHostTools {
    workspace: PathBuf,
    spills_dir: PathBuf,
    policy: Arc<PolicyEngine>,
    cache: Arc<ReadCache>,
    /// Read-cache inserts this session attempted but the byte budget or per-file ceiling
    /// rejected.
    cache_rejections: Arc<AtomicU64>,
    snapshot: SnapshotStamp,
    scheduler: Arc<Scheduler>,
    sandbox: Arc<SandboxRunner>,
    meter: Arc<SessionMeter>,
    cancel: CancellationToken,
    env: BTreeMap<String, String>,
    skill_dirs: Vec<PathBuf>,
    home_dir: Option<PathBuf>,
    /// `[limits].preset_timeout_secs`: ceiling for one `tools.runPreset` command.
    preset_timeout: Duration,
    /// Wall-clock end of the session; no preset may outlive it.
    session_deadline: tokio::time::Instant,
    /// Whether `tools.publishPr` may run: a broker-managed worktree, or an external linked
    /// worktree reused in place.
    can_publish_pr: bool,
    branch_name: Option<String>,
    base_commit: Option<String>,
    published_pr: Arc<std::sync::Mutex<Option<String>>>,
    spill_read_max_lines: usize,
    /// Session spill directory shared with `execute_code`, so `runPreset` output is bounded too.
    spill_guard: SessionSpillGuard,
    /// Cross-turn exploration guard shared by every host tool call of this session.
    exploration: Arc<std::sync::Mutex<NoOpGuard>>,
}

/// Maximum symbols reported by one `tools.getOutline` call.
const MAX_OUTLINE_SYMBOLS: usize = 1000;
/// Maximum symbols reported by one `tools.findSymbols` call.
const FIND_SYMBOLS_MAX_RESULTS: usize = 100;
/// Matches kept while ranking one `tools.findSymbols` search.
const FIND_SYMBOLS_MAX_MATCHES: usize = 2000;
/// Files parsed by one `tools.findSymbols` search.
const FIND_SYMBOLS_MAX_FILES: usize = 2000;
/// Largest file `tools.findSymbols` reads (the same ceiling ripgrep searches with).
const MAX_SYMBOL_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Context lines `tools.searchText` accepts before and after each hit.
const MAX_SEARCH_CONTEXT_LINES: usize = 20;
/// Longest single hit or context line `tools.searchText` returns.
const MAX_SEARCH_LINE_CHARS: usize = 500;
/// Byte budget of the hits one `tools.searchText` call may return.
const MAX_SEARCH_OUTPUT_BYTES: usize = 128 * 1024;

/// One `tools.searchText` request, shared by the ripgrep and Rust fallback paths.
struct SearchOptions<'a> {
    query: &'a str,
    glob: Option<&'a str>,
    max_results: usize,
    context_lines: usize,
    files_only: bool,
    case_sensitive: bool,
    multiline: bool,
}

/// Outcome of one `rg` invocation, distinguishing "`rg` is unavailable" (go straight to the Rust
/// fallback walker) from "the query is not a valid regex" (retry once with `--fixed-strings`).
enum RgRun {
    Hits { hits: Vec<Value>, truncated: bool },
    Files { files: Vec<String>, truncated: bool },
    NotFound,
    RegexError,
}

/// Hard cap on raw stdout of one read-only git invocation.
///
/// Status and path listings are parsed, so a truncated stream is an error there; the diff text
/// is bounded again by [`GIT_TOOL_MAX_DIFF_BYTES`] before it reaches Code Mode.
const GIT_TOOL_RAW_OUTPUT_CAP: usize = 8 * 1024 * 1024;

/// Display cap on the git diff text returned to Code Mode.
const GIT_TOOL_MAX_DIFF_BYTES: usize = 256 * 1024;

/// Default number of commits returned by `tools.gitLog`.
const GIT_LOG_DEFAULT_LIMIT: usize = 20;

/// Maximum number of commits one `tools.gitLog` call may return.
const GIT_LOG_MAX_LIMIT: usize = 200;

/// Byte-bounded stdout of one read-only git invocation.
struct GitCommandOutput {
    stdout: Vec<u8>,
    truncated: bool,
}

impl RgRun {
    /// Converts a completed run; `None` means the caller must retry or fall back.
    fn into_value(self) -> Option<Value> {
        match self {
            Self::Hits { hits, truncated } => Some(search_hits_value(hits, truncated)),
            Self::Files { files, truncated } => Some(search_files_value(files, truncated)),
            Self::NotFound | Self::RegexError => None,
        }
    }
}

/// Result payload of a text search.
fn search_hits_value(hits: Vec<Value>, truncated: bool) -> Value {
    let mut value = json!({ "hits": hits, "total": hits.len() });
    if truncated {
        value["truncated"] = Value::Bool(true);
    }
    value
}

/// Result payload of a file-only text search.
fn search_files_value(files: Vec<String>, truncated: bool) -> Value {
    let mut value = json!({ "files": files, "total": files.len() });
    if truncated {
        value["truncated"] = Value::Bool(true);
    }
    value
}

/// Ranks a symbol name against the query: exact, case-insensitive exact, prefix, substring.
fn symbol_rank(name: &str, query: &str, query_lower: &str) -> u8 {
    if name == query {
        0
    } else if name.eq_ignore_ascii_case(query) {
        1
    } else if name.to_ascii_lowercase().starts_with(query_lower) {
        2
    } else {
        3
    }
}

/// Returns whether `haystack` contains `needle`, folding ASCII case only.
fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    needle.len() <= haystack.len()
        && haystack
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
}

impl BrokerHostTools {
    fn cache_key(
        &self,
        tool_name: &str,
        args: &Value,
    ) -> Result<CacheKey, workbee_core::CoreError> {
        CacheKey::new(&self.workspace, self.snapshot.clone(), tool_name, args)
            .map_err(|err| workbee_core::CoreError::Config(err.to_string()))
    }

    fn cached(&self, key: &CacheKey) -> Option<Value> {
        match self.cache.get_result(key) {
            Some(entry) => {
                self.meter.record_cache_hit();
                serde_json::from_slice(&entry.payload).ok()
            }
            None => {
                self.meter.record_cache_miss();
                None
            }
        }
    }

    fn remember(&self, key: CacheKey, value: &Value) {
        if let Ok(payload) = serde_json::to_vec(value)
            && !self.cache.insert_result(key, CacheEntry::new(payload))
        {
            self.cache_rejections.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Records one read-only call in the cross-turn exploration guard.
    fn exploration_check(&self, target: &str, range: Option<(usize, usize)>) -> NoOpDecision {
        let mut guard = self
            .exploration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.check_exploration(target, range)
    }

    /// Forgets exploration history after a mutation, so re-reading a changed file is not a loop.
    fn exploration_mutation(&self) {
        let mut guard = self
            .exploration
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.record_mutation();
    }

    /// A `git` command pinned to this session's workspace with no pager, no terminal prompt and
    /// no optional index locks, so inspection can never write to the repository.
    fn git_command(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("git");
        cmd.arg("--no-pager")
            .arg("-C")
            .arg(&self.workspace)
            // A repository's own config must not run commands behind a read-only inspection.
            .arg("-c")
            .arg("core.fsmonitor=false")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_PAGER", "cat")
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        cmd
    }

    /// Runs one read-only git command under the session timeout and cancellation.
    ///
    /// The raw stdout is returned byte-bounded by [`GIT_TOOL_RAW_OUTPUT_CAP`]; callers decide
    /// whether a truncated stream is an error (metadata that must be parsed) or a display cap.
    async fn run_git_readonly(
        &self,
        tool: &str,
        args: &[&str],
    ) -> Result<GitCommandOutput, CodeModeError> {
        let mut cmd = self.git_command();
        cmd.args(args);
        let timeout = self.preset_timeout.min(Duration::from_secs(15));
        let output = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(CodeModeError::Cancelled),
            res = tokio::time::timeout(timeout, cmd.output()) => match res {
                Ok(Ok(output)) => output,
                Ok(Err(err)) => {
                    return Err(CodeModeError::HostToolError {
                        tool: tool.to_string(),
                        message: format!("failed to launch git: {err}"),
                    });
                }
                Err(_) => {
                    return Err(CodeModeError::HostToolError {
                        tool: tool.to_string(),
                        message: format!("git timed out after {}s", timeout.as_secs().max(1)),
                    });
                }
            },
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(CodeModeError::HostToolError {
                tool: tool.to_string(),
                message: format!(
                    "git {} failed ({}): {}",
                    args.join(" "),
                    output.status,
                    stderr.trim()
                ),
            });
        }
        let truncated = output.stdout.len() > GIT_TOOL_RAW_OUTPUT_CAP;
        let mut stdout = output.stdout;
        stdout.truncate(GIT_TOOL_RAW_OUTPUT_CAP);
        Ok(GitCommandOutput { stdout, truncated })
    }

    /// Drops one file's cached text after this session rewrote it.
    ///
    /// Only that file's entry goes away: its stamp already proved whether it changed, while every
    /// other file of the same worktree keeps its cached text. Query results are retired for the
    /// whole workspace because a new file name or a changed line can appear in their answers.
    fn invalidate_path(&self, path: &Path) {
        self.cache.invalidate_file(&self.workspace, path);
    }

    /// Spills one `runPreset` stream when it exceeds the session threshold.
    ///
    /// Returns the text to hand back: the full stream when it stayed inline, else the bounded
    /// head/tail preview whose spill id is recorded in `spilled`.
    fn spill_preset_stream(
        &self,
        label: &str,
        stream: &str,
        text: &str,
        spilled: &mut Vec<Value>,
    ) -> Result<String, CodeModeError> {
        match self
            .spill_guard
            .spill_if_needed_shared(label, text)
            .map_err(CodeModeError::Core)?
        {
            SpillOutcome::Inline(text) => Ok(text),
            SpillOutcome::Spilled(preview) => {
                spilled.push(json!({
                    "stream": stream,
                    "id": preview.spill_id(),
                    "totalBytes": preview.total_bytes,
                    "previewLines": preview.preview_lines,
                }));
                Ok(preview.preview)
            }
        }
    }

    fn walk_files(&self, root: &Path, max_results: usize) -> Result<Vec<PathBuf>, String> {
        // `rg` accepts a file as its search root; mirror that instead of failing with
        // "Not a directory" when the caller targets a single file.
        if root.is_file() {
            return Ok(vec![root.to_path_buf()]);
        }
        let mut stack = vec![root.to_path_buf()];
        let mut files = Vec::new();
        while let Some(dir) = stack.pop() {
            let entries = std::fs::read_dir(&dir).map_err(|err| err.to_string())?;
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if name == ".git" || name == "target" || name == "node_modules" {
                    continue;
                }
                if self.policy.is_sensitive(&path) {
                    continue;
                }
                // Like `rg`, never follow symlinks: a link's own name says nothing about whether
                // its target is sensitive or even inside the workspace.
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_dir() {
                    stack.push(path);
                } else if file_type.is_file() {
                    files.push(path);
                    if files.len() >= max_results {
                        return Ok(files);
                    }
                }
            }
        }
        files.sort();
        Ok(files)
    }

    /// Runs ripgrep once for `tools.searchText`.
    ///
    /// Returns [`RgRun::NotFound`] when `rg` is not installed and [`RgRun::RegexError`] when the
    /// query is not a valid regex, so the caller can retry with `--fixed-strings` or fall back to
    /// the Rust walker.
    async fn run_rg(
        &self,
        root: &Path,
        options: &SearchOptions<'_>,
        fixed_strings: bool,
    ) -> Result<RgRun, CodeModeError> {
        let mut cmd = tokio::process::Command::new("rg");
        if options.files_only {
            cmd.arg("--files-with-matches");
        } else {
            cmd.arg("--json").arg("--no-heading");
        }
        cmd.arg("--color=never").arg("--max-filesize").arg("2M");
        if !options.case_sensitive {
            cmd.arg("--ignore-case");
        }
        if options.multiline {
            cmd.arg("--multiline");
        }
        if options.context_lines > 0 && !options.files_only {
            cmd.arg("--context").arg(options.context_lines.to_string());
        }
        if fixed_strings {
            cmd.arg("--fixed-strings");
        }
        if let Some(glob_pat) = options.glob {
            cmd.arg("--glob").arg(glob_pat);
        }
        cmd.arg("--")
            .arg(options.query)
            .arg(root)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(RgRun::NotFound),
            Err(err) => {
                return Err(CodeModeError::HostToolError {
                    tool: "tools.searchText".to_string(),
                    message: format!("failed to launch rg: {err}"),
                });
            }
        };

        let timeout = self.preset_timeout.min(Duration::from_secs(15));
        let output = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(CodeModeError::Cancelled),
            res = tokio::time::timeout(timeout, child.wait_with_output()) => match res {
                Ok(Ok(output)) => output,
                Ok(Err(err)) => {
                    return Err(CodeModeError::HostToolError {
                        tool: "tools.searchText".to_string(),
                        message: format!("rg execution failed: {err}"),
                    });
                }
                Err(_) => {
                    return Err(CodeModeError::HostToolError {
                        tool: "tools.searchText".to_string(),
                        message: "rg timed out".to_string(),
                    });
                }
            },
        };

        // Exit code 2 with a regex syntax error -> signal caller to retry with `--fixed-strings`.
        // Any other non-0/1 exit (e.g. an invalid glob on the fixed-strings retry) is a real
        // failure, reported explicitly instead of silently looking like "no matches".
        let exit = output.status.code();
        if exit == Some(2) && !fixed_strings {
            return Ok(RgRun::RegexError);
        }
        if !matches!(exit, Some(0) | Some(1)) {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            return Err(CodeModeError::HostToolError {
                tool: "tools.searchText".to_string(),
                message: if detail.is_empty() {
                    format!("rg exited with status {}", output.status)
                } else {
                    format!("rg failed with status {}: {detail}", output.status)
                },
            });
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        if options.files_only {
            let mut files: Vec<String> = Vec::new();
            let mut truncated = false;
            for line in stdout.lines() {
                let path = Path::new(line);
                if line.is_empty() || self.policy.is_sensitive(path) {
                    continue;
                }
                let rel = path
                    .strip_prefix(&self.workspace)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .into_owned();
                if files.contains(&rel) {
                    continue;
                }
                if files.len() >= options.max_results {
                    truncated = true;
                    break;
                }
                files.push(rel);
            }
            files.sort();
            return Ok(RgRun::Files { files, truncated });
        }

        // Group JSON events per file so a hit can carry the context lines around it.
        let mut matches: Vec<(String, u64)> = Vec::new();
        let mut lines: BTreeMap<String, BTreeMap<u64, (String, bool)>> = BTreeMap::new();
        for line in stdout.lines() {
            // One extra match keeps the trailing context of the last reported hit complete.
            if matches.len() > options.max_results {
                break;
            }
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let kind = event.get("type").and_then(Value::as_str);
            let Some(data) = event.get("data") else {
                continue;
            };
            let Some(raw_path) = data
                .get("path")
                .and_then(|p| p.get("text"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let path = Path::new(raw_path);
            if self.policy.is_sensitive(path) {
                continue;
            }
            let rel = path
                .strip_prefix(&self.workspace)
                .unwrap_or(path)
                .to_string_lossy()
                .into_owned();
            let Some(line_number) = data.get("line_number").and_then(Value::as_u64) else {
                continue;
            };
            let text = truncate_chars(
                data.get("lines")
                    .and_then(|l| l.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim_end_matches(['\r', '\n']),
                MAX_SEARCH_LINE_CHARS,
            );
            match kind {
                Some("match") => {
                    matches.push((rel.clone(), line_number));
                    lines
                        .entry(rel)
                        .or_default()
                        .insert(line_number, (text, true));
                }
                Some("context") => {
                    lines
                        .entry(rel)
                        .or_default()
                        .entry(line_number)
                        .or_insert((text, false));
                }
                _ => {}
            }
        }

        let mut hits = Vec::new();
        let mut bytes = 0usize;
        let mut truncated = false;
        for (path, line_number) in matches {
            if hits.len() >= options.max_results {
                truncated = true;
                break;
            }
            let Some(file_lines) = lines.get(&path) else {
                continue;
            };
            let (text, _) = file_lines.get(&line_number).cloned().unwrap_or_default();
            let mut hit = json!({
                "path": path,
                "line": line_number,
                "text": truncate_chars(&text, MAX_SEARCH_LINE_CHARS),
            });
            if options.context_lines > 0 {
                let context = |from: u64, to: u64| -> Vec<Value> {
                    (from..to)
                        .filter_map(|context_line| {
                            file_lines.get(&context_line).map(|(text, _)| {
                                json!({
                                    "line": context_line,
                                    "text": truncate_chars(text, MAX_SEARCH_LINE_CHARS),
                                })
                            })
                        })
                        .collect()
                };
                let before = context(
                    line_number.saturating_sub(options.context_lines as u64),
                    line_number,
                );
                let after = context(
                    line_number + 1,
                    line_number + 1 + options.context_lines as u64,
                );
                if !before.is_empty() {
                    hit["contextBefore"] = Value::Array(before);
                }
                if !after.is_empty() {
                    hit["contextAfter"] = Value::Array(after);
                }
            }
            bytes += hit.to_string().len();
            if bytes > MAX_SEARCH_OUTPUT_BYTES {
                truncated = true;
                break;
            }
            hits.push(hit);
        }
        Ok(RgRun::Hits { hits, truncated })
    }

    /// Rust walker used by `tools.searchText` when ripgrep is unavailable.
    async fn search_text_fallback(
        &self,
        root: &Path,
        options: &SearchOptions<'_>,
    ) -> Result<Value, CodeModeError> {
        const FALLBACK_MAX_FILES: usize = 20_000;
        let glob_matcher = options
            .glob
            .map(|pat| {
                let normalized = if pat.contains('/') {
                    pat.to_string()
                } else {
                    format!("**/{pat}")
                };
                globset::Glob::new(&normalized)
                    .or_else(|_| globset::Glob::new(pat))
                    .map(|g| g.compile_matcher())
            })
            .transpose()
            .map_err(|err| CodeModeError::HostToolError {
                tool: "tools.searchText".to_string(),
                message: format!("invalid glob pattern: {err}"),
            })?;
        let files = self
            .walk_files(root, FALLBACK_MAX_FILES)
            .map_err(|message| CodeModeError::HostToolError {
                tool: "tools.searchText".to_string(),
                message,
            })?;
        let query_lower = options.query.to_lowercase();
        let line_matches = |line: &str| {
            if options.case_sensitive {
                line.contains(options.query)
            } else {
                line.to_lowercase().contains(&query_lower)
            }
        };
        let context_items = |lines: &[&str], from: usize, to: usize| -> Vec<Value> {
            (from..to.min(lines.len()))
                .map(|index| {
                    json!({
                        "line": index + 1,
                        "text": truncate_chars(lines[index], MAX_SEARCH_LINE_CHARS),
                    })
                })
                .collect()
        };

        let mut hits: Vec<Value> = Vec::new();
        let mut matched_files: Vec<String> = Vec::new();
        let mut bytes = 0usize;
        let mut truncated = false;
        'files: for file in files {
            let rel = file.strip_prefix(&self.workspace).unwrap_or(&file);
            if let Some(matcher) = &glob_matcher
                && !matcher.is_match(rel)
                && !file.file_name().is_some_and(|name| matcher.is_match(name))
            {
                continue;
            }
            let Ok(text) = tokio::fs::read_to_string(&file).await else {
                continue;
            };
            let rel = rel.to_string_lossy().into_owned();
            if options.files_only {
                let found = if options.multiline {
                    if options.case_sensitive {
                        text.contains(options.query)
                    } else {
                        text.to_lowercase().contains(&query_lower)
                    }
                } else {
                    text.lines().any(line_matches)
                };
                if found {
                    if matched_files.len() >= options.max_results {
                        truncated = true;
                        break 'files;
                    }
                    matched_files.push(rel);
                }
                continue;
            }
            let lines: Vec<&str> = text.lines().collect();
            if options.multiline {
                // Match on a lowercased copy when case-insensitive, but keep every offset in
                // haystack coordinates: newlines survive lowercasing, so line numbers counted
                // on the haystack are exactly the original text's line numbers.
                let (haystack, needle) = if options.case_sensitive {
                    (text.clone(), options.query.to_string())
                } else {
                    (text.to_lowercase(), query_lower.clone())
                };
                let mut offset = 0usize;
                while !needle.is_empty()
                    && let Some(position) = haystack[offset..].find(&needle)
                {
                    let start = offset + position;
                    let end = (start + needle.len()).min(haystack.len());
                    let line_at = |offset: usize| {
                        haystack
                            .get(..offset.min(haystack.len()))
                            .map_or(lines.len(), |prefix| prefix.matches('\n').count())
                            + 1
                    };
                    let start_line = line_at(start);
                    // The last matched byte decides the final line, so a match ending on a
                    // newline does not pull in the next line.
                    let end_line = line_at(end.saturating_sub(1).max(start)).max(start_line);
                    if hits.len() >= options.max_results {
                        truncated = true;
                        break 'files;
                    }
                    // Like ripgrep, report the complete lines the match spans rather than just
                    // the matched bytes, so both search paths return the same shape.
                    let hit_text = lines
                        .get(start_line.saturating_sub(1)..end_line)
                        .map(|slice| slice.join("\n"))
                        .unwrap_or_default();
                    let mut hit = json!({
                        "path": rel,
                        "line": start_line,
                        "text": truncate_chars(&hit_text, MAX_SEARCH_LINE_CHARS),
                    });
                    if options.context_lines > 0 {
                        let before = context_items(
                            &lines,
                            start_line.saturating_sub(options.context_lines + 1),
                            start_line.saturating_sub(1),
                        );
                        let after =
                            context_items(&lines, end_line, end_line + options.context_lines);
                        if !before.is_empty() {
                            hit["contextBefore"] = Value::Array(before);
                        }
                        if !after.is_empty() {
                            hit["contextAfter"] = Value::Array(after);
                        }
                    }
                    bytes += hit.to_string().len();
                    if bytes > MAX_SEARCH_OUTPUT_BYTES {
                        truncated = true;
                        break 'files;
                    }
                    hits.push(hit);
                    offset = end.max(start + 1);
                }
            } else {
                for (index, line) in lines.iter().enumerate() {
                    if !line_matches(line) {
                        continue;
                    }
                    if hits.len() >= options.max_results {
                        truncated = true;
                        break 'files;
                    }
                    let mut hit = json!({
                        "path": rel,
                        "line": index + 1,
                        "text": truncate_chars(line, MAX_SEARCH_LINE_CHARS),
                    });
                    if options.context_lines > 0 {
                        let before = context_items(
                            &lines,
                            index.saturating_sub(options.context_lines),
                            index,
                        );
                        let after =
                            context_items(&lines, index + 1, index + 1 + options.context_lines);
                        if !before.is_empty() {
                            hit["contextBefore"] = Value::Array(before);
                        }
                        if !after.is_empty() {
                            hit["contextAfter"] = Value::Array(after);
                        }
                    }
                    bytes += hit.to_string().len();
                    if bytes > MAX_SEARCH_OUTPUT_BYTES {
                        truncated = true;
                        break 'files;
                    }
                    hits.push(hit);
                }
            }
        }
        if options.files_only {
            Ok(search_files_value(matched_files, truncated))
        } else {
            Ok(search_hits_value(hits, truncated))
        }
    }

    /// Lists candidate files for `tools.findSymbols`.
    ///
    /// Prefers `rg --files`, which honours `.gitignore`, and returns `None` when ripgrep is
    /// unavailable so the caller can walk the tree itself.
    async fn rg_files(
        &self,
        root: &Path,
        glob: Option<&str>,
    ) -> Result<Option<Vec<PathBuf>>, CodeModeError> {
        let mut cmd = tokio::process::Command::new("rg");
        cmd.arg("--files").arg("--color=never");
        if let Some(glob_pat) = glob {
            cmd.arg("--glob").arg(glob_pat);
        }
        cmd.arg("--")
            .arg(root)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(CodeModeError::HostToolError {
                    tool: "tools.findSymbols".to_string(),
                    message: format!("failed to launch rg: {err}"),
                });
            }
        };
        let timeout = self.preset_timeout.min(Duration::from_secs(15));
        let output = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(CodeModeError::Cancelled),
            res = tokio::time::timeout(timeout, child.wait_with_output()) => match res {
                Ok(Ok(output)) => output,
                Ok(Err(err)) => {
                    return Err(CodeModeError::HostToolError {
                        tool: "tools.findSymbols".to_string(),
                        message: format!("rg execution failed: {err}"),
                    });
                }
                Err(_) => {
                    return Err(CodeModeError::HostToolError {
                        tool: "tools.findSymbols".to_string(),
                        message: "rg timed out".to_string(),
                    });
                }
            },
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(CodeModeError::HostToolError {
                tool: "tools.findSymbols".to_string(),
                message: format!(
                    "rg --files failed with status {}: {}",
                    output.status,
                    stderr.trim()
                ),
            });
        }
        Ok(Some(
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter(|line| !line.is_empty())
                .map(PathBuf::from)
                .collect(),
        ))
    }

    /// Returns the resident whole-file text of `path`, reading it once on a cache miss.
    ///
    /// The whole file is cached once and sliced in memory, so a second line range of the same file
    /// never re-reads it. The stamp decides whether the resident text is still the file's text; a
    /// write drops the entry outright.
    async fn load_file_text(&self, path: &Path) -> Result<Arc<str>, CodeModeError> {
        let metadata = tokio::fs::metadata(path).await.map_err(|source| {
            CodeModeError::Core(workbee_core::CoreError::Io {
                path: path.to_path_buf(),
                source,
            })
        })?;
        let stamp = FileStamp::from_metadata(&metadata);
        let key = FileKey::new(&self.workspace, path);
        if let Some(text) = self.cache.file_text(&key, stamp) {
            self.meter.record_cache_hit();
            return Ok(text);
        }
        self.meter.record_cache_miss();
        let text: Arc<str> =
            Arc::from(tokio::fs::read_to_string(path).await.map_err(|source| {
                CodeModeError::Core(workbee_core::CoreError::Io {
                    path: path.to_path_buf(),
                    source,
                })
            })?);
        if !self.cache.insert_file(key, stamp, Arc::clone(&text)) {
            self.cache_rejections.fetch_add(1, Ordering::Relaxed);
        }
        Ok(text)
    }

    async fn write_file_atomic(&self, path: &Path, content: &str) -> Result<(), CodeModeError> {
        let temp = self.stage_file(path, content).await?;
        if let Err(source) = tokio::fs::rename(&temp, path).await {
            // Best-effort cleanup so a failed rename never leaves staging files behind.
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(CodeModeError::Core(workbee_core::CoreError::Io {
                path: path.to_path_buf(),
                source,
            }));
        }
        self.invalidate_path(path);
        Ok(())
    }

    /// Writes `content` to a unique staging file next to `path` and returns its location.
    ///
    /// The caller renames it into place, so a multi-file write can stage every file first and only
    /// then commit the renames.
    async fn stage_file(&self, path: &Path, content: &str) -> Result<PathBuf, CodeModeError> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|source| {
                CodeModeError::Core(workbee_core::CoreError::Io {
                    path: parent.to_path_buf(),
                    source,
                })
            })?;
        }
        // Unique temp suffix (pid + a process-wide sequence) so concurrent writes to the same
        // target never share a `.workbee-tmp` path and stomp each other's staging file.
        static TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut temp_name = path.file_name().unwrap_or_default().to_os_string();
        temp_name.push(format!(".workbee-tmp-{}-{seq}", std::process::id()));
        let temp = path.with_file_name(temp_name);
        tokio::fs::write(&temp, content.as_bytes())
            .await
            .map_err(|source| {
                CodeModeError::Core(workbee_core::CoreError::Io {
                    path: temp.clone(),
                    source,
                })
            })?;
        Ok(temp)
    }

    /// Commits several staged writes as one unit.
    ///
    /// Every file is staged before the first rename. If a rename fails, renamed files are restored
    /// from their original contents (or removed when they were created) and the remaining staging
    /// files are deleted, so a multi-file patch never leaves a half-applied set behind.
    async fn commit_staged_writes(&self, staged: Vec<StagedWrite>) -> Result<(), CodeModeError> {
        let mut committed: Vec<StagedWrite> = Vec::new();
        for write in staged {
            if let Err(source) = tokio::fs::rename(&write.temp, &write.path).await {
                let _ = tokio::fs::remove_file(&write.temp).await;
                // Roll back everything already renamed so the patch is all-or-nothing.
                for done in committed.into_iter().rev() {
                    match done.original {
                        Some(text) => {
                            if let Ok(temp) = self.stage_file(&done.path, &text).await {
                                let _ = tokio::fs::rename(&temp, &done.path).await;
                            }
                        }
                        None => {
                            let _ = tokio::fs::remove_file(&done.path).await;
                        }
                    }
                    self.invalidate_path(&done.path);
                }
                return Err(CodeModeError::Core(workbee_core::CoreError::Io {
                    path: write.path,
                    source,
                }));
            }
            self.invalidate_path(&write.path);
            committed.push(write);
        }
        Ok(())
    }
}

/// One file write staged for [`BrokerHostTools::commit_staged_writes`].
struct StagedWrite {
    path: PathBuf,
    temp: PathBuf,
    /// Previous file text; `None` when the file did not exist.
    original: Option<String>,
}

/// One file of a multi-section `tools.applyPatch`, with its pre-image kept for rollback.
struct WorkingFile {
    /// Path as the patch named it, for the result and error messages.
    name: String,
    path: PathBuf,
    /// Text after every applied section.
    text: String,
    /// Pre-image; `None` when the file did not exist.
    original: Option<String>,
}

impl HostTools for BrokerHostTools {
    fn read_file(&self, req: ReadFileRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let path = self.policy.check_read(Path::new(&req.path))?;
            let text = self.load_file_text(&path).await?;
            let (content, start, end, total_lines) =
                slice_lines(&text, req.start_line, req.end_line);
            let mut value = json!({
                "path": req.path,
                "startLine": start,
                "endLine": end,
                "totalLines": total_lines,
                "content": content,
            });
            let decision = self.exploration_check(
                &format!("readFile:{}", req.path),
                Some(read_range(req.start_line, req.end_line)),
            );
            apply_exploration_decision(&mut value, decision, "tools.readFile")?;
            Ok(value)
        })
    }

    fn read_files(&self, req: ReadFilesRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            // Validate every path up front so one denied read fails the batch before any I/O.
            let mut planned: Vec<(ReadFileRequest, PathBuf)> =
                Vec::with_capacity(req.requests.len());
            for range in req.requests {
                let path = self.policy.check_read(Path::new(&range.path))?;
                planned.push((range, path));
            }
            // Load each distinct file once, concurrently: several ranges of one file cost one
            // cache lookup and at most one disk read, and distinct files read in parallel.
            let mut order: Vec<PathBuf> = Vec::new();
            for (_, path) in &planned {
                if !order.contains(path) {
                    order.push(path.clone());
                }
            }
            let loaded: Vec<Arc<str>> =
                futures::future::try_join_all(order.iter().map(|path| self.load_file_text(path)))
                    .await?;
            let texts: BTreeMap<&Path, Arc<str>> =
                order.iter().map(PathBuf::as_path).zip(loaded).collect();

            let mut reads = Vec::with_capacity(planned.len());
            let mut decision = NoOpDecision::Allow;
            for (range, path) in &planned {
                let text = texts
                    .get(path.as_path())
                    .expect("every planned path was loaded");
                let (content, start, end, total_lines) =
                    slice_lines(text, range.start_line, range.end_line);
                reads.push(json!({
                    "path": range.path,
                    "startLine": start,
                    "endLine": end,
                    "totalLines": total_lines,
                    "content": content,
                }));
                // Every range of the batch loaded, so this call really explored them.
                decision = combine_exploration(
                    decision,
                    self.exploration_check(
                        &format!("readFile:{}", range.path),
                        Some(read_range(range.start_line, range.end_line)),
                    ),
                );
            }
            let total = reads.len();
            let mut value = json!({ "reads": reads, "total": total });
            apply_exploration_decision(&mut value, decision, "tools.readFiles")?;
            Ok(value)
        })
    }

    fn search_text(&self, req: SearchTextRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let args = serde_json::to_value(&req).map_err(|err| CodeModeError::HostToolError {
                tool: "tools.searchText".to_string(),
                message: err.to_string(),
            })?;
            let key = self
                .cache_key("searchText", &args)
                .map_err(CodeModeError::Core)?;
            if let Some(mut value) = self.cached(&key) {
                let decision = self.exploration_check(
                    &format!(
                        "searchText:{}|{}|{}",
                        req.query,
                        req.path.as_deref().unwrap_or(""),
                        req.glob.as_deref().unwrap_or("")
                    ),
                    None,
                );
                apply_exploration_decision(&mut value, decision, "tools.searchText")?;
                return Ok(value);
            }
            if req.query.is_empty() {
                return Err(CodeModeError::HostToolError {
                    tool: "tools.searchText".to_string(),
                    message: "query must not be empty".to_string(),
                });
            }
            let root = req
                .path
                .as_deref()
                .map(|path| self.policy.check_read(Path::new(path)))
                .transpose()?
                .unwrap_or_else(|| self.workspace.clone());
            let options = SearchOptions {
                query: &req.query,
                glob: req.glob.as_deref(),
                max_results: req.max_results.unwrap_or(50).min(200),
                context_lines: req.context_lines.unwrap_or(0).min(MAX_SEARCH_CONTEXT_LINES),
                files_only: req.files_only,
                case_sensitive: req.case_sensitive,
                multiline: req.multiline,
            };

            // Prefer ripgrep (`rg --json`) for speed, regex support, and `.gitignore` respect.
            // Retry with `--fixed-strings` when the query is not a valid regex, and fall back to
            // a full-repo Rust walker if `rg` is unavailable.
            let value = match self.run_rg(&root, &options, false).await? {
                RgRun::RegexError => self.run_rg(&root, &options, true).await?.into_value(),
                other => other.into_value(),
            };
            let mut value = match value {
                Some(value) => value,
                None => self.search_text_fallback(&root, &options).await?,
            };
            self.remember(key, &value);
            let decision = self.exploration_check(
                &format!(
                    "searchText:{}|{}|{}",
                    req.query,
                    req.path.as_deref().unwrap_or(""),
                    req.glob.as_deref().unwrap_or("")
                ),
                None,
            );
            apply_exploration_decision(&mut value, decision, "tools.searchText")?;
            Ok(value)
        })
    }

    fn get_outline(&self, req: GetOutlineRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let args = serde_json::to_value(&req).map_err(|err| CodeModeError::HostToolError {
                tool: "tools.getOutline".to_string(),
                message: err.to_string(),
            })?;
            let key = self
                .cache_key("getOutline", &args)
                .map_err(CodeModeError::Core)?;
            if let Some(value) = self.cached(&key) {
                return Ok(value);
            }
            let path = self.policy.check_read(Path::new(&req.path))?;
            let language =
                OutlineLanguage::from_path(&path).ok_or_else(|| CodeModeError::HostToolError {
                    tool: "tools.getOutline".to_string(),
                    message: format!(
                        "unsupported file type '{}'; supported: Rust, TypeScript, JavaScript, \
                         Python, Go, Swift",
                        req.path
                    ),
                })?;
            // Whole-file text comes from the shared read cache, so outlining a file that was
            // already read never touches the disk twice.
            let text = self.load_file_text(&path).await?;
            let symbols = parse_outline(&text, language);
            let total = symbols.len();
            let truncated = total > MAX_OUTLINE_SYMBOLS;
            let symbols: Vec<_> = symbols.into_iter().take(MAX_OUTLINE_SYMBOLS).collect();
            let mut value = json!({
                "path": req.path,
                "language": language.as_str(),
                "symbols": symbols,
                "total": total,
            });
            if truncated {
                value["truncated"] = Value::Bool(true);
            }
            self.remember(key, &value);
            Ok(value)
        })
    }

    fn find_symbols(&self, req: FindSymbolsRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let query = req.query.trim().to_string();
            if query.is_empty() {
                return Err(CodeModeError::HostToolError {
                    tool: "tools.findSymbols".to_string(),
                    message: "query must not be empty".to_string(),
                });
            }
            let args = serde_json::to_value(&req).map_err(|err| CodeModeError::HostToolError {
                tool: "tools.findSymbols".to_string(),
                message: err.to_string(),
            })?;
            let key = self
                .cache_key("findSymbols", &args)
                .map_err(CodeModeError::Core)?;
            if let Some(value) = self.cached(&key) {
                return Ok(value);
            }
            let root = req
                .path
                .as_deref()
                .map(|path| self.policy.check_read(Path::new(path)))
                .transpose()?
                .unwrap_or_else(|| self.workspace.clone());
            let glob_matcher = req
                .glob
                .as_deref()
                .map(|pat| {
                    let trimmed = pat.trim();
                    let normalized = if trimmed.contains('/') {
                        trimmed.to_string()
                    } else {
                        format!("**/{trimmed}")
                    };
                    globset::Glob::new(&normalized)
                        .or_else(|_| globset::Glob::new(trimmed))
                        .map(|g| g.compile_matcher())
                })
                .transpose()
                .map_err(|err| CodeModeError::HostToolError {
                    tool: "tools.findSymbols".to_string(),
                    message: format!("invalid glob pattern: {err}"),
                })?;
            let kind_filter = req
                .kind
                .as_deref()
                .map(str::trim)
                .filter(|kind| !kind.is_empty())
                .map(str::to_ascii_lowercase);
            let query_lower = query.to_ascii_lowercase();

            let (mut files, rg_listed) = match self.rg_files(&root, req.glob.as_deref()).await? {
                Some(files) => (files, true),
                None => (
                    self.walk_files(&root, FIND_SYMBOLS_MAX_FILES)
                        .map_err(|message| CodeModeError::HostToolError {
                            tool: "tools.findSymbols".to_string(),
                            message,
                        })?,
                    false,
                ),
            };
            files.sort();

            let mut found: Vec<(u8, String, workbee_codemode::host::OutlineSymbol)> = Vec::new();
            let mut scanned = 0usize;
            let mut truncated = false;
            'files: for path in files {
                if scanned >= FIND_SYMBOLS_MAX_FILES {
                    truncated = true;
                    break;
                }
                if self.policy.is_sensitive(&path) {
                    continue;
                }
                if !rg_listed {
                    let rel = path.strip_prefix(&self.workspace).unwrap_or(&path);
                    if let Some(matcher) = &glob_matcher
                        && !matcher.is_match(rel)
                        && !path.file_name().is_some_and(|name| matcher.is_match(name))
                    {
                        continue;
                    }
                }
                let Some(language) = OutlineLanguage::from_path(&path) else {
                    continue;
                };
                let Ok(metadata) = tokio::fs::metadata(&path).await else {
                    continue;
                };
                if metadata.len() > MAX_SYMBOL_FILE_BYTES {
                    continue;
                }
                let Ok(text) = self.load_file_text(&path).await else {
                    continue;
                };
                scanned += 1;
                // Cheap prefilter: a file without the query text cannot define a matching symbol.
                if !contains_ignore_ascii_case(&text, &query) {
                    continue;
                }
                let rel = path
                    .strip_prefix(&self.workspace)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .into_owned();
                for symbol in parse_outline(&text, language) {
                    if !symbol.name.to_ascii_lowercase().contains(&query_lower) {
                        continue;
                    }
                    if let Some(kind) = &kind_filter
                        && symbol.kind.to_ascii_lowercase() != *kind
                    {
                        continue;
                    }
                    found.push((
                        symbol_rank(&symbol.name, &query, &query_lower),
                        rel.clone(),
                        symbol,
                    ));
                    if found.len() >= FIND_SYMBOLS_MAX_MATCHES {
                        truncated = true;
                        break 'files;
                    }
                }
            }

            found.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| a.2.line.cmp(&b.2.line))
                    .then_with(|| a.2.name.cmp(&b.2.name))
            });
            let total = found.len();
            if total > FIND_SYMBOLS_MAX_RESULTS {
                truncated = true;
            }
            let symbols: Vec<Value> = found
                .into_iter()
                .take(FIND_SYMBOLS_MAX_RESULTS)
                .map(|(_, path, symbol)| {
                    let mut value = json!({
                        "path": path,
                        "name": symbol.name,
                        "kind": symbol.kind,
                        "line": symbol.line,
                        "endLine": symbol.end_line,
                    });
                    if let Some(container) = symbol.container {
                        value["container"] = Value::String(container);
                    }
                    value
                })
                .collect();
            let mut value = json!({
                "symbols": symbols,
                "total": total,
                "scannedFiles": scanned,
            });
            if truncated {
                value["truncated"] = Value::Bool(true);
            }
            self.remember(key, &value);
            Ok(value)
        })
    }

    fn list_files(&self, req: ListFilesRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let args = serde_json::to_value(&req).map_err(|err| CodeModeError::HostToolError {
                tool: "tools.listFiles".to_string(),
                message: err.to_string(),
            })?;
            let key = self
                .cache_key("listFiles", &args)
                .map_err(CodeModeError::Core)?;
            if let Some(mut value) = self.cached(&key) {
                let decision = self.exploration_check(
                    &format!(
                        "listFiles:{}|{}",
                        req.path.as_deref().unwrap_or(""),
                        req.glob.as_deref().unwrap_or("")
                    ),
                    None,
                );
                apply_exploration_decision(&mut value, decision, "tools.listFiles")?;
                return Ok(value);
            }
            let root = req
                .path
                .as_deref()
                .map(|path| self.policy.check_read(Path::new(path)))
                .transpose()?
                .unwrap_or_else(|| self.workspace.clone());
            let max_results = req.max_results.unwrap_or(200).min(1000);
            let glob_matcher = req
                .glob
                .as_deref()
                .map(|pat| {
                    let trimmed = pat.trim();
                    let normalized = if trimmed.contains('/') {
                        trimmed.to_string()
                    } else {
                        format!("**/{trimmed}")
                    };
                    globset::Glob::new(&normalized)
                        .or_else(|_| globset::Glob::new(trimmed))
                        .map(|g| g.compile_matcher())
                })
                .transpose()
                .map_err(|err| CodeModeError::HostToolError {
                    tool: "tools.listFiles".to_string(),
                    message: format!("invalid glob pattern: {err}"),
                })?;
            // Walk more files when a glob filter is active so matching entries deeper in the tree
            // are not hidden by the unfiltered walk cap.
            let walk_cap = if glob_matcher.is_some() {
                (max_results.saturating_mul(20)).min(20_000)
            } else {
                max_results
            };
            let files = self.walk_files(&root, walk_cap).map_err(|message| {
                CodeModeError::HostToolError {
                    tool: "tools.listFiles".to_string(),
                    message,
                }
            })?;
            let names: Vec<String> = files
                .iter()
                .filter_map(|path| {
                    let rel = path.strip_prefix(&self.workspace).unwrap_or(path);
                    if let Some(matcher) = &glob_matcher
                        && !matcher.is_match(rel)
                        && !path.file_name().is_some_and(|name| matcher.is_match(name))
                    {
                        return None;
                    }
                    Some(rel.to_string_lossy().into_owned())
                })
                .take(max_results)
                .collect();
            let mut value = json!({ "files": names, "total": names.len() });
            self.remember(key, &value);
            let decision = self.exploration_check(
                &format!(
                    "listFiles:{}|{}",
                    req.path.as_deref().unwrap_or(""),
                    req.glob.as_deref().unwrap_or("")
                ),
                None,
            );
            apply_exploration_decision(&mut value, decision, "tools.listFiles")?;
            Ok(value)
        })
    }

    fn read_skill(&self, req: ReadSkillRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let name = req.name.trim();
            if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
                return Err(CodeModeError::PolicyDenied {
                    tool: "tools.readSkill".to_string(),
                    reason: "invalid skill name".to_string(),
                });
            }
            for dir in &self.skill_dirs {
                let expanded = workbee_core::expand_tilde(dir, self.home_dir.as_deref());
                let base = if expanded.is_absolute() {
                    expanded
                } else {
                    self.workspace.join(expanded)
                };
                for candidate in [
                    base.join(name).join("SKILL.md"),
                    base.join(format!("{name}.md")),
                ] {
                    if candidate.is_file() {
                        let content =
                            tokio::fs::read_to_string(&candidate)
                                .await
                                .map_err(|source| {
                                    CodeModeError::Core(workbee_core::CoreError::Io {
                                        path: candidate.clone(),
                                        source,
                                    })
                                })?;
                        return Ok(json!({
                            "name": name,
                            "path": candidate.to_string_lossy(),
                            "content": content,
                        }));
                    }
                }
            }
            Err(CodeModeError::HostToolError {
                tool: "tools.readSkill".to_string(),
                message: format!("skill '{name}' not found in configured skill_dirs"),
            })
        })
    }

    fn read_spill(&self, req: ReadSpillRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let id = req.id.trim();
            if id.is_empty()
                || id.contains('/')
                || id.contains('\\')
                || id.contains("..")
                || id.contains('\0')
            {
                return Err(CodeModeError::PolicyDenied {
                    tool: "tools.readSpill".to_string(),
                    reason: format!("invalid spill id '{}'", req.id),
                });
            }
            let candidate = self.spills_dir.join(id);
            let canonical_root = tokio::fs::canonicalize(&self.spills_dir)
                .await
                .map_err(|_| CodeModeError::HostToolError {
                    tool: "tools.readSpill".to_string(),
                    message: format!("spill '{id}' not found"),
                })?;
            let canonical_file = tokio::fs::canonicalize(&candidate).await.map_err(|_| {
                CodeModeError::HostToolError {
                    tool: "tools.readSpill".to_string(),
                    message: format!("spill '{id}' not found"),
                }
            })?;
            if !canonical_file.starts_with(&canonical_root) {
                return Err(CodeModeError::PolicyDenied {
                    tool: "tools.readSpill".to_string(),
                    reason: "spill path escaped session spill directory".to_string(),
                });
            }
            let text = tokio::fs::read_to_string(&canonical_file)
                .await
                .map_err(|source| {
                    CodeModeError::Core(workbee_core::CoreError::Io {
                        path: canonical_file.clone(),
                        source,
                    })
                })?;
            let max_spill_read_lines = self.spill_read_max_lines.max(1);
            let lines: Vec<&str> = text.lines().collect();
            let total_lines = lines.len();
            let start = req.start_line.unwrap_or(1).max(1);
            let requested_end = req
                .end_line
                .unwrap_or_else(|| start.saturating_add(max_spill_read_lines - 1))
                .max(start);
            // Clamp to what actually exists: an empty spill reports `endLine: 0`, and a start
            // past the last line reports `endLine: total_lines` with empty content, rather than
            // claiming a line beyond the file.
            let end = if total_lines == 0 {
                0
            } else if start > total_lines {
                total_lines
            } else {
                requested_end
                    .min(start.saturating_add(max_spill_read_lines - 1))
                    .min(total_lines)
            };
            let selected: Vec<&str> = lines
                .iter()
                .enumerate()
                .filter(|(index, _)| index + 1 >= start && *index < end)
                .map(|(_, line)| *line)
                .collect();
            let mut value = json!({
                "id": id,
                "startLine": start,
                "endLine": end,
                "totalLines": total_lines,
                "content": selected.join("\n"),
            });
            let decision = self.exploration_check(
                &format!("readSpill:{id}"),
                Some(read_range(req.start_line, req.end_line)),
            );
            apply_exploration_decision(&mut value, decision, "tools.readSpill")?;
            Ok(value)
        })
    }

    fn git_status(&self) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let tool = "tools.gitStatus";
            let args = Value::Object(serde_json::Map::new());
            let key = self
                .cache_key("gitStatus", &args)
                .map_err(CodeModeError::Core)?;
            if let Some(mut value) = self.cached(&key) {
                let decision = self.exploration_check("gitStatus", None);
                apply_exploration_decision(&mut value, decision, tool)?;
                return Ok(value);
            }

            let output = self
                .run_git_readonly(
                    tool,
                    &[
                        "status",
                        "--porcelain=v1",
                        "-z",
                        "--branch",
                        "--untracked-files=normal",
                    ],
                )
                .await?;
            if output.truncated {
                return Err(CodeModeError::HostToolError {
                    tool: tool.to_string(),
                    message: "git status output is too large to inspect safely".to_string(),
                });
            }
            let raw = require_utf8(tool, &output.stdout)?;
            let report =
                parse_git_status_z(raw).map_err(|message| CodeModeError::HostToolError {
                    tool: tool.to_string(),
                    message,
                })?;

            let mut entries = Vec::new();
            let mut filtered_sensitive = 0usize;
            for entry in report.entries {
                if self.policy.is_sensitive(Path::new(&entry.path))
                    || entry
                        .orig_path
                        .as_deref()
                        .is_some_and(|orig| self.policy.is_sensitive(Path::new(orig)))
                {
                    filtered_sensitive += 1;
                    continue;
                }
                let mut value = json!({ "status": entry.status, "path": entry.path });
                if let Some(orig) = entry.orig_path {
                    value["origPath"] = Value::String(orig);
                }
                entries.push(value);
            }
            let total = entries.len();
            let mut value = json!({
                "branch": report.branch,
                "upstream": report.upstream,
                "ahead": report.ahead,
                "behind": report.behind,
                "entries": entries,
                "total": total,
                "filteredSensitive": filtered_sensitive,
            });
            self.remember(key, &value);
            let decision = self.exploration_check("gitStatus", None);
            apply_exploration_decision(&mut value, decision, tool)?;
            Ok(value)
        })
    }

    fn git_diff(&self, req: GitDiffRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let tool = "tools.gitDiff";
            let path = req
                .path
                .as_deref()
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(str::to_string);
            if let Some(path) = path.as_deref() {
                self.policy.check_read(Path::new(path))?;
            }
            let base = req
                .base
                .as_deref()
                .map(str::trim)
                .filter(|base| !base.is_empty())
                .map(str::to_string);
            if let Some(base) = base.as_deref() {
                validate_git_revision(base).map_err(|message| CodeModeError::HostToolError {
                    tool: tool.to_string(),
                    message,
                })?;
            }
            let args = json!({ "path": path, "staged": req.staged, "base": base });
            let key = self
                .cache_key("gitDiff", &args)
                .map_err(CodeModeError::Core)?;
            if let Some(mut value) = self.cached(&key) {
                let decision =
                    self.exploration_check(&git_diff_target(&path, req.staged, &base), None);
                apply_exploration_decision(&mut value, decision, tool)?;
                return Ok(value);
            }

            // Read-only revision arguments; `--` keeps a path that looks like an option from
            // being parsed as one.
            let mut diff_args: Vec<String> = vec![
                "diff".to_string(),
                "--no-color".to_string(),
                "--no-ext-diff".to_string(),
                "--no-textconv".to_string(),
            ];
            if req.staged {
                diff_args.push("--cached".to_string());
            }
            if let Some(base) = &base {
                diff_args.push(base.clone());
            }
            diff_args.push("--".to_string());
            if let Some(path) = &path {
                diff_args.push(path.clone());
            }
            let diff_refs: Vec<&str> = diff_args.iter().map(String::as_str).collect();
            let diff = self.run_git_readonly(tool, &diff_refs).await?;
            // Sections are filtered by their own header paths (both sides, so a rename or copy
            // out of a sensitive path disappears entirely) instead of trusting a name listing.
            let rendered = String::from_utf8_lossy(&diff.stdout);
            let (kept, filtered_sensitive, files) = filter_diff_sections(&rendered, |entry| {
                self.policy.is_sensitive(Path::new(entry))
            });
            let (diff_text, display_truncated) = bounded_text(&kept, GIT_TOOL_MAX_DIFF_BYTES);

            let total = files.len();
            let mut value = json!({
                "path": path,
                "staged": req.staged,
                "base": base,
                "files": files,
                "total": total,
                "filteredSensitive": filtered_sensitive,
                "diff": diff_text,
                "truncated": diff.truncated || display_truncated,
            });
            self.remember(key, &value);
            let decision = self.exploration_check(&git_diff_target(&path, req.staged, &base), None);
            apply_exploration_decision(&mut value, decision, tool)?;
            Ok(value)
        })
    }

    fn git_log(&self, req: GitLogRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            let tool = "tools.gitLog";
            let path = req
                .path
                .as_deref()
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(str::to_string);
            if let Some(path) = path.as_deref() {
                self.policy.check_read(Path::new(path))?;
            }
            let limit = req
                .limit
                .unwrap_or(GIT_LOG_DEFAULT_LIMIT)
                .clamp(1, GIT_LOG_MAX_LIMIT);
            let args = json!({ "limit": limit, "path": path });
            let key = self
                .cache_key("gitLog", &args)
                .map_err(CodeModeError::Core)?;
            if let Some(mut value) = self.cached(&key) {
                let decision = self.exploration_check(&git_log_target(limit, &path), None);
                apply_exploration_decision(&mut value, decision, tool)?;
                return Ok(value);
            }

            // One extra commit detects truncation without a second invocation.
            let max_count = format!("-n{}", limit.saturating_add(1));
            let mut log_args: Vec<String> = vec![
                "log".to_string(),
                "-z".to_string(),
                "--no-color".to_string(),
                "--no-show-signature".to_string(),
                format!("--format={GIT_LOG_FORMAT}"),
                max_count,
            ];
            if let Some(path) = &path {
                log_args.push("--".to_string());
                log_args.push(path.clone());
            }
            let log_refs: Vec<&str> = log_args.iter().map(String::as_str).collect();
            let output = self.run_git_readonly(tool, &log_refs).await?;
            if output.truncated {
                return Err(CodeModeError::HostToolError {
                    tool: tool.to_string(),
                    message: "git log output is too large to inspect safely".to_string(),
                });
            }
            let raw = require_utf8(tool, &output.stdout)?;
            let mut commits =
                parse_git_log_z(raw).map_err(|message| CodeModeError::HostToolError {
                    tool: tool.to_string(),
                    message,
                })?;
            let truncated = commits.len() > limit;
            commits.truncate(limit);

            let total = commits.len();
            let mut value = json!({
                "commits": commits,
                "total": total,
                "limit": limit,
                "path": path,
                "truncated": truncated,
            });
            self.remember(key, &value);
            let decision = self.exploration_check(&git_log_target(limit, &path), None);
            apply_exploration_decision(&mut value, decision, tool)?;
            Ok(value)
        })
    }

    fn apply_patch(&self, req: ApplyPatchRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            self.exploration_mutation();
            let sections = split_patch_sections(&req.patch);
            if sections.is_empty() {
                return Err(CodeModeError::HostToolError {
                    tool: "tools.applyPatch".to_string(),
                    message: "patch is empty".to_string(),
                });
            }
            let pin = req.path.trim();

            // Resolve every section's target and validate each distinct file (read + write,
            // i.e. scope and sensitive paths) before touching the filesystem.
            let mut targets: Vec<(PathBuf, String)> = Vec::new();
            let mut section_target: Vec<usize> = Vec::with_capacity(sections.len());
            for (index, section) in sections.iter().enumerate() {
                if section.deletes_file {
                    return Err(CodeModeError::HostToolError {
                        tool: "tools.applyPatch".to_string(),
                        message: format!(
                            "patch section {} deletes a file; use tools.deleteFile",
                            index + 1
                        ),
                    });
                }
                if section.target.is_some() && !section.has_hunk {
                    return Err(CodeModeError::HostToolError {
                        tool: "tools.applyPatch".to_string(),
                        message: format!(
                            "patch section {} has file headers but no hunks",
                            index + 1
                        ),
                    });
                }
                let name = match (pin, section.target.as_deref()) {
                    ("", None) => {
                        return Err(CodeModeError::HostToolError {
                            tool: "tools.applyPatch".to_string(),
                            message: format!(
                                "patch section {} has no file header; pass path for a headerless patch",
                                index + 1
                            ),
                        });
                    }
                    ("", Some(target)) => target.to_string(),
                    (path, Some(target)) if target != path => {
                        return Err(CodeModeError::HostToolError {
                            tool: "tools.applyPatch".to_string(),
                            message: format!(
                                "patch section {} targets '{target}' but path is '{path}'; omit path for a multi-file patch",
                                index + 1
                            ),
                        });
                    }
                    (path, _) => path.to_string(),
                };
                let resolved = self.policy.check_read(Path::new(&name))?;
                self.policy.check_write(Path::new(&name))?;
                let position = match targets.iter().position(|(path, _)| *path == resolved) {
                    Some(position) => position,
                    None => {
                        targets.push((resolved, name));
                        targets.len() - 1
                    }
                };
                section_target.push(position);
            }

            // Load every pre-image and apply all sections in memory. Nothing is written unless
            // every section applies cleanly to every file.
            let mut working: Vec<WorkingFile> = Vec::with_capacity(targets.len());
            for (path, name) in targets {
                let original = match tokio::fs::read_to_string(&path).await {
                    Ok(text) => Some(text),
                    Err(source) if source.kind() == std::io::ErrorKind::NotFound => None,
                    Err(source) => {
                        return Err(CodeModeError::Core(workbee_core::CoreError::Io {
                            path,
                            source,
                        }));
                    }
                };
                working.push(WorkingFile {
                    name,
                    path,
                    text: original.clone().unwrap_or_default(),
                    original,
                });
            }

            for (section, position) in sections.iter().zip(&section_target) {
                let file = &mut working[*position];
                let is_new_file = file.original.is_none() || section.creates_file;
                if section.creates_file && file.original.as_deref().is_some_and(|t| !t.is_empty()) {
                    return Err(CodeModeError::HostToolError {
                        tool: "tools.applyPatch".to_string(),
                        message: format!(
                            "{}: file already exists; patch it without a creation header",
                            file.name
                        ),
                    });
                }
                let updated = apply_unified_patch(&file.text, &section.text, is_new_file).map_err(
                    |message| CodeModeError::HostToolError {
                        tool: "tools.applyPatch".to_string(),
                        message: format!("{}: {message}", file.name),
                    },
                )?;
                file.text = updated;
            }

            // Stage every file first, then commit the renames as one unit.
            let mut staged = Vec::with_capacity(working.len());
            for file in &working {
                match self.stage_file(&file.path, &file.text).await {
                    Ok(temp) => staged.push(StagedWrite {
                        path: file.path.clone(),
                        temp,
                        original: file.original.clone(),
                    }),
                    Err(err) => {
                        for write in staged {
                            let _ = tokio::fs::remove_file(&write.temp).await;
                        }
                        return Err(err);
                    }
                }
            }
            self.commit_staged_writes(staged).await?;

            let total = working.len();
            let entries: Vec<Value> = working
                .iter()
                .map(|file| {
                    json!({
                        "path": file.name,
                        "bytes": file.text.len(),
                        "created": file.original.is_none(),
                    })
                })
                .collect();
            let mut value = json!({ "files": entries, "total": total });
            if total == 1 {
                // Preserve the single-file result shape older callers rely on.
                let only = value["files"][0].clone();
                value["path"] = only["path"].clone();
                value["bytes"] = only["bytes"].clone();
                value["created"] = only["created"].clone();
            }
            Ok(value)
        })
    }

    fn edit_file(&self, req: EditFileRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            self.exploration_mutation();
            let path = self.policy.check_read(Path::new(&req.path))?;
            self.policy.check_write(Path::new(&req.path))?;
            let (original, is_new_file) = match tokio::fs::read_to_string(&path).await {
                Ok(text) => (text, false),
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                    (String::new(), true)
                }
                Err(source) => {
                    return Err(CodeModeError::Core(workbee_core::CoreError::Io {
                        path: path.clone(),
                        source,
                    }));
                }
            };

            let (updated, replacements, edits_applied) = match &req.edits {
                Some(edits) => {
                    if !req.old_text.is_empty()
                        || !req.new_text.is_empty()
                        || req.replace_all
                        || req.expected_line.is_some()
                    {
                        return Err(CodeModeError::HostToolError {
                            tool: "tools.editFile".to_string(),
                            message: "pass either edits or oldText/newText, not both".to_string(),
                        });
                    }
                    let (text, count) = apply_edit_operations(&original, edits, &req.path)?;
                    (text, count, edits.len())
                }
                None => {
                    if req.old_text.is_empty() {
                        if !is_new_file && !original.is_empty() {
                            return Err(CodeModeError::HostToolError {
                                tool: "tools.editFile".to_string(),
                                message: format!(
                                    "oldText is empty but '{}' already exists and is non-empty; provide oldText to replace",
                                    req.path
                                ),
                            });
                        }
                        (req.new_text.clone(), 1usize, 1usize)
                    } else {
                        let operation = EditOperation {
                            old_text: req.old_text.clone(),
                            new_text: req.new_text.clone(),
                            replace_all: req.replace_all,
                            expected_line: req.expected_line,
                        };
                        let (text, count) = apply_edit_operations(
                            &original,
                            std::slice::from_ref(&operation),
                            &req.path,
                        )?;
                        (text, count, 1usize)
                    }
                }
            };

            // The whole file is written once, so a failing edit never leaves a partial result.
            self.write_file_atomic(&path, &updated).await?;
            Ok(json!({
                "path": req.path,
                "bytes": updated.len(),
                "replacements": replacements,
                "edits": edits_applied,
                "created": is_new_file,
            }))
        })
    }

    fn write_file(&self, req: WriteFileRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            self.exploration_mutation();
            let path = self.policy.check_write(Path::new(&req.path))?;
            let existed = tokio::fs::metadata(&path).await.is_ok();
            self.write_file_atomic(&path, &req.content).await?;
            Ok(json!({
                "path": req.path,
                "bytes": req.content.len(),
                "created": !existed,
            }))
        })
    }

    fn delete_file(&self, req: DeleteFileRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            self.exploration_mutation();
            let path = self.policy.check_write(Path::new(&req.path))?;
            match tokio::fs::remove_file(&path).await {
                Ok(()) => {
                    self.invalidate_path(&path);
                    Ok(json!({ "path": req.path, "deleted": true }))
                }
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                    Ok(json!({ "path": req.path, "deleted": false }))
                }
                Err(source) => Err(CodeModeError::Core(workbee_core::CoreError::Io {
                    path,
                    source,
                })),
            }
        })
    }

    fn move_file(&self, req: MoveFileRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            self.exploration_mutation();
            let from = self.policy.check_write(Path::new(&req.from))?;
            let to = self.policy.check_write(Path::new(&req.to))?;
            // Policy checks cover only the two paths, so a directory move would carry entries
            // that were never checked; overwriting would silently drop the target's content.
            let is_regular_file = tokio::fs::symlink_metadata(&from)
                .await
                .is_ok_and(|meta| meta.file_type().is_file());
            if !is_regular_file {
                return Err(CodeModeError::HostToolError {
                    tool: "tools.moveFile".to_string(),
                    message: format!("source '{}' is not a regular file", req.from),
                });
            }
            if tokio::fs::symlink_metadata(&to).await.is_ok() {
                return Err(CodeModeError::HostToolError {
                    tool: "tools.moveFile".to_string(),
                    message: format!(
                        "target '{}' already exists; delete it first to replace it",
                        req.to
                    ),
                });
            }
            if let Some(parent) = to.parent() {
                tokio::fs::create_dir_all(parent).await.map_err(|source| {
                    CodeModeError::Core(workbee_core::CoreError::Io {
                        path: parent.to_path_buf(),
                        source,
                    })
                })?;
            }
            tokio::fs::rename(&from, &to).await.map_err(|source| {
                CodeModeError::Core(workbee_core::CoreError::Io {
                    path: from.clone(),
                    source,
                })
            })?;
            // Both ends changed identity: the source is gone and the target now has new content.
            self.invalidate_path(&from);
            self.invalidate_path(&to);
            Ok(json!({ "from": req.from, "to": req.to, "moved": true }))
        })
    }

    fn run_preset(&self, req: RunPresetRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            self.policy.check_run_preset(&req.preset)?;
            if !PresetsConfig::is_readonly_preset(&req.preset) {
                self.exploration_mutation();
            }
            let permit = self.scheduler.acquire_exec().await.map_err(|err| {
                CodeModeError::HostToolError {
                    tool: "tools.runPreset".to_string(),
                    message: err.to_string(),
                }
            })?;
            self.meter
                .add_exec_queue_wait(permit.queue_wait().as_millis() as u64);
            self.meter
                .add_ram_throttle(permit.ram_wait().as_millis() as u64);
            let request = PresetRequest {
                preset: req.preset.clone(),
                args: req.args.clone(),
                env: self.env.clone(),
                timeout: preset_timeout(self.preset_timeout, self.session_deadline),
                max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            };
            let output = self
                .sandbox
                .run_preset(&request, self.cancel.child_token())
                .await
                .map_err(|err| CodeModeError::HostToolError {
                    tool: "tools.runPreset".to_string(),
                    message: err.to_string(),
                })?;
            if output.cancelled {
                return Err(CodeModeError::Cancelled);
            }
            // Preset output is bounded exactly like `execute_code` output: a 1 MiB `cargo test`
            // log must never be pasted straight into the model's context.
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let mut spilled = Vec::new();
            let stdout_text =
                self.spill_preset_stream("runPreset-stdout", "stdout", &stdout, &mut spilled)?;
            let stderr_text =
                self.spill_preset_stream("runPreset-stderr", "stderr", &stderr, &mut spilled)?;
            // A read-only preset (`git status`, `rg`, `ls`, ...) cannot have changed the worktree,
            // so it keeps every cached file text and query result warm. Mutating presets (`cargo
            // fmt`, `git commit`, `make`, ...) may rewrite arbitrary files: file text revalidates
            // itself through its stamp, only query answers have to be recomputed.
            if !PresetsConfig::is_readonly_preset(&req.preset) {
                self.cache.invalidate_search_results(&self.workspace);
            }
            let mut value = json!({
                "preset": req.preset,
                "exitCode": output.exit_code,
                "stdout": stdout_text,
                "stderr": stderr_text,
                "timedOut": output.timed_out,
                "stdoutTruncated": output.stdout_truncated,
                "stderrTruncated": output.stderr_truncated,
            });
            if !spilled.is_empty() {
                value["spilled"] = Value::Array(spilled);
                value["hint"] = json!(
                    "Long output was written to the session spill directory; call \
                     tools.readSpill({ id, startLine, endLine }) with one of the spilled stream \
                     ids to read the rest before the session ends."
                );
            }
            Ok(value)
        })
    }

    fn publish_pr(&self, req: PublishPrRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            self.exploration_mutation();
            if self.policy.profile() != PolicyProfile::Editor || !self.can_publish_pr {
                return Err(CodeModeError::PolicyDenied {
                    tool: "tools.publishPr".to_string(),
                    reason: "publishPr requires an isolated editor worktree or a reused linked \
                             worktree"
                        .to_string(),
                });
            }
            // An explicit `branchName` decides where the PR branch is pushed; without one the
            // branch the session is bound to is used.
            let branch = publish_branch(req.branch_name.as_deref(), self.branch_name.as_deref())?;

            let commit_message = req.commit_message.trim().to_string();
            let title = req.title.trim().to_string();
            let body = req.body.unwrap_or_default().trim().to_string();
            validate_publish_text("commitMessage", &commit_message)?;
            validate_publish_text("title", &title)?;
            validate_publish_text("body", &body)?;

            let base_branch = match req.base_branch {
                Some(raw) => {
                    let trimmed = raw.trim().to_string();
                    validate_branch_arg("baseBranch", &trimmed)?;
                    Some(trimmed)
                }
                None => None,
            };
            let draft = req.draft.unwrap_or(false);

            let workspace = self.workspace.clone();
            let policy = Arc::clone(&self.policy);
            let base_commit = self.base_commit.clone();

            let result = tokio::task::spawn_blocking(move || {
                publish_worktree_pr(
                    &workspace,
                    &policy,
                    &branch,
                    base_commit.as_deref(),
                    &commit_message,
                    &title,
                    &body,
                    base_branch.as_deref(),
                    draft,
                )
            })
            .await
            .map_err(|err| CodeModeError::HostToolError {
                tool: "tools.publishPr".to_string(),
                message: format!("publish task failed: {err}"),
            })??;

            if let Some(url) = result.get("prUrl").and_then(Value::as_str)
                && let Ok(mut slot) = self.published_pr.lock()
            {
                *slot = Some(url.to_string());
            }
            // Publishing pushes the branch and may move `HEAD`, so nothing this worktree cached
            // is trusted afterwards.
            self.cache.invalidate_workspace(&self.workspace);
            Ok(result)
        })
    }
}

/// Slices `text` to the 1-based inclusive line range `[start_line, end_line]`.
///
/// Returns the selected lines joined by `\n`, the clamped start, the clamped end, and the file's
/// total line count. Out-of-range requests clamp instead of failing, which is what the previous
/// per-range cache lookups did.
fn slice_lines(
    text: &str,
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> (String, usize, usize, usize) {
    let lines: Vec<&str> = text.lines().collect();
    let start = start_line.unwrap_or(1).max(1);
    let end = end_line.unwrap_or(lines.len().max(1)).max(start);
    let selected: Vec<&str> = lines
        .iter()
        .enumerate()
        .filter(|(index, _)| index + 1 >= start && *index < end)
        .map(|(_, line)| *line)
        .collect();
    (selected.join("\n"), start, end, lines.len())
}

/// NUL-separated `git log` record: full hash, short hash, author, author date, subject.
const GIT_LOG_FORMAT: &str = "%H%x1f%h%x1f%an%x1f%aI%x1f%s";

/// Exploration identity of one `tools.gitDiff` call.
fn git_diff_target(path: &Option<String>, staged: bool, base: &Option<String>) -> String {
    format!(
        "gitDiff:{}|{staged}|{}",
        path.as_deref().unwrap_or(""),
        base.as_deref().unwrap_or("")
    )
}

/// Exploration identity of one `tools.gitLog` call.
fn git_log_target(limit: usize, path: &Option<String>) -> String {
    format!("gitLog:{limit}|{}", path.as_deref().unwrap_or(""))
}

/// 1-based inclusive line range one read request covers.
///
/// A missing end line means "to the end of the file", which [`workbee_core::guard::WHOLE_FILE_RANGE`]
/// represents as `usize::MAX` so overlap comparisons stay exact.
fn read_range(start_line: Option<usize>, end_line: Option<usize>) -> (usize, usize) {
    let start = start_line.unwrap_or(1).max(1);
    (start, end_line.unwrap_or(usize::MAX).max(start))
}

/// Combines two exploration decisions, keeping the most severe one (and its hint).
fn combine_exploration(current: NoOpDecision, next: NoOpDecision) -> NoOpDecision {
    fn severity(decision: &NoOpDecision) -> u8 {
        match decision {
            NoOpDecision::Allow => 0,
            NoOpDecision::Hint { .. } => 1,
            NoOpDecision::Blocked { .. } => 2,
        }
    }
    if severity(&next) >= severity(&current) {
        next
    } else {
        current
    }
}

/// Attaches a steering hint to a host tool result, or turns a block into its error.
fn apply_exploration_decision(
    value: &mut Value,
    decision: NoOpDecision,
    tool: &str,
) -> Result<(), CodeModeError> {
    match decision {
        NoOpDecision::Allow => Ok(()),
        NoOpDecision::Hint { hint, .. } => {
            if let Some(object) = value.as_object_mut() {
                object.insert("explorationHint".to_string(), Value::String(hint));
            }
            Ok(())
        }
        NoOpDecision::Blocked { hint, .. } => Err(CodeModeError::HostToolError {
            tool: tool.to_string(),
            message: hint,
        }),
    }
}

/// Decodes git stdout strictly: metadata that is parsed must not be silently mangled.
fn require_utf8<'a>(tool: &str, raw: &'a [u8]) -> Result<&'a str, CodeModeError> {
    std::str::from_utf8(raw).map_err(|err| CodeModeError::HostToolError {
        tool: tool.to_string(),
        message: format!("git output is not valid UTF-8: {err}"),
    })
}

/// Caps display text at `max_bytes`, keeping whole lines and character boundaries.
fn bounded_text(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_string(), false);
    }
    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut kept = &text[..cut];
    if let Some(position) = kept.rfind('\n') {
        kept = &kept[..=position];
    }
    (kept.to_string(), true)
}

/// Keeps only the diff sections whose old and new paths are both allowed.
///
/// Returns the kept diff text, how many sections were dropped as sensitive, and the new path of
/// every kept section. A header that cannot be parsed unambiguously drops its section: an
/// unvetted path is never rendered.
fn filter_diff_sections(
    diff: &str,
    is_sensitive: impl Fn(&str) -> bool,
) -> (String, usize, Vec<String>) {
    let mut kept = String::new();
    let mut dropped = 0usize;
    let mut files = Vec::new();
    let mut saw_section = false;
    let mut include_current = false;
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            saw_section = true;
            include_current = match parse_diff_git_header(rest) {
                Some((old, new)) if !is_sensitive(&old) && !is_sensitive(&new) => {
                    files.push(new);
                    true
                }
                Some(_) => {
                    dropped += 1;
                    false
                }
                None => {
                    dropped += 1;
                    false
                }
            };
        }
        // Anything before the first section header is preamble, not file content.
        if saw_section && include_current {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    (kept, dropped, files)
}

/// Splits `a/<old> b/<new>` (or its C-quoted form) from a `diff --git` header line.
///
/// Returns `None` when the paths are ambiguous or not valid UTF-8, so the caller drops the
/// section instead of guessing which file it belongs to.
fn parse_diff_git_header(rest: &str) -> Option<(String, String)> {
    if rest.starts_with('"') {
        let (old, rest) = parse_c_quoted_path(rest)?;
        let (new, _) = parse_c_quoted_path(rest.trim_start())?;
        return Some((
            strip_diff_side(&old)?.to_string(),
            strip_diff_side(&new)?.to_string(),
        ));
    }
    // More than one ` b/` makes the split ambiguous (either path could contain it).
    if rest.matches(" b/").count() != 1 {
        return None;
    }
    let (old, new) = rest.rsplit_once(" b/")?;
    let old = old.strip_prefix("a/")?;
    Some((old.to_string(), new.to_string()))
}

/// Strips the `a/` or `b/` prefix git puts on header paths.
fn strip_diff_side(path: &str) -> Option<&str> {
    path.strip_prefix("a/").or_else(|| path.strip_prefix("b/"))
}

/// Parses one C-quoted path at the start of `rest`, returning the path and the remainder.
fn parse_c_quoted_path(rest: &str) -> Option<(String, &str)> {
    let mut chars = rest.char_indices();
    if chars.next()?.1 != '"' {
        return None;
    }
    let mut bytes: Vec<u8> = Vec::new();
    while let Some((index, ch)) = chars.next() {
        match ch {
            '"' => {
                let path = String::from_utf8(bytes).ok()?;
                return Some((path, &rest[index + 1..]));
            }
            '\\' => {
                let (_, escape) = chars.next()?;
                match escape {
                    'a' => bytes.push(0x07),
                    'b' => bytes.push(0x08),
                    'f' => bytes.push(0x0c),
                    'n' => bytes.push(b'\n'),
                    'r' => bytes.push(b'\r'),
                    't' => bytes.push(b'\t'),
                    'v' => bytes.push(0x0b),
                    '\\' => bytes.push(b'\\'),
                    '"' => bytes.push(b'"'),
                    digit @ '0'..='7' => {
                        let mut value = digit.to_digit(8)? as u8;
                        for _ in 0..2 {
                            match chars.clone().next() {
                                Some((_, next @ '0'..='7')) => {
                                    chars.next();
                                    value = value
                                        .checked_mul(8)?
                                        .checked_add(next.to_digit(8)? as u8)?;
                                }
                                _ => break,
                            }
                        }
                        bytes.push(value);
                    }
                    _ => return None,
                }
            }
            other => {
                let mut buffer = [0u8; 4];
                bytes.extend_from_slice(other.encode_utf8(&mut buffer).as_bytes());
            }
        }
    }
    None
}

/// One parsed `git status --porcelain=v1 -z` record.
struct GitStatusEntry {
    status: String,
    path: String,
    orig_path: Option<String>,
}

/// Parsed `git status --porcelain=v1 -z --branch` output.
#[derive(Default)]
struct GitStatusReport {
    branch: Option<String>,
    upstream: Option<String>,
    ahead: u64,
    behind: u64,
    entries: Vec<GitStatusEntry>,
}

/// Parses `git status --porcelain=v1 -z --branch` output.
fn parse_git_status_z(raw: &str) -> Result<GitStatusReport, String> {
    let mut report = GitStatusReport::default();
    let mut records = raw.split('\0');
    while let Some(record) = records.next() {
        if record.is_empty() {
            continue;
        }
        if let Some(header) = record.strip_prefix("## ") {
            parse_git_branch_header(header, &mut report);
            continue;
        }
        let bytes = record.as_bytes();
        if bytes.len() < 4 || bytes[2] != b' ' {
            return Err(format!(
                "unexpected git status entry '{}'",
                record.escape_debug()
            ));
        }
        let status = record
            .get(..2)
            .ok_or_else(|| "git status entry is not valid UTF-8".to_string())?
            .trim()
            .to_string();
        let path = record
            .get(3..)
            .ok_or_else(|| "git status entry is not valid UTF-8".to_string())?
            .to_string();
        // Rename (`R`) and copy (`C`) records carry the original path as the next NUL field.
        let orig_path = if status.contains('R') || status.contains('C') {
            records
                .next()
                .filter(|orig| !orig.is_empty())
                .map(str::to_string)
        } else {
            None
        };
        report.entries.push(GitStatusEntry {
            status,
            path,
            orig_path,
        });
    }
    Ok(report)
}

/// Parses the part of the `## ` header after the marker.
fn parse_git_branch_header(header: &str, report: &mut GitStatusReport) {
    if let Some(branch) = header.strip_prefix("No commits yet on ") {
        report.branch = Some(branch.trim().to_string());
        return;
    }
    if header.starts_with("HEAD (no branch)") {
        return;
    }
    let (head, tail) = match header.split_once("...") {
        Some((head, tail)) => (head, Some(tail)),
        None => (header, None),
    };
    let head = head.split(" [").next().unwrap_or(head).trim();
    if !head.is_empty() {
        report.branch = Some(head.to_string());
    }
    let Some(tail) = tail else {
        return;
    };
    let (name, annotation) = match tail.split_once(" [") {
        Some((name, annotation)) => (name.trim(), Some(annotation.trim_end_matches(']'))),
        None => (tail.trim(), None),
    };
    if !name.is_empty() && name != "(gone)" {
        report.upstream = Some(name.to_string());
    }
    if let Some(annotation) = annotation {
        for part in annotation.split(',') {
            let part = part.trim();
            if let Some(count) = part.strip_prefix("ahead ") {
                report.ahead = count.parse().unwrap_or(0);
            } else if let Some(count) = part.strip_prefix("behind ") {
                report.behind = count.parse().unwrap_or(0);
            }
        }
    }
}

/// Parses NUL-separated `git log -z` records produced by [`GIT_LOG_FORMAT`].
fn parse_git_log_z(raw: &str) -> Result<Vec<Value>, String> {
    let mut commits = Vec::new();
    for record in raw.split('\0').filter(|record| !record.is_empty()) {
        let mut fields = record.split('\x1f');
        let (Some(hash), Some(short), Some(author), Some(date)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err("unexpected git log record".to_string());
        };
        // The subject is the rest of the record; a literal separator inside it stays intact.
        let subject = fields.collect::<Vec<_>>().join("\x1f");
        commits.push(json!({
            "hash": hash,
            "shortHash": short,
            "author": author,
            "date": date,
            "subject": subject,
        }));
    }
    Ok(commits)
}

fn validate_publish_text(field: &str, text: &str) -> Result<(), CodeModeError> {
    if text.contains('\0') {
        return Err(CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: format!("{field} contains invalid NUL byte"),
        });
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("co-authored-by:") {
        return Err(CodeModeError::PolicyDenied {
            tool: "tools.publishPr".to_string(),
            reason: format!("{field} must not include Co-Authored-By trailers"),
        });
    }
    if contains_smilework_id(&lower) {
        return Err(CodeModeError::PolicyDenied {
            tool: "tools.publishPr".to_string(),
            reason: format!("{field} must not contain internal work tracking IDs"),
        });
    }
    Ok(())
}

fn contains_smilework_id(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    let prefix = b"work-";
    let mut i = 0;
    while i + prefix.len() + 8 <= bytes.len() {
        if &bytes[i..i + prefix.len()] == prefix {
            let hex_slice = &bytes[i + prefix.len()..i + prefix.len() + 8];
            if hex_slice.iter().all(|b| b.is_ascii_hexdigit())
                && bytes.get(i + prefix.len() + 8) == Some(&b'-')
            {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn is_forbidden_remote_path(rel_path: &str) -> bool {
    Path::new(rel_path).components().any(|component| {
        matches!(
            component.as_os_str().to_str(),
            Some(".ultrawork") | Some(".project-doc")
        )
    })
}

fn parse_porcelain_z_paths(raw: &[u8]) -> Result<Vec<String>, CodeModeError> {
    let mut paths = Vec::new();
    let mut iter = raw.split(|&b| b == 0).filter(|entry| !entry.is_empty());
    while let Some(entry) = iter.next() {
        if entry.len() < 4 || entry[2] != b' ' {
            return Err(CodeModeError::HostToolError {
                tool: "tools.publishPr".to_string(),
                message: "unexpected git status --porcelain=v1 -z entry".to_string(),
            });
        }
        let status_xy = &entry[..2];
        let path = String::from_utf8_lossy(&entry[3..]).into_owned();
        paths.push(path);
        // Rename (`R`) and copy (`C`) records carry the original path as the next NUL field.
        if (status_xy.contains(&b'R') || status_xy.contains(&b'C'))
            && let Some(orig) = iter.next()
        {
            paths.push(String::from_utf8_lossy(orig).into_owned());
        }
    }
    Ok(paths)
}

/// Rejects branch names that could be parsed as CLI flags or escape the ref namespace.
///
/// The push target (`branch`) additionally may not be a protected branch; a `baseBranch` may
/// legitimately be `main` or `master`, so only its shape is checked.
fn validate_branch_arg(label: &str, branch: &str) -> Result<(), CodeModeError> {
    let checked = if label == "branch" {
        workbee_core::validate_branch_name(branch)
    } else {
        workbee_core::validate_branch_syntax(branch)
    };
    checked.map_err(|reason| CodeModeError::HostToolError {
        tool: "tools.publishPr".to_string(),
        message: format!("invalid {label} '{branch}': {reason}"),
    })
}

/// Resolves the branch a `tools.publishPr` call pushes to.
///
/// An explicit `branchName` wins over the branch the session is bound to; either way the result
/// must be a usable, non-protected branch name.
fn publish_branch(explicit: Option<&str>, bound: Option<&str>) -> Result<String, CodeModeError> {
    let branch = match explicit {
        Some(raw) => raw.trim().to_string(),
        None => bound
            .map(str::trim)
            .filter(|b| !b.is_empty())
            .ok_or_else(|| CodeModeError::PolicyDenied {
                tool: "tools.publishPr".to_string(),
                reason: "publishPr requires a feature branch name".to_string(),
            })?
            .to_string(),
    };
    validate_branch_arg("branch", &branch)?;
    Ok(branch)
}

/// Lists the paths touched by commits between `base_commit` (or the whole history) and HEAD.
fn committed_paths_since(
    workspace: &Path,
    base_commit: Option<&str>,
) -> Result<Vec<String>, CodeModeError> {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C").arg(workspace).env("GIT_OPTIONAL_LOCKS", "0");
    match base_commit {
        Some(base) => {
            cmd.args(["diff", "--name-only", "-z", &format!("{base}..HEAD")]);
        }
        None => {
            // Works for root commits on newly initialized/orphan repositories as well.
            cmd.args([
                "diff-tree",
                "--no-commit-id",
                "--name-only",
                "-r",
                "-z",
                "--root",
                "HEAD",
            ]);
        }
    }
    let output = cmd.output().map_err(|err| CodeModeError::HostToolError {
        tool: "tools.publishPr".to_string(),
        message: format!("failed to list committed paths: {err}"),
    })?;
    if !output.status.success() {
        return Err(CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: format!(
                "git path listing failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        });
    }
    Ok(output
        .stdout
        .split(|&b| b == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| String::from_utf8_lossy(entry).into_owned())
        .collect())
}

/// Applies the dirty-worktree path rules to commits that are already on the branch.
fn ensure_committed_paths_allowed(
    workspace: &Path,
    policy: &PolicyEngine,
    base_commit: Option<&str>,
) -> Result<(), CodeModeError> {
    for rel in committed_paths_since(workspace, base_commit)? {
        if is_forbidden_remote_path(&rel) {
            return Err(CodeModeError::PolicyDenied {
                tool: "tools.publishPr".to_string(),
                reason: format!("refusing to publish internal/local path '{rel}'"),
            });
        }
        policy.check_write(Path::new(&rel))?;
    }
    Ok(())
}

fn commit_and_push_worktree(
    workspace: &Path,
    branch: &str,
    commit_message: &str,
    has_changes: bool,
) -> Result<String, CodeModeError> {
    if has_changes {
        run_host_cmd(workspace, "git", &["add", "-A", "--", "."])?;
        run_host_cmd(workspace, "git", &["commit", "-m", commit_message])?;
    }
    let commit_sha = head_sha(workspace)
        .map_err(|err| CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: err.to_string(),
        })?
        .ok_or_else(|| CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: "could not resolve HEAD commit SHA after commit".to_string(),
        })?;
    // Qualify the destination so pushing to an explicit override branch works even when that
    // branch does not exist locally or on `origin` yet.
    let remote_ref = if branch.starts_with("refs/") {
        branch.to_string()
    } else {
        format!("refs/heads/{branch}")
    };
    let refspec = format!("HEAD:{remote_ref}");
    run_host_cmd(workspace, "git", &["push", "-u", "origin", &refspec])?;
    Ok(commit_sha)
}

#[allow(clippy::too_many_arguments)]
fn publish_worktree_pr(
    workspace: &Path,
    policy: &PolicyEngine,
    branch: &str,
    base_commit: Option<&str>,
    commit_message: &str,
    title: &str,
    body: &str,
    base_branch: Option<&str>,
    draft: bool,
) -> Result<Value, CodeModeError> {
    validate_branch_arg("branch", branch)?;
    if let Some(base) = base_branch {
        validate_branch_arg("baseBranch", base)?;
    }
    let status_out = std::process::Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(["status", "--porcelain=v1", "-z", "-uall"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .map_err(|err| CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: format!("failed to inspect git status: {err}"),
        })?;
    if !status_out.status.success() {
        return Err(CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: format!(
                "git status failed: {}",
                String::from_utf8_lossy(&status_out.stderr).trim()
            ),
        });
    }

    let changed_paths = parse_porcelain_z_paths(&status_out.stdout)?;
    for rel in &changed_paths {
        if is_forbidden_remote_path(rel) {
            return Err(CodeModeError::PolicyDenied {
                tool: "tools.publishPr".to_string(),
                reason: format!("refusing to publish internal/local path '{rel}'"),
            });
        }
        policy.check_write(Path::new(rel))?;
    }

    let has_changes = !changed_paths.is_empty();
    if !has_changes {
        let head = head_sha(workspace).map_err(|err| CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: err.to_string(),
        })?;
        if head.is_none() || head.as_deref() == base_commit {
            return Err(CodeModeError::HostToolError {
                tool: "tools.publishPr".to_string(),
                message: "no worktree changes or new commits to publish".to_string(),
            });
        }
        ensure_committed_paths_allowed(workspace, policy, base_commit)?;
    }

    let commit_sha = commit_and_push_worktree(workspace, branch, commit_message, has_changes)?;

    if let Some(existing_url) = existing_pr_url(workspace, branch) {
        return Ok(json!({
            "commitSha": commit_sha,
            "branchName": branch,
            "baseBranch": base_branch,
            "prUrl": existing_url,
            "created": false,
        }));
    }

    let mut gh_args: Vec<&str> = vec![
        "pr", "create", "--head", branch, "--title", title, "--body", body,
    ];
    if let Some(base) = base_branch {
        gh_args.push("--base");
        gh_args.push(base);
    }
    if draft {
        gh_args.push("--draft");
    }
    let pr_stdout = run_host_cmd(workspace, "gh", &gh_args)?;
    let pr_url = pr_stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.starts_with("https://") || line.starts_with("http://"))
        .ok_or_else(|| CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: format!("gh pr create did not output a PR URL: {pr_stdout}"),
        })?
        .to_string();

    Ok(json!({
        "commitSha": commit_sha,
        "branchName": branch,
        "baseBranch": base_branch,
        "prUrl": pr_url,
        "created": true,
    }))
}

fn run_host_cmd(workspace: &Path, program: &str, args: &[&str]) -> Result<String, CodeModeError> {
    let output = std::process::Command::new(program)
        .current_dir(workspace)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GH_PROMPT_DISABLED", "1")
        .output()
        .map_err(|err| CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: format!("failed to run {program}: {err}"),
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(CodeModeError::HostToolError {
            tool: "tools.publishPr".to_string(),
            message: format!("{program} {} failed: {detail}", args.join(" ")),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn existing_pr_url(workspace: &Path, branch: &str) -> Option<String> {
    let output = std::process::Command::new("gh")
        .current_dir(workspace)
        .args(["pr", "view", branch, "--json", "url,state"])
        .env("GH_PROMPT_DISABLED", "1")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let parsed: Value = serde_json::from_slice(&output.stdout).ok()?;
    let state = parsed.get("state").and_then(Value::as_str)?;
    if !state.eq_ignore_ascii_case("OPEN") {
        return None;
    }
    parsed
        .get("url")
        .and_then(Value::as_str)
        .map(str::to_string)
}

#[cfg(test)]
mod publish_pr_tests {
    use super::*;
    use tempfile::tempdir;
    use workbee_core::{PolicyConfig, PresetsConfig};

    #[test]
    fn validate_publish_text_rejects_ai_trailers_and_work_ids() {
        assert!(validate_publish_text("commitMessage", "feat: add jwt auth").is_ok());
        assert!(
            validate_publish_text(
                "commitMessage",
                "feat: add jwt auth\n\nCo-Authored-By: Assistant <ai@example.com>"
            )
            .is_err()
        );
        assert!(
            validate_publish_text(
                "title",
                "feat: work-9eaf3355-cd84-46d4-9457-03b4d56c197c fix"
            )
            .is_err()
        );
        assert!(is_forbidden_remote_path(".ultrawork/state.md"));
        assert!(is_forbidden_remote_path(".project-doc/spec.md"));
        assert!(!is_forbidden_remote_path("src/lib.rs"));
    }

    #[test]
    fn parse_porcelain_z_handles_modified_untracked_and_renamed_paths() {
        let raw = b" M src/lib.rs\0?? tests/new_test.rs\0R  src/new_name.rs\0src/old_name.rs\0";
        let paths = parse_porcelain_z_paths(raw).expect("parse");
        assert_eq!(
            paths,
            vec![
                "src/lib.rs",
                "tests/new_test.rs",
                "src/new_name.rs",
                "src/old_name.rs",
            ]
        );
    }

    #[test]
    fn publish_worktree_pr_rejects_out_of_scope_and_internal_paths() {
        let ws = tempdir().expect("ws");
        std::process::Command::new("git")
            .arg("-C")
            .arg(ws.path())
            .args(["init", "-q"])
            .status()
            .expect("git init");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir");
        std::fs::write(ws.path().join("src/a.rs"), "pub fn a() {}\n").expect("write");
        std::fs::write(ws.path().join("README.md"), "# hi\n").expect("write");

        let policy = PolicyEngine::new(PolicyConfig {
            profile: PolicyProfile::Editor,
            worktree_root: ws.path().to_path_buf(),
            scope_paths: vec!["src/**".to_string()],
            session_temp_dir: None,
            allow_in_place: false,
            allow_network: false,
            presets: PresetsConfig::default(),
            mcp_allowlist: std::collections::BTreeSet::new(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
        })
        .expect("policy");

        let err = publish_worktree_pr(
            ws.path(),
            &policy,
            "feat/test",
            None,
            "feat: update",
            "feat: update",
            "",
            None,
            false,
        )
        .expect_err("README.md outside src/** must be rejected");
        assert!(matches!(err, CodeModeError::Core(_)), "{err:?}");
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn editor_policy(root: &Path, scope: &[&str]) -> PolicyEngine {
        PolicyEngine::new(PolicyConfig {
            profile: PolicyProfile::Editor,
            worktree_root: root.to_path_buf(),
            scope_paths: scope.iter().map(|s| s.to_string()).collect(),
            session_temp_dir: None,
            allow_in_place: false,
            allow_network: false,
            presets: PresetsConfig::default(),
            mcp_allowlist: std::collections::BTreeSet::new(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
        })
        .expect("policy")
    }

    #[test]
    fn publish_worktree_pr_rejects_flag_like_branch_names() {
        let ws = tempdir().expect("ws");
        let policy = editor_policy(ws.path(), &["src/**"]);
        for branch in [
            "--upload-pack=evil",
            "feat/../main",
            "feat branch",
            "feat\0branch",
        ] {
            let err = publish_worktree_pr(
                ws.path(),
                &policy,
                branch,
                None,
                "feat: update",
                "feat: update",
                "",
                None,
                false,
            )
            .expect_err("branch must be rejected");
            assert!(
                matches!(err, CodeModeError::HostToolError { .. }),
                "{branch}: {err:?}"
            );
        }
    }

    #[test]
    fn publish_branch_prefers_the_explicit_name_and_rejects_protected_targets() {
        assert_eq!(
            publish_branch(Some("feat/override"), Some("feat/bound")).expect("explicit"),
            "feat/override"
        );
        assert_eq!(
            publish_branch(None, Some("feat/bound")).expect("bound"),
            "feat/bound"
        );
        assert_eq!(
            publish_branch(Some("  feat/trimmed  "), None).expect("trimmed"),
            "feat/trimmed"
        );

        for protected in ["main", "master", "HEAD", "head", "refs/heads/main"] {
            let err = publish_branch(Some(protected), Some("feat/bound"))
                .expect_err("a protected push target must be rejected");
            assert!(err.to_string().contains("protected"), "{protected}: {err}");
        }

        let err = publish_branch(None, None).expect_err("no branch at all");
        assert!(
            err.to_string().contains("requires a feature branch"),
            "{err}"
        );

        // A `baseBranch` may legitimately be the protected branch a PR targets.
        assert!(validate_branch_arg("baseBranch", "main").is_ok());
        assert!(validate_branch_arg("baseBranch", "master").is_ok());
        assert!(validate_branch_arg("branch", "main").is_err());
        assert!(validate_branch_arg("branch", "feat/ok").is_ok());
    }

    #[test]
    fn commit_and_push_worktree_publishes_to_a_local_bare_remote() {
        let root = tempdir().expect("root");
        let remote = root.path().join("remote.git");
        let ws = root.path().join("work");
        std::fs::create_dir_all(&remote).expect("mkdir remote");
        std::fs::create_dir_all(&ws).expect("mkdir work");
        git(&remote, &["init", "--bare", "-q"]);
        git(&ws, &["init", "-q"]);
        git(&ws, &["config", "user.email", "dev@example.com"]);
        git(&ws, &["config", "user.name", "Dev"]);
        git(
            &ws,
            &["remote", "add", "origin", remote.to_str().expect("utf8")],
        );
        std::fs::create_dir_all(ws.join("src")).expect("mkdir src");
        std::fs::write(ws.join("src/lib.rs"), "pub fn a() {}\n").expect("write");

        let sha =
            commit_and_push_worktree(&ws, "feat/test", "feat: update", true).expect("publish");

        assert_eq!(git(&remote, &["rev-parse", "refs/heads/feat/test"]), sha);
        assert_eq!(
            git(&remote, &["log", "-1", "--pretty=%s", "feat/test"]),
            "feat: update"
        );
    }

    #[test]
    fn ensure_committed_paths_allowed_rejects_internal_paths_already_committed() {
        let ws = tempdir().expect("ws");
        git(ws.path(), &["init", "-q"]);
        git(ws.path(), &["config", "user.email", "dev@example.com"]);
        git(ws.path(), &["config", "user.name", "Dev"]);
        std::fs::create_dir_all(ws.path().join(".project-doc")).expect("mkdir");
        std::fs::write(ws.path().join(".project-doc/spec.md"), "# spec\n").expect("write");
        git(ws.path(), &["add", "-A"]);
        git(ws.path(), &["commit", "-qm", "docs"]);

        let policy = editor_policy(ws.path(), &["**"]);
        let err = ensure_committed_paths_allowed(ws.path(), &policy, None)
            .expect_err("internal path must be rejected");
        assert!(matches!(err, CodeModeError::PolicyDenied { .. }), "{err:?}");
    }
}

#[derive(Debug)]
struct PatchHunk<'a> {
    /// 1-indexed starting line in the original file when parsed from `@@ -N,... @@`, or `None`
    /// for headerless patches.
    old_start: Option<usize>,
    lines: Vec<HunkLine<'a>>,
}

#[derive(Debug)]
enum HunkLine<'a> {
    Context(&'a str),
    Remove(&'a str),
    Add(&'a str),
}

/// Parses the 1-indexed `old_start` from a unified diff hunk header (`@@ -50,6 +50,7 @@`).
fn parse_hunk_old_start(header: &str) -> Option<usize> {
    let rest = header.strip_prefix("@@")?.trim_start();
    let minus = rest.strip_prefix('-')?;
    let digits: String = minus.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<usize>().ok()
}

/// Applies a unified diff (single- or multi-hunk) or headerless patch to `original`.
///
/// Honors `@@ -old_start,old_count +new_start,new_count @@` hunk positions (with nearby fuzzy
/// matching when a model's line numbers drift slightly) and preserves blank context lines.
fn apply_unified_patch(original: &str, patch: &str, is_new_file: bool) -> Result<String, String> {
    let source_lines: Vec<&str> = original.lines().collect();
    let patch_lines: Vec<&str> = patch.lines().collect();

    let mut hunks: Vec<PatchHunk<'_>> = Vec::new();
    let mut current: Option<PatchHunk<'_>> = None;
    let mut idx = 0usize;

    while idx < patch_lines.len() {
        let line = patch_lines[idx];
        if line.starts_with("@@") {
            if let Some(hunk) = current.take() {
                hunks.push(hunk);
            }
            current = Some(PatchHunk {
                old_start: parse_hunk_old_start(line),
                lines: Vec::new(),
            });
            idx += 1;
            continue;
        }

        if current.is_none() {
            if line.trim().is_empty()
                || line.starts_with("diff --git ")
                || line.starts_with("new file mode ")
                || line.starts_with("deleted file mode ")
                || line.starts_with("index ")
            {
                idx += 1;
                continue;
            }
            if line.starts_with("--- ")
                && patch_lines
                    .get(idx + 1)
                    .is_some_and(|next| next.starts_with("+++ "))
            {
                idx += 2;
                continue;
            }
            current = Some(PatchHunk {
                old_start: None,
                lines: Vec::new(),
            });
        }

        if line.starts_with("\\ No newline at end of file") {
            idx += 1;
            continue;
        }

        let hunk = current.as_mut().expect("current hunk initialized");
        if let Some(text) = line.strip_prefix('+') {
            hunk.lines.push(HunkLine::Add(text));
        } else if let Some(text) = line.strip_prefix('-') {
            hunk.lines.push(HunkLine::Remove(text));
        } else if let Some(text) = line.strip_prefix(' ') {
            hunk.lines.push(HunkLine::Context(text));
        } else {
            // Preserve unprefixed blank lines inside hunks as blank context lines.
            hunk.lines.push(HunkLine::Context(line));
        }
        idx += 1;
    }
    if let Some(hunk) = current {
        hunks.push(hunk);
    }

    let mut output: Vec<String> = Vec::new();
    let mut cursor = 0usize;

    for (hunk_idx, hunk) in hunks.iter().enumerate() {
        let expected_old: Vec<&str> = hunk
            .lines
            .iter()
            .filter_map(|l| match l {
                HunkLine::Context(s) | HunkLine::Remove(s) => Some(*s),
                HunkLine::Add(_) => None,
            })
            .collect();

        let match_pos = if expected_old.is_empty() {
            // Pure insertion hunk (e.g. new file or `@@ -0,0 +1,N @@` or headerless `+line`).
            // For a zero-count hunk the unified-diff `old_start` is already the 0-indexed
            // insertion point (0 = file head, 5 = after line 5), so no `saturating_sub(1)` here.
            let desired = hunk.old_start.unwrap_or(cursor);
            desired.max(cursor).min(source_lines.len())
        } else {
            let hint = hunk
                .old_start
                .map(|s| s.saturating_sub(1))
                .unwrap_or(cursor)
                .max(cursor);
            find_hunk_position(&source_lines, cursor, hint, &expected_old).ok_or_else(|| {
                format!(
                    "patch context mismatch in hunk {} near line {}",
                    hunk_idx + 1,
                    hint + 1
                )
            })?
        };

        output.extend(
            source_lines[cursor..match_pos]
                .iter()
                .map(|line| (*line).to_string()),
        );
        for line in &hunk.lines {
            match line {
                HunkLine::Context(text) | HunkLine::Add(text) => output.push((*text).to_string()),
                HunkLine::Remove(_) => {}
            }
        }
        cursor = match_pos + expected_old.len();
    }

    output.extend(
        source_lines[cursor..]
            .iter()
            .map(|line| (*line).to_string()),
    );

    if is_new_file && output.is_empty() {
        Ok(String::new())
    } else {
        Ok(format!("{}\n", output.join("\n")))
    }
}

/// Applies `edits` in order to `original`, returning the resulting text and the total number of
/// replacements.
///
/// Each edit runs against the text produced by the edits before it, so later edits may target
/// text an earlier edit introduced. The caller writes the file once at the end, which makes the
/// whole batch atomic: any failing edit aborts with the file untouched.
fn apply_edit_operations(
    original: &str,
    edits: &[EditOperation],
    path: &str,
) -> Result<(String, usize), CodeModeError> {
    if edits.is_empty() {
        return Err(CodeModeError::HostToolError {
            tool: "tools.editFile".to_string(),
            message: "edits must contain at least one replacement".to_string(),
        });
    }
    let mut current = original.to_string();
    let mut replacements = 0usize;
    for (index, edit) in edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            return Err(CodeModeError::HostToolError {
                tool: "tools.editFile".to_string(),
                message: format!(
                    "edit {} has an empty oldText; use oldText/newText to create a file",
                    index + 1
                ),
            });
        }
        let matches: Vec<usize> = current
            .match_indices(&edit.old_text)
            .map(|(offset, _)| offset)
            .collect();
        if matches.is_empty() {
            return Err(CodeModeError::HostToolError {
                tool: "tools.editFile".to_string(),
                message: format!(
                    "edit {}: oldText not found in '{path}'{}",
                    index + 1,
                    if index == 0 {
                        String::new()
                    } else {
                        format!(" after {} earlier edit(s)", index)
                    }
                ),
            });
        }

        let offset = if let Some(expected) = edit.expected_line {
            let line_of = |offset: usize| current[..offset].matches('\n').count() + 1;
            let anchored: Vec<usize> = matches
                .iter()
                .copied()
                .filter(|offset| line_of(*offset) == expected)
                .collect();
            if anchored.is_empty() {
                let actual: Vec<usize> = matches.iter().map(|offset| line_of(*offset)).collect();
                return Err(CodeModeError::HostToolError {
                    tool: "tools.editFile".to_string(),
                    message: format!(
                        "edit {}: expectedLine {expected} but oldText starts at line(s) {actual:?} in '{path}'",
                        index + 1
                    ),
                });
            }
            anchored[0]
        } else {
            if matches.len() > 1 && !edit.replace_all {
                return Err(CodeModeError::HostToolError {
                    tool: "tools.editFile".to_string(),
                    message: format!(
                        "edit {}: oldText matched {} times in '{path}'; include more surrounding context, pass replaceAll: true, or anchor with expectedLine",
                        index + 1,
                        matches.len()
                    ),
                });
            }
            matches[0]
        };

        if edit.replace_all {
            replacements += matches.len();
            current = current.replace(&edit.old_text, &edit.new_text);
        } else {
            replacements += 1;
            current.replace_range(offset..offset + edit.old_text.len(), &edit.new_text);
        }
    }
    Ok((current, replacements))
}

fn find_hunk_position(
    source_lines: &[&str],
    min_pos: usize,
    hint: usize,
    expected: &[&str],
) -> Option<usize> {
    let matches_at = |pos: usize| -> bool {
        pos >= min_pos
            && pos + expected.len() <= source_lines.len()
            && source_lines[pos..pos + expected.len()] == *expected
    };

    if matches_at(hint) {
        return Some(hint);
    }

    // Search outward from `hint` so minor line-number drift in model-generated diffs still applies
    // cleanly at the nearest exact context match.
    let max_pos = source_lines.len().saturating_sub(expected.len());
    let max_delta = hint
        .saturating_sub(min_pos)
        .max(max_pos.saturating_sub(hint));
    for delta in 1..=max_delta {
        if let Some(before) = hint.checked_sub(delta)
            && before >= min_pos
            && matches_at(before)
        {
            return Some(before);
        }
        let after = hint.saturating_add(delta);
        if after <= max_pos && matches_at(after) {
            return Some(after);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ToolFunction;
    use tempfile::tempdir;

    #[test]
    fn preset_timeout_is_the_ceiling_cut_to_the_session_remainder() {
        let now = tokio::time::Instant::now();
        assert_eq!(
            preset_timeout(Duration::from_secs(300), now + Duration::from_secs(3_600)),
            Duration::from_secs(300),
            "a long session leaves the configured ceiling in charge"
        );
        let near_end = preset_timeout(Duration::from_secs(300), now + Duration::from_secs(20));
        assert!(
            near_end <= Duration::from_secs(20) && near_end > Duration::from_secs(15),
            "{near_end:?}"
        );
        assert_eq!(
            preset_timeout(Duration::from_secs(300), now),
            Duration::from_secs(1),
            "a spent session still hands the sandbox a non-zero timeout"
        );
    }

    fn test_host_tools(workspace: &Path, spills_dir: &Path) -> BrokerHostTools {
        let workspace = std::fs::canonicalize(workspace).expect("canonical workspace");
        let spills_dir = std::fs::canonicalize(spills_dir).expect("canonical spills");
        let policy = Arc::new(
            PolicyEngine::new(PolicyConfig {
                profile: PolicyProfile::Editor,
                worktree_root: workspace.clone(),
                scope_paths: vec!["**".to_string()],
                session_temp_dir: Some(spills_dir.clone()),
                allow_in_place: true,
                allow_network: false,
                presets: workbee_core::PresetsConfig::default(),
                mcp_allowlist: std::collections::BTreeSet::new(),
                extra_read_roots: Vec::new(),
                extra_sensitive_patterns: Vec::new(),
                allow_sensitive_patterns: Vec::new(),
            })
            .expect("policy"),
        );
        let sandbox = Arc::new(
            SandboxRunner::new(SandboxRunnerConfig {
                profile: PolicyProfile::Editor,
                workspace_root: workspace.clone(),
                session_tmp_dir: Some(spills_dir.clone()),
                build_cache_dir: None,
                presets: workbee_core::PresetsConfig::default(),
                require_network_isolation: false,
                allow_network: false,
                linux_limits: workbee_sandbox::LinuxResourceLimits::default(),
                sensitive: policy.sensitive_policy().clone(),
            })
            .expect("sandbox"),
        );
        BrokerHostTools {
            workspace: workspace.clone(),
            spills_dir: spills_dir.clone(),
            policy,
            cache: Arc::new(ReadCache::new(1024 * 1024)),
            cache_rejections: Arc::new(AtomicU64::new(0)),
            snapshot: snapshot_stamp(&workspace).expect("snapshot"),
            scheduler: Arc::new(Scheduler::new(
                4,
                2,
                Arc::new(crate::scheduler::RamGate::new(
                    Arc::new(crate::scheduler::FixedMemoryProbe::new(0.9)),
                    0.2,
                )),
            )),
            sandbox,
            meter: Arc::new(SessionMeter::default()),
            cancel: CancellationToken::new(),
            env: BTreeMap::new(),
            skill_dirs: Vec::new(),
            home_dir: None,
            preset_timeout: Duration::from_secs(30),
            session_deadline: tokio::time::Instant::now() + Duration::from_secs(3600),
            can_publish_pr: false,
            branch_name: None,
            base_commit: None,
            published_pr: Arc::new(std::sync::Mutex::new(None)),
            spill_read_max_lines: 200,
            spill_guard: SessionSpillGuard::with_limits(
                spills_dir.join("test_session"),
                workbee_core::DEFAULT_SPILL_THRESHOLD_BYTES,
                workbee_core::DEFAULT_PREVIEW_LINES,
            ),
            exploration: Arc::new(std::sync::Mutex::new(NoOpGuard::default())),
        }
    }

    #[test]
    fn apply_unified_patch_handles_mid_file_multi_hunk_blank_lines_and_fuzzy_drift() {
        let mut lines = Vec::new();
        for i in 1..=60 {
            if i == 25 {
                lines.push(String::new());
            } else {
                lines.push(format!("line_{i:02}"));
            }
        }
        let original = format!("{}\n", lines.join("\n"));

        // Two hunks: first around line 24-26 (including a blank context line) and second
        // intentionally drifted (claims line 47 when target is actually at line 50).
        let patch = "\
--- a/sample.txt
+++ b/sample.txt
@@ -24,3 +24,3 @@
 line_24

-line_26
+line_26_updated
@@ -47,3 +47,3 @@
 line_50
-line_51
+line_51_updated
 line_52
";

        let updated = apply_unified_patch(&original, patch, false).expect("patch should apply");
        let out_lines: Vec<&str> = updated.lines().collect();
        assert_eq!(out_lines.len(), 60);
        assert_eq!(out_lines[23], "line_24");
        assert_eq!(out_lines[24], "");
        assert_eq!(out_lines[25], "line_26_updated");
        assert_eq!(out_lines[49], "line_50");
        assert_eq!(out_lines[50], "line_51_updated");
        assert_eq!(out_lines[51], "line_52");
    }

    #[test]
    fn apply_unified_patch_handles_new_file_and_headerless_patch() {
        let new_file_patch = "\
--- /dev/null
+++ b/new.txt
@@ -0,0 +1,2 @@
+alpha
+beta
";
        let created = apply_unified_patch("", new_file_patch, true).expect("new file patch");
        assert_eq!(created, "alpha\nbeta\n");

        let headerless = " alpha\n-beta\n+gamma\n";
        let patched = apply_unified_patch(&created, headerless, false).expect("headerless patch");
        assert_eq!(patched, "alpha\ngamma\n");
    }

    #[test]
    fn apply_unified_patch_pure_insertions_land_at_head_and_mid_file() {
        let original = "one\ntwo\nthree\nfour\nfive\n";

        // `@@ -0,0 +1,2 @@` inserts at the very head of a non-empty file.
        let head_patch = "\
--- a/f.txt
+++ b/f.txt
@@ -0,0 +1,2 @@
+zero_a
+zero_b
";
        let updated = apply_unified_patch(original, head_patch, false).expect("head insertion");
        assert_eq!(updated, "zero_a\nzero_b\none\ntwo\nthree\nfour\nfive\n");

        // `@@ -3,0 +4,2 @@` inserts after line 3 (0-indexed position 3), not after line 2.
        let mid_patch = "\
--- a/f.txt
+++ b/f.txt
@@ -3,0 +4,2 @@
+mid_a
+mid_b
";
        let updated = apply_unified_patch(original, mid_patch, false).expect("mid insertion");
        assert_eq!(updated, "one\ntwo\nthree\nmid_a\nmid_b\nfour\nfive\n");
    }

    #[test]
    fn compaction_groups_preserve_tool_pairs_and_extract_structured_summary() {
        let msgs = vec![
            ChatMessage::Assistant {
                content: Some("Inspecting src/lib.rs first.".to_string()),
                tool_calls: vec![ToolCall {
                    id: "c1".to_string(),
                    kind: "function".to_string(),
                    function: ToolFunction {
                        name: "execute_code".to_string(),
                        arguments: r#"{"code":"await tools.editFile(...)"}"#.to_string(),
                    },
                }],
            },
            ChatMessage::Tool {
                tool_call_id: "c1".to_string(),
                content: r#"{"path":"src/lib.rs","bytes":128,"replacements":1}"#.to_string(),
            },
            ChatMessage::Assistant {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "c2".to_string(),
                    kind: "function".to_string(),
                    function: ToolFunction {
                        name: "execute_code".to_string(),
                        arguments: r#"{"code":"await tools.runPreset(...)"}"#.to_string(),
                    },
                }],
            },
            ChatMessage::Tool {
                tool_call_id: "c2".to_string(),
                content: "tool failed (fp): error: expected `;`".to_string(),
            },
        ];

        let groups = group_conversation_turns(&msgs);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].len(), 2);
        assert_eq!(groups[1].len(), 2);

        let all: Vec<&ChatMessage> = msgs.iter().collect();
        let summary = build_handoff_summary(&all, "blake3:deadbeef", "fix the parser");
        assert!(summary.contains("[CONTEXT_HANDOFF] source=rules digest=blake3:deadbeef"));
        assert!(summary.contains("objective: fix the parser"));
        assert!(summary.contains("modified_files: src/lib.rs"));
        assert!(summary.contains("recent_tool_calls:"));
        assert!(summary.contains("open_errors:"));
        assert!(summary.contains("last_plan:"));
    }

    #[test]
    fn pruning_keeps_a_recoverable_index_of_the_dropped_tool_output() {
        let bulky = format!(
            r#"{{"path":"src/lib.rs","startLine":10,"endLine":40,"spillId":"spill_abc","content":"{}"}}"#,
            "x".repeat(8_000)
        );
        let stub = pruned_tool_stub(Some("execute_code"), &bulky);
        assert!(stub.starts_with(PRUNED_TOOL_MARKER));
        assert!(stub.contains("tool=execute_code"));
        assert!(stub.contains("paths: src/lib.rs:10-40"));
        assert!(stub.contains("spill: spill_abc"));
        assert!(stub.len() < bulky.len() / 4);
        assert!(estimate_tokens(&stub) < estimate_tokens(&bulky) / 4);

        let preview =
            "output spilled (id=spill_xyz, 9000 bytes, 12 preview lines); call tools.readSpill";
        let stub = pruned_tool_stub(Some("execute_code"), preview);
        assert!(stub.contains("spill: spill_xyz"));
        assert!(find_spill_id(preview).as_deref() == Some("spill_xyz"));
    }

    #[test]
    fn walk_files_skips_symlinks() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::write(ws.path().join(".env"), "TOKEN=1").expect("env");
        std::fs::write(ws.path().join("plain.txt"), "x").expect("plain");
        std::os::unix::fs::symlink(".env", ws.path().join("harmless.txt")).expect("symlink");
        let host = test_host_tools(ws.path(), spills.path());

        let names: Vec<String> = host
            .walk_files(&host.workspace, 100)
            .expect("walk")
            .iter()
            .filter_map(|path| path.file_name()?.to_str().map(str::to_string))
            .collect();
        assert_eq!(names, vec!["plain.txt".to_string()]);
    }

    #[tokio::test]
    async fn move_file_only_moves_regular_files_without_overwriting() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("pkg")).expect("mkdir pkg");
        std::fs::write(ws.path().join("pkg/.env"), "TOKEN=1").expect("env");
        std::fs::write(ws.path().join("a.txt"), "a").expect("a");
        std::fs::write(ws.path().join("b.txt"), "b").expect("b");
        let host = test_host_tools(ws.path(), spills.path());
        let mv = |from: &str, to: &str| MoveFileRequest {
            from: from.to_string(),
            to: to.to_string(),
        };

        host.move_file(mv("pkg", "pkg2"))
            .await
            .expect_err("directories must not be moved wholesale");
        assert!(ws.path().join("pkg/.env").exists());

        host.move_file(mv("a.txt", "b.txt"))
            .await
            .expect_err("existing targets must not be overwritten");
        assert_eq!(
            std::fs::read_to_string(ws.path().join("b.txt")).expect("b"),
            "b"
        );

        host.move_file(mv("a.txt", "moved/a.txt"))
            .await
            .expect("regular file moves");
        assert_eq!(
            std::fs::read_to_string(ws.path().join("moved/a.txt")).expect("moved"),
            "a"
        );
    }

    #[tokio::test]
    async fn broker_host_tools_edit_file_and_read_spill_work_with_guards() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
        std::fs::write(ws.path().join("src/lib.rs"), "foo\nbar\nfoo\n").expect("write lib.rs");

        let host = test_host_tools(ws.path(), spills.path());

        // Ambiguous match rejected when replace_all is false.
        let err = host
            .edit_file(EditFileRequest {
                path: "src/lib.rs".to_string(),
                old_text: "foo".to_string(),
                new_text: "baz".to_string(),
                replace_all: false,
                expected_line: None,
                edits: None,
            })
            .await
            .expect_err("ambiguous edit must fail");
        assert!(err.to_string().contains("matched 2 times"));

        // replace_all: true succeeds and replaces both occurrences.
        let res = host
            .edit_file(EditFileRequest {
                path: "src/lib.rs".to_string(),
                old_text: "foo".to_string(),
                new_text: "baz".to_string(),
                replace_all: true,
                expected_line: None,
                edits: None,
            })
            .await
            .expect("replace_all should succeed");
        assert_eq!(res["replacements"], 2);
        assert_eq!(
            std::fs::read_to_string(ws.path().join("src/lib.rs")).expect("read"),
            "baz\nbar\nbaz\n"
        );

        // Creating a brand-new file with empty old_text succeeds.
        let created = host
            .edit_file(EditFileRequest {
                path: "src/new_mod.rs".to_string(),
                old_text: String::new(),
                new_text: "pub const X: u32 = 1;\n".to_string(),
                replace_all: false,
                expected_line: None,
                edits: None,
            })
            .await
            .expect("new file via edit_file");
        assert_eq!(created["created"], true);

        // read_spill paginates cleanly and blocks path traversal.
        let mut spill_content = String::new();
        for i in 1..=250 {
            spill_content.push_str(&format!("spill-line-{i:03}\n"));
        }
        std::fs::write(spills.path().join("0001-exec.txt"), &spill_content).expect("write spill");

        let page = host
            .read_spill(ReadSpillRequest {
                id: "0001-exec.txt".to_string(),
                start_line: Some(10),
                end_line: Some(250),
            })
            .await
            .expect("read spill page");
        assert_eq!(page["startLine"], 10);
        // Capped at 200 lines per call (10..=209).
        assert_eq!(page["endLine"], 209);
        assert_eq!(page["totalLines"], 250);
        assert!(page["content"].as_str().unwrap().contains("spill-line-010"));
        assert!(page["content"].as_str().unwrap().contains("spill-line-209"));

        let err = host
            .read_spill(ReadSpillRequest {
                id: "../escape.txt".to_string(),
                start_line: None,
                end_line: None,
            })
            .await
            .expect_err("traversal must be denied");
        assert!(matches!(err, CodeModeError::PolicyDenied { .. }));
    }

    #[tokio::test]
    async fn broker_host_tools_search_text_handles_regex_fixed_strings_and_sensitive_exclusion() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
        std::fs::write(
            ws.path().join("src/main.rs"),
            "fn target_fn() { foo(bar); }\n",
        )
        .expect("write main.rs");
        std::fs::write(ws.path().join(".env"), "SECRET=target_fn\n").expect("write .env");

        let host = test_host_tools(ws.path(), spills.path());

        // Normal search finds src/main.rs and excludes sensitive .env.
        let res = host
            .search_text(SearchTextRequest {
                query: "target_fn".to_string(),
                path: None,
                glob: None,
                max_results: Some(20),
                context_lines: None,
                files_only: false,
                case_sensitive: false,
                multiline: false,
            })
            .await
            .expect("search_text");
        let hits = res["hits"].as_array().expect("hits array");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["path"], "src/main.rs");

        // Unbalanced regex (`foo(bar`) automatically retries as fixed-strings and still matches.
        let fixed = host
            .search_text(SearchTextRequest {
                query: "foo(bar".to_string(),
                path: None,
                glob: Some("*.rs".to_string()),
                max_results: Some(20),
                context_lines: None,
                files_only: false,
                case_sensitive: false,
                multiline: false,
            })
            .await
            .expect("fixed-string fallback search_text");
        let fixed_hits = fixed["hits"].as_array().expect("fixed hits");
        assert_eq!(fixed_hits.len(), 1);
        assert_eq!(fixed_hits[0]["path"], "src/main.rs");
    }

    #[tokio::test]
    async fn broker_host_tools_search_text_supports_context_files_only_case_and_multiline() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
        std::fs::write(
            ws.path().join("src/main.rs"),
            "fn first() {}\nfn needle() {}\nfn third() {}\n",
        )
        .expect("write main.rs");
        std::fs::write(ws.path().join("src/other.rs"), "// nothing here\n")
            .expect("write other.rs");

        let host = test_host_tools(ws.path(), spills.path());
        let base = |query: &str| SearchTextRequest {
            query: query.to_string(),
            path: None,
            glob: None,
            max_results: Some(20),
            context_lines: None,
            files_only: false,
            case_sensitive: false,
            multiline: false,
        };

        // contextLines attaches the surrounding lines to each hit.
        let res = host
            .search_text(SearchTextRequest {
                context_lines: Some(1),
                ..base("needle")
            })
            .await
            .expect("context search");
        let hits = res["hits"].as_array().expect("hits");
        assert_eq!(hits.len(), 1, "{res}");
        assert_eq!(hits[0]["line"], 2);
        assert_eq!(hits[0]["contextBefore"][0]["line"], 1);
        assert_eq!(hits[0]["contextBefore"][0]["text"], "fn first() {}");
        assert_eq!(hits[0]["contextAfter"][0]["line"], 3);
        assert_eq!(hits[0]["contextAfter"][0]["text"], "fn third() {}");

        // filesOnly returns each matching path once, without hits.
        let files = host
            .search_text(SearchTextRequest {
                files_only: true,
                ..base("fn")
            })
            .await
            .expect("files-only search");
        assert_eq!(files["files"], json!(["src/main.rs"]), "{files}");
        assert_eq!(files["total"], 1);

        // caseSensitive distinguishes `NEEDLE` from `needle`.
        let insensitive = host
            .search_text(base("NEEDLE"))
            .await
            .expect("case-insensitive search");
        assert_eq!(insensitive["total"], 1, "{insensitive}");
        let sensitive = host
            .search_text(SearchTextRequest {
                case_sensitive: true,
                ..base("NEEDLE")
            })
            .await
            .expect("case-sensitive search");
        assert_eq!(sensitive["total"], 0, "{sensitive}");

        // multiline matches across a line break.
        let multiline = host
            .search_text(SearchTextRequest {
                multiline: true,
                ..base("fn needle() {}\nfn third")
            })
            .await
            .expect("multiline search");
        assert_eq!(multiline["total"], 1, "{multiline}");
        let hit = &multiline["hits"][0];
        assert_eq!(hit["line"], 2);
        assert_eq!(hit["text"], "fn needle() {}\nfn third() {}");
    }

    #[tokio::test]
    async fn search_text_fallback_matches_ripgrep_result_shapes() {
        // The Rust walker only runs when `rg` is missing (or rejects the query), so this test
        // calls it directly: CI runners without ripgrep must see exactly what the rg path returns.
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
        std::fs::write(
            ws.path().join("src/main.rs"),
            "fn first() {}\nfn needle() {}\nfn third() {}\n",
        )
        .expect("write main.rs");
        let host = test_host_tools(ws.path(), spills.path());
        let options = SearchOptions {
            query: "fn needle() {}\nfn third",
            glob: None,
            max_results: 20,
            context_lines: 1,
            files_only: false,
            case_sensitive: false,
            multiline: true,
        };

        let value = host
            .search_text_fallback(&host.workspace.clone(), &options)
            .await
            .expect("fallback multiline search");
        let hits = value["hits"].as_array().expect("hits");
        assert_eq!(hits.len(), 1, "{value}");
        assert_eq!(hits[0]["line"], 2);
        // Full lines, not just the matched substring, and no rg-specific extra fields.
        assert_eq!(hits[0]["text"], "fn needle() {}\nfn third() {}");
        assert!(hits[0].get("endLine").is_none(), "{value}");
        assert_eq!(hits[0]["contextBefore"][0]["text"], "fn first() {}");

        // A multi-byte character whose lowercase form is longer must not shift line numbers.
        std::fs::write(
            ws.path().join("src/unicode.rs"),
            "\u{130} prefix\nfn needle() {}\nfn third() {}\n",
        )
        .expect("write unicode.rs");
        let unicode = host
            .search_text_fallback(
                &host.workspace.clone(),
                &SearchOptions {
                    glob: Some("unicode.rs"),
                    ..options
                },
            )
            .await
            .expect("fallback unicode multiline search");
        let hits = unicode["hits"].as_array().expect("unicode hits");
        assert_eq!(hits.len(), 1, "{unicode}");
        assert_eq!(hits[0]["line"], 2, "{unicode}");
        assert_eq!(
            hits[0]["text"], "fn needle() {}\nfn third() {}",
            "{unicode}"
        );

        let files = host
            .search_text_fallback(
                &host.workspace.clone(),
                &SearchOptions {
                    files_only: true,
                    ..options
                },
            )
            .await
            .expect("fallback files-only search");
        assert_eq!(
            files["files"],
            json!(["src/main.rs", "src/unicode.rs"]),
            "{files}"
        );

        // A single file works as the search root, exactly like `rg <file>`.
        let single = host
            .search_text_fallback(
                &host.workspace.join("src/main.rs"),
                &SearchOptions {
                    query: "third",
                    multiline: false,
                    ..options
                },
            )
            .await
            .expect("fallback single-file search");
        assert_eq!(single["total"], 1, "{single}");
        assert_eq!(single["hits"][0]["line"], 3, "{single}");
    }

    #[tokio::test]
    async fn broker_host_tools_outline_and_find_symbols_use_the_read_cache() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
        std::fs::write(
            ws.path().join("src/lib.rs"),
            "pub struct Widget;\n\nimpl Widget {\n    pub fn render(&self) -> u8 { 1 }\n}\n",
        )
        .expect("write lib.rs");
        std::fs::write(
            ws.path().join("src/app.ts"),
            "export class App {\n  run() {}\n}\n",
        )
        .expect("write app.ts");
        std::fs::write(ws.path().join(".env"), "SECRET=Widget\n").expect("write .env");

        let host = test_host_tools(ws.path(), spills.path());

        let outline = host
            .get_outline(GetOutlineRequest {
                path: "src/lib.rs".to_string(),
            })
            .await
            .expect("outline");
        assert_eq!(outline["language"], "rust");
        assert_eq!(outline["total"], 3, "{outline}");
        assert_eq!(outline["symbols"][0]["kind"], "struct");
        assert_eq!(outline["symbols"][0]["name"], "Widget");
        assert_eq!(outline["symbols"][1]["kind"], "impl");
        assert_eq!(outline["symbols"][2]["kind"], "method");
        assert_eq!(outline["symbols"][2]["container"], "Widget");

        // Re-outlining the same file answers from the query cache.
        let (hits, misses) = host.meter.cache_counts();
        host.get_outline(GetOutlineRequest {
            path: "src/lib.rs".to_string(),
        })
        .await
        .expect("cached outline");
        assert_eq!(host.meter.cache_counts(), (hits + 1, misses));

        // A sensitive target is denied before any read.
        let err = host
            .get_outline(GetOutlineRequest {
                path: ".env".to_string(),
            })
            .await
            .expect_err("sensitive outline target");
        assert!(
            matches!(
                err,
                CodeModeError::Core(workbee_core::CoreError::SensitivePathBlocked { .. })
            ),
            "{err:?}"
        );

        // An unsupported extension is reported instead of returning an empty outline.
        let err = host
            .get_outline(GetOutlineRequest {
                path: "src/notes.txt".to_string(),
            })
            .await
            .expect_err("unsupported language");
        assert!(err.to_string().contains("unsupported file type"), "{err}");

        let (hits, misses) = host.meter.cache_counts();
        let symbols = host
            .find_symbols(FindSymbolsRequest {
                query: "Widget".to_string(),
                path: None,
                glob: None,
                kind: None,
            })
            .await
            .expect("find symbols");
        assert_eq!(symbols["total"], 2, "{symbols}");
        let names: Vec<&str> = symbols["symbols"]
            .as_array()
            .expect("symbols")
            .iter()
            .map(|symbol| symbol["name"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(names, vec!["Widget", "Widget"]);
        // lib.rs was already resident from getOutline, app.ts is loaded once, and the query
        // lookup itself is one miss.
        let (after_hits, after_misses) = host.meter.cache_counts();
        assert_eq!(after_hits, hits + 1);
        assert_eq!(after_misses, misses + 2);

        // A repeated lookup is a query-cache hit, and a kind filter narrows the answer.
        host.find_symbols(FindSymbolsRequest {
            query: "Widget".to_string(),
            path: None,
            glob: None,
            kind: Some("struct".to_string()),
        })
        .await
        .expect("filtered symbols");
        let filtered = host
            .find_symbols(FindSymbolsRequest {
                query: "Widget".to_string(),
                path: None,
                glob: None,
                kind: Some("struct".to_string()),
            })
            .await
            .expect("cached filtered symbols");
        assert_eq!(filtered["total"], 1, "{filtered}");

        let ts_only = host
            .find_symbols(FindSymbolsRequest {
                query: "App".to_string(),
                path: None,
                glob: Some("*.ts".to_string()),
                kind: None,
            })
            .await
            .expect("glob symbols");
        assert_eq!(ts_only["total"], 1, "{ts_only}");
        assert_eq!(ts_only["symbols"][0]["path"], "src/app.ts");

        // The file text loaded by findSymbols stays resident for a later readFile.
        let (hits, _) = host.meter.cache_counts();
        host.read_file(ReadFileRequest {
            path: "src/lib.rs".to_string(),
            start_line: None,
            end_line: None,
        })
        .await
        .expect("read after find");
        assert_eq!(host.meter.cache_counts().0, hits + 1);
    }

    #[test]
    fn split_patch_sections_separates_files_with_and_without_git_headers() {
        let patch = "\
diff --git a/src/a.rs b/src/a.rs
index 1111111..2222222 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,2 +1,3 @@
 line one
+inserted
 line two
diff --git a/src/b.rs b/src/b.rs
--- a/src/b.rs
+++ b/src/b.rs
@@ -1 +1 @@
-old b
+new b
";
        let sections = split_patch_sections(patch);
        assert_eq!(sections.len(), 2, "{sections:?}");
        assert_eq!(sections[0].target.as_deref(), Some("src/a.rs"));
        assert_eq!(sections[1].target.as_deref(), Some("src/b.rs"));
        assert!(!sections[1].creates_file);
    }

    #[test]
    fn split_patch_sections_handles_multiple_files_without_git_headers() {
        // A removed line whose content starts with `--` must not be mistaken for a file header:
        // the `@@` counts say when the first hunk ends.
        let patch = "\
--- a/one.txt
+++ b/one.txt
@@ -1,2 +1,2 @@
 keep
--- removed-looking
+replacement
--- a/two.txt
+++ b/two.txt
@@ -1 +1,2 @@
 two
+more
";
        let sections = split_patch_sections(patch);
        assert_eq!(sections.len(), 2, "{sections:?}");
        assert_eq!(sections[0].target.as_deref(), Some("one.txt"));
        assert_eq!(sections[1].target.as_deref(), Some("two.txt"));
    }

    #[test]
    fn split_patch_sections_marks_creations_and_keeps_headerless_patches_whole() {
        let created =
            split_patch_sections("--- /dev/null\n+++ b/src/new.rs\n@@ -0,0 +1 @@\n+fn new() {}\n");
        assert_eq!(created.len(), 1);
        assert!(created[0].creates_file);
        assert_eq!(created[0].target.as_deref(), Some("src/new.rs"));

        let headerless = split_patch_sections("+first\n+second\n");
        assert_eq!(headerless.len(), 1);
        assert!(headerless[0].target.is_none());

        let deletion = split_patch_sections("--- a/gone.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-gone\n");
        assert_eq!(deletion.len(), 1);
        assert!(deletion[0].deletes_file);
        assert_eq!(deletion[0].target.as_deref(), Some("gone.rs"));
    }

    #[test]
    fn apply_edit_operations_are_sequential_anchored_and_all_or_nothing() {
        let original = "alpha\nbeta\ngamma\nbeta\n";
        let edits = vec![
            EditOperation {
                old_text: "beta".to_string(),
                new_text: "BETA".to_string(),
                replace_all: false,
                expected_line: Some(4),
            },
            EditOperation {
                old_text: "BETA".to_string(),
                new_text: "delta".to_string(),
                replace_all: false,
                expected_line: None,
            },
        ];
        let (updated, replacements) =
            apply_edit_operations(original, &edits, "f").expect("edits apply");
        assert_eq!(updated, "alpha\nbeta\ngamma\ndelta\n");
        assert_eq!(replacements, 2);

        // A wrong anchor names the lines the oldText actually starts on.
        let err = apply_edit_operations(
            original,
            &[EditOperation {
                old_text: "beta".to_string(),
                new_text: "x".to_string(),
                replace_all: false,
                expected_line: Some(3),
            }],
            "f",
        )
        .expect_err("anchor mismatch");
        assert!(err.to_string().contains("expectedLine 3"), "{err}");

        // A failing later edit aborts the whole batch; nothing is returned for a partial apply.
        let err = apply_edit_operations(
            original,
            &[
                EditOperation {
                    old_text: "alpha".to_string(),
                    new_text: "ALPHA".to_string(),
                    replace_all: false,
                    expected_line: None,
                },
                EditOperation {
                    old_text: "missing".to_string(),
                    new_text: "x".to_string(),
                    replace_all: false,
                    expected_line: None,
                },
            ],
            "f",
        )
        .expect_err("second edit missing");
        assert!(err.to_string().contains("edit 2"), "{err}");
    }

    #[tokio::test]
    async fn broker_host_tools_read_files_reads_each_file_once_for_many_ranges() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
        std::fs::write(ws.path().join("src/a.txt"), "one\ntwo\nthree\n").expect("a");
        std::fs::write(ws.path().join("src/b.txt"), "bee\n").expect("b");
        let host = test_host_tools(ws.path(), spills.path());

        let first = host
            .read_files(ReadFilesRequest {
                requests: vec![
                    ReadFileRequest {
                        path: "src/a.txt".to_string(),
                        start_line: Some(2),
                        end_line: Some(3),
                    },
                    ReadFileRequest {
                        path: "src/b.txt".to_string(),
                        start_line: None,
                        end_line: None,
                    },
                    ReadFileRequest {
                        path: "src/a.txt".to_string(),
                        start_line: Some(1),
                        end_line: Some(1),
                    },
                ],
            })
            .await
            .expect("batch read");
        assert_eq!(first["total"], 3);
        assert_eq!(first["reads"][0]["content"], "two\nthree");
        assert_eq!(first["reads"][1]["content"], "bee");
        assert_eq!(first["reads"][2]["content"], "one");
        // Two distinct files were read once each, despite three requested ranges.
        assert_eq!(host.meter.cache_counts(), (0, 2));

        // A second batch for the same files is served entirely from the whole-file cache.
        host.read_files(ReadFilesRequest {
            requests: vec![ReadFileRequest {
                path: "src/a.txt".to_string(),
                start_line: Some(3),
                end_line: Some(3),
            }],
        })
        .await
        .expect("cached read");
        assert_eq!(host.meter.cache_counts(), (1, 2));
    }

    #[tokio::test]
    async fn broker_host_tools_apply_patch_writes_several_files_atomically() {
        let ws = tempdir().expect("ws");
        let spills = tempdir().expect("spills");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
        std::fs::write(ws.path().join("src/a.rs"), "one\n").expect("a");
        std::fs::write(ws.path().join("src/b.rs"), "two\n").expect("b");
        let host = test_host_tools(ws.path(), spills.path());

        let patch = "\
--- a/src/a.rs
+++ b/src/a.rs
@@ -1 +1,2 @@
 one
+alpha
--- a/src/b.rs
+++ b/src/b.rs
@@ -1 +1 @@
-two
+beta
";
        let applied = host
            .apply_patch(ApplyPatchRequest {
                path: String::new(),
                patch: patch.to_string(),
            })
            .await
            .expect("multi-file patch");
        assert_eq!(applied["total"], 2);
        assert_eq!(
            std::fs::read_to_string(ws.path().join("src/a.rs")).expect("a"),
            "one\nalpha\n"
        );
        assert_eq!(
            std::fs::read_to_string(ws.path().join("src/b.rs")).expect("b"),
            "beta\n"
        );

        // A section that cannot apply leaves every file untouched: the patch is computed in
        // memory and only written when all sections succeed.
        let bad = "\
--- a/src/a.rs
+++ b/src/a.rs
@@ -1 +1,2 @@
 one
+more
--- a/src/b.rs
+++ b/src/b.rs
@@ -1 +1 @@
-not there
+nope
";
        host.apply_patch(ApplyPatchRequest {
            path: String::new(),
            patch: bad.to_string(),
        })
        .await
        .expect_err("second section mismatches");
        assert_eq!(
            std::fs::read_to_string(ws.path().join("src/a.rs")).expect("a"),
            "one\nalpha\n",
            "the first file must not be written when a later section fails"
        );
        assert_eq!(
            std::fs::read_to_string(ws.path().join("src/b.rs")).expect("b"),
            "beta\n"
        );
    }

    #[test]
    fn diff_sections_from_sensitive_paths_are_dropped_whole() {
        let diff = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1 +1 @@
-a
+b
diff --git a/.env b/public.txt
similarity index 100%
rename from .env
rename to public.txt
diff --git a/notes.md b/notes.md
--- a/notes.md
+++ b/notes.md
@@ -1 +1 @@
-x
+y
";
        let (kept, dropped, files) = filter_diff_sections(diff, |path| path == ".env");
        assert_eq!(dropped, 1, "the rename out of .env must be dropped whole");
        assert_eq!(
            files,
            vec!["src/lib.rs".to_string(), "notes.md".to_string()]
        );
        assert!(kept.contains("src/lib.rs"), "{kept}");
        assert!(kept.contains("notes.md"), "{kept}");
        assert!(!kept.contains(".env"), "{kept}");
        assert!(!kept.contains("public.txt"), "{kept}");
    }

    #[test]
    fn ambiguous_diff_headers_are_dropped_instead_of_guessed() {
        // Two ` b/` occurrences: either side could contain the separator.
        let diff = "diff --git a/x b/y b/z\n--- a/x\n+++ b/y b/z\n@@ -1 +1 @@\n-a\n+b\n";
        let (kept, dropped, files) = filter_diff_sections(diff, |_| false);
        assert_eq!(dropped, 1);
        assert!(kept.is_empty(), "{kept}");
        assert!(files.is_empty());

        // A C-quoted path is decoded before the sensitivity check.
        let diff = "diff --git \"a/tab\\tname.rs\" \"b/tab\\tname.rs\"\n--- \"a/tab\\tname.rs\"\n+++ \"b/tab\\tname.rs\"\n@@ -1 +1 @@\n-a\n+b\n";
        let (_, dropped, _) = filter_diff_sections(diff, |path| path == "tab\tname.rs");
        assert_eq!(dropped, 1, "the decoded quoted path must be checked");
    }
}
