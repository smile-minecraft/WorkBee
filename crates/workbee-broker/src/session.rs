//! Session registry, admission control, and the injectable [`SessionRunner`] seam.
//!
//! This module deliberately stops at the seam: the real Agent Loop (LLM calls, Code Mode execution,
//! telemetry writing) plugs into [`SessionRunner`] in a later task. Everything here already enforces
//! the safety ceiling at the broker boundary so a future runner cannot receive an over-budget task.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use workbee_core::{
    LimitsConfig, PermissionsConfig, PolicyProfile, RulesConfig, StopReason, Tags, TokenMetrics,
};

use crate::error::BrokerError;
use crate::protocol::{
    CallerKind, EffectiveLimits, SessionOutcome, SessionState, SessionStatus,
    SessionTelemetrySummary, SpawnTask,
};

/// Fully resolved, ceiling-clamped task handed to a [`SessionRunner`].
#[derive(Debug, Clone)]
pub struct SessionTask {
    /// Broker-assigned session id.
    pub session_id: String,
    /// Working directory: the created worktree when one exists, else the requested `cwd`.
    pub working_dir: std::path::PathBuf,
    /// Repository root the session operates on.
    pub repo_root: std::path::PathBuf,
    /// Requested objective.
    pub prompt: String,
    /// Images admitted from an ACP caller, resolved and revalidated by the broker.
    pub images: Vec<crate::llm::ImagePart>,
    /// Optional model override.
    pub model: Option<String>,
    /// Echoed SmileWork ids.
    pub project_id: Option<String>,
    pub work_id: Option<String>,
    /// Opaque orchestration tags echoed from the spawn request.
    pub tags: Tags,
    /// Scope globs for editor writes.
    pub scope_paths: Vec<String>,
    /// Ceiling-clamped limits actually granted to the run.
    pub limits: EffectiveLimits,
    /// Acceptance criteria for the dynamic `User #1` prompt.
    pub acceptance: Vec<String>,
    /// Environment variables injected (shared build caches).
    pub env: std::collections::BTreeMap<String, String>,
    /// Worktree path when the session runs in an isolated worktree.
    pub worktree_path: Option<std::path::PathBuf>,
    /// Git branch of the worktree.
    pub branch_name: Option<String>,
    /// `HEAD` recorded when the worktree was created; `None` outside a worktree.
    pub base_commit: Option<String>,
    /// Optional per-session instructions appended to the dynamic task prompt.
    pub system_prompt_append: Option<String>,
    /// Additional read-only workspace roots granted to this session.
    pub additional_directories: Vec<std::path::PathBuf>,
    /// Batch this session belongs to; every bee spawned under one `bee_spawn` call shares it.
    pub batch_id: Option<String>,
    /// Optional JSON Schema the final summary turn must satisfy.
    pub output_schema: Option<serde_json::Value>,
    /// Broker-wide spending ledger shared by every session.
    pub cost: Arc<crate::cost::CostLedger>,
    /// Cooperative cancellation signal.
    pub cancel: CancellationToken,
}

/// Per-session execution counters shared between a runner and the broker.
#[derive(Debug)]
pub struct SessionMeter {
    steps: AtomicU32,
    exec_queue_wait_ms: AtomicU64,
    ram_throttle_ms: AtomicU64,
    cache_hits: AtomicU64,
    cache_misses: AtomicU64,
    /// Estimated LLM cost of this session, in micro-USD, so status views can read it atomically.
    cost_micro_usd: AtomicU64,
    /// Presets the session actually executed, in order, with their exit codes.
    preset_runs: std::sync::Mutex<Vec<crate::protocol::PresetRun>>,
}

impl SessionMeter {
    /// Creates a zeroed meter for one session.
    ///
    /// The broker owns these instances, but runners and tests may construct one when exercising
    /// the [`SessionRunner`] seam directly.
    pub fn new() -> Self {
        Self {
            steps: AtomicU32::new(0),
            exec_queue_wait_ms: AtomicU64::new(0),
            ram_throttle_ms: AtomicU64::new(0),
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
            cost_micro_usd: AtomicU64::new(0),
            preset_runs: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Records the current step count.
    pub fn set_steps(&self, steps: u32) {
        self.steps.store(steps, Ordering::Relaxed);
    }

    /// Adds `millis` to the exec queue wait counter.
    pub fn add_exec_queue_wait(&self, millis: u64) {
        self.exec_queue_wait_ms.fetch_add(millis, Ordering::Relaxed);
    }

    /// Adds `millis` to the RAM throttle counter.
    pub fn add_ram_throttle(&self, millis: u64) {
        self.ram_throttle_ms.fetch_add(millis, Ordering::Relaxed);
    }

    /// Records a read cache hit.
    pub fn record_cache_hit(&self) {
        self.cache_hits.fetch_add(1, Ordering::Relaxed);
    }

    /// Records a read cache miss.
    pub fn record_cache_miss(&self) {
        self.cache_misses.fetch_add(1, Ordering::Relaxed);
    }

    /// Adds one turn's estimated cost, in USD, to this session's running total.
    pub fn add_cost_usd(&self, usd: f64) {
        let micros = (usd.max(0.0) * 1_000_000.0).round() as u64;
        self.cost_micro_usd.fetch_add(micros, Ordering::Relaxed);
    }

    /// Estimated LLM cost of this session so far, in USD.
    pub fn cost_usd(&self) -> f64 {
        self.cost_micro_usd.load(Ordering::Relaxed) as f64 / 1_000_000.0
    }

    /// Returns the current step count.
    pub fn steps(&self) -> u32 {
        self.steps.load(Ordering::Relaxed)
    }

    /// Returns the exec queue wait in milliseconds.
    pub fn exec_queue_wait_ms(&self) -> u64 {
        self.exec_queue_wait_ms.load(Ordering::Relaxed)
    }

    /// Returns the RAM throttle time in milliseconds.
    pub fn ram_throttle_ms(&self) -> u64 {
        self.ram_throttle_ms.load(Ordering::Relaxed)
    }

    /// Returns `(hits, misses)`.
    pub fn cache_counts(&self) -> (u64, u64) {
        (
            self.cache_hits.load(Ordering::Relaxed),
            self.cache_misses.load(Ordering::Relaxed),
        )
    }

    /// Records one executed preset and its exit code.
    pub fn record_preset_run(&self, preset: impl Into<String>, exit_code: i32) {
        if let Ok(mut runs) = self.preset_runs.lock() {
            runs.push(crate::protocol::PresetRun {
                preset: preset.into(),
                exit_code,
            });
        }
    }

    /// Presets executed so far, in execution order.
    pub fn preset_runs(&self) -> Vec<crate::protocol::PresetRun> {
        self.preset_runs
            .lock()
            .map(|runs| runs.clone())
            .unwrap_or_default()
    }
}

impl Default for SessionMeter {
    fn default() -> Self {
        Self::new()
    }
}

/// Seam where the real Agent Loop is plugged in.
///
/// Implementations must honour `task.cancel`, never exceed `task.limits`, and return a canonical
/// [`StopReason`]. The broker records the outcome and removes worktrees when configured.
pub trait SessionRunner: std::fmt::Debug + Send + Sync {
    /// Runs one session to completion and reports the outcome.
    fn run(
        &self,
        task: SessionTask,
        meter: Arc<SessionMeter>,
    ) -> impl Future<Output = Result<SessionOutcome, BrokerError>> + Send;
}

/// Object-safe view of [`SessionRunner`] used by the broker registry.
pub trait DynSessionRunner: std::fmt::Debug + Send + Sync {
    /// Runs one session to completion, boxed so the broker can hold `Arc<dyn DynSessionRunner>`.
    fn run_boxed<'a>(
        &'a self,
        task: SessionTask,
        meter: Arc<SessionMeter>,
    ) -> Pin<Box<dyn Future<Output = Result<SessionOutcome, BrokerError>> + Send + 'a>>;
}

impl<T: SessionRunner> DynSessionRunner for T {
    fn run_boxed<'a>(
        &'a self,
        task: SessionTask,
        meter: Arc<SessionMeter>,
    ) -> Pin<Box<dyn Future<Output = Result<SessionOutcome, BrokerError>> + Send + 'a>> {
        Box::pin(SessionRunner::run(self, task, meter))
    }
}

#[derive(Debug)]
pub(crate) struct SessionRecord {
    pub(crate) session_id: String,
    pub(crate) profile: PolicyProfile,
    pub(crate) limits: EffectiveLimits,
    pub(crate) project_id: Option<String>,
    pub(crate) work_id: Option<String>,
    pub(crate) tags: Tags,
    pub(crate) worktree_path: Option<std::path::PathBuf>,
    pub(crate) branch_name: Option<String>,
    pub(crate) base_commit: Option<String>,
    pub(crate) completed_commit: Option<String>,
    pub(crate) pr_url: Option<String>,
    pub(crate) dependency_notes: Vec<String>,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) started_at: Option<DateTime<Utc>>,
    pub(crate) ended_at: Option<DateTime<Utc>>,
    pub(crate) state: SessionState,
    pub(crate) stop_reason: Option<StopReason>,
    pub(crate) stop_detail: Option<crate::protocol::StopDetail>,
    pub(crate) summary: Option<String>,
    pub(crate) changed_files: Vec<crate::protocol::ChangedFile>,
    pub(crate) structured_output: Option<serde_json::Value>,
    pub(crate) structured_output_error: Option<String>,
    pub(crate) queue_wait: Duration,
    pub(crate) cancel_requested: bool,
    pub(crate) meter: Arc<SessionMeter>,
    pub(crate) tokens: TokenMetrics,
    pub(crate) cancel: CancellationToken,
    pub(crate) task: Option<JoinHandle<()>>,
    pub(crate) repo_root: std::path::PathBuf,
    pub(crate) working_dir: std::path::PathBuf,
    pub(crate) caller: Option<crate::protocol::CallerInfo>,
    pub(crate) prompt_preview: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) batch_id: Option<String>,
}

impl SessionRecord {
    pub(crate) fn new(
        session_id: String,
        profile: PolicyProfile,
        limits: EffectiveLimits,
        project_id: Option<String>,
        work_id: Option<String>,
        tags: Tags,
        repo_root: std::path::PathBuf,
    ) -> Self {
        let cancel = CancellationToken::new();
        Self {
            session_id,
            profile,
            limits,
            project_id,
            work_id,
            tags,
            worktree_path: None,
            branch_name: None,
            base_commit: None,
            completed_commit: None,
            pr_url: None,
            dependency_notes: Vec::new(),
            created_at: Utc::now(),
            started_at: None,
            ended_at: None,
            state: SessionState::Queued,
            stop_reason: None,
            stop_detail: None,
            summary: None,
            changed_files: Vec::new(),
            structured_output: None,
            structured_output_error: None,
            queue_wait: Duration::ZERO,
            cancel_requested: false,
            meter: Arc::new(SessionMeter::new()),
            tokens: TokenMetrics::default(),
            cancel,
            task: None,
            repo_root: repo_root.clone(),
            working_dir: repo_root,
            caller: None,
            prompt_preview: None,
            model: None,
            batch_id: None,
        }
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.state.is_finished()
    }

    pub(crate) fn elapsed_ms(&self) -> u64 {
        let end = self.ended_at.unwrap_or_else(Utc::now);
        (end - self.created_at).num_milliseconds().max(0) as u64
    }

    pub(crate) fn telemetry_summary(&self) -> SessionTelemetrySummary {
        let (hits, misses) = self.meter.cache_counts();
        SessionTelemetrySummary {
            steps: self.meter.steps(),
            max_steps: self.limits.max_steps,
            duration_ms: self.elapsed_ms(),
            exec_queue_wait_ms: self.meter.exec_queue_wait_ms(),
            ram_throttle_ms: self.meter.ram_throttle_ms(),
            broker_read_cache_hits: hits,
            broker_read_cache_misses: misses,
            tokens: self.tokens,
        }
    }

    pub(crate) fn status(&self) -> SessionStatus {
        SessionStatus {
            session_id: self.session_id.clone(),
            state: self.state,
            stop_reason: self.stop_reason,
            stop_detail: self.stop_detail.clone(),
            profile: self.profile,
            steps: self.meter.steps(),
            max_steps: self.limits.max_steps,
            created_at: self.created_at,
            started_at: self.started_at,
            ended_at: self.ended_at,
            elapsed_ms: self.elapsed_ms(),
            queue_wait_ms: self.queue_wait.as_millis() as u64,
            work_id: self.work_id.clone(),
            project_id: self.project_id.clone(),
            worktree_path: self.worktree_path.clone(),
            branch_name: self.branch_name.clone(),
            base_commit: self.base_commit.clone(),
            completed_commit: self.completed_commit.clone(),
            pr_url: self.pr_url.clone(),
            changed_files: self.changed_files.clone(),
            preset_runs: self.meter.preset_runs(),
            structured_output: self.structured_output.clone(),
            structured_output_error: self.structured_output_error.clone(),
            dependency_notes: self.dependency_notes.clone(),
            tags: self.tags.clone(),
            summary: self.summary.clone(),
            caller: self.caller.clone(),
            repo_root: Some(self.repo_root.clone()),
            prompt_preview: self.prompt_preview.clone(),
            model: self.model.clone(),
            batch_id: self.batch_id.clone(),
            cost_usd: Some(self.meter.cost_usd()).filter(|cost| *cost > 0.0),
            telemetry_summary: self.is_finished().then(|| self.telemetry_summary()),
            cancel_requested: self.cancel_requested,
        }
    }

    /// Records hand-off notes from the worktree's pre-warm sidecar.
    ///
    /// Must run while the worktree still exists: finalization removes it right after.
    pub(crate) fn capture_dependency_notes(&mut self) {
        self.dependency_notes = self
            .worktree_path
            .as_deref()
            .map(crate::worktree::delivery::dependency_notes)
            .unwrap_or_default();
    }

    pub(crate) fn finish(&mut self, outcome: SessionOutcome) {
        self.state = SessionState::Finished;
        self.ended_at = Some(Utc::now());
        self.stop_reason = Some(outcome.stop_reason);
        self.stop_detail = outcome.stop_detail;
        self.structured_output = outcome.structured_output;
        self.structured_output_error = outcome.structured_output_error;
        self.meter.set_steps(outcome.steps);
        if let Some(summary) = outcome.summary {
            self.summary = Some(summary);
        }
        if let Some(telemetry) = outcome.telemetry_summary {
            self.meter.add_exec_queue_wait(telemetry.exec_queue_wait_ms);
            self.meter.add_ram_throttle(telemetry.ram_throttle_ms);
            self.tokens = telemetry.tokens;
        }
        // Worktrees are removed right after finalization, so the settled `HEAD` and the diff
        // against the base commit have to be captured here while the worktree still exists.
        let inspected_dir = self.worktree_path.as_deref().unwrap_or(&self.working_dir);
        self.completed_commit = crate::worktree::session_completed_commit(
            self.worktree_path.as_deref(),
            &self.working_dir,
            self.base_commit.as_deref(),
        );
        self.changed_files = self
            .base_commit
            .as_deref()
            .map(|base| crate::worktree::diff_numstat(inspected_dir, base))
            .unwrap_or_default();
        if outcome.pr_url.is_some() {
            self.pr_url = outcome.pr_url;
        }
    }
}

/// First non-empty line of a prompt, cut to `max_chars` characters, for operator views.
pub fn prompt_preview(prompt: &str, max_chars: usize) -> Option<String> {
    let line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("<!--"))?;
    let mut preview: String = line.chars().take(max_chars).collect();
    if line.chars().count() > max_chars {
        preview.push('…');
    }
    Some(preview)
}

/// Clamps a [`SpawnTask`] into [`EffectiveLimits`] using the configured ceilings.
///
/// Read-only is the fail-closed default and is the only mode that never gets a worktree.
pub fn resolve_limits(
    task: &SpawnTask,
    limits: &LimitsConfig,
    rules: &RulesConfig,
    permissions: &PermissionsConfig,
) -> Result<EffectiveLimits, BrokerError> {
    let profile = task
        .resolved_profile()
        .map_err(BrokerError::InvalidRequest)?;
    if task.skills.len() > rules.max_explicit_skills {
        return Err(BrokerError::TooManySkills {
            requested: task.skills.len(),
            max: rules.max_explicit_skills,
        });
    }

    let use_worktree = profile == PolicyProfile::Editor && task.use_worktree.unwrap_or(true);
    // `allowPublishPr` may only narrow: the `[permissions] allow_publish_pr` ceiling wins over
    // any request, and an omitted request falls back to the transport default for the
    // caller's face. MCP and ACP layers already resolve their own default; this re-clamp
    // keeps a raw IPC client from widening past the ceiling.
    let transport_default = match task.caller.as_ref().map(|caller| caller.kind) {
        Some(CallerKind::Acp) => permissions.acp_allow_publish_pr_default,
        Some(CallerKind::Mcp) => permissions.mcp_allow_publish_pr_default,
        // CLI and direct IPC callers predate the field; keep their previous behaviour.
        Some(CallerKind::Cli) | None => true,
    };
    let allow_publish_pr =
        permissions.resolve_allow_publish_pr(task.allow_publish_pr, transport_default);
    Ok(EffectiveLimits {
        profile,
        max_steps: limits.clamp_max_steps(profile, task.max_steps),
        timeout_secs: limits.clamp_timeout_secs(task.timeout_secs),
        max_context_tokens: limits.clamp_context_tokens(task.max_context_tokens),
        skills: task.skills.clone(),
        use_worktree,
        keep_worktree: use_worktree && task.keep_worktree.unwrap_or(false),
        allow_publish_pr,
    })
}

/// Waits until `condition` holds, returning `false` on timeout.
pub(crate) async fn wait_until<F>(
    rx: &mut watch::Receiver<u64>,
    timeout: Option<Duration>,
    mut condition: F,
) -> Result<bool, BrokerError>
where
    F: FnMut() -> bool,
{
    if condition() {
        return Ok(true);
    }
    let wait = async {
        loop {
            if rx.changed().await.is_err() {
                return false;
            }
            if condition() {
                return true;
            }
        }
    };
    match timeout {
        Some(budget) => Ok(tokio::time::timeout(budget, wait).await.unwrap_or(false)),
        None => Ok(wait.await),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    fn task(profile: Option<PolicyProfile>) -> SpawnTask {
        SpawnTask {
            project_id: None,
            work_id: None,
            cwd: PathBuf::from("/repo"),
            read_only: None,
            profile,
            scope_paths: Vec::new(),
            prompt: "do it".to_string(),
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
            tags: Tags::new(),
            batch_id: None,
            caller: None,
            system_prompt_append: None,
            additional_directories: Vec::new(),
            allow_publish_pr: None,
            output_schema: None,
        }
    }

    #[test]
    fn limits_are_clamped_and_scout_is_the_default() {
        let limits = LimitsConfig::default();
        let rules = RulesConfig::default();

        let resolved = resolve_limits(&task(None), &limits, &rules, &PermissionsConfig::default())
            .expect("limits");
        // Absent means fail-closed read-only, and one step ceiling serves every worker.
        assert_eq!(resolved.profile, PolicyProfile::Scout);
        assert!(resolved.profile.is_read_only());
        assert_eq!(resolved.max_steps, 128, "the shared ceiling applies");
        assert_eq!(resolved.timeout_secs, 600);
        assert_eq!(resolved.max_context_tokens, 128_000);
        assert!(
            !resolved.use_worktree,
            "a read-only worker never gets a worktree"
        );
        assert!(!resolved.keep_worktree);

        let mut requested = task(Some(PolicyProfile::Editor));
        requested.max_steps = Some(999);
        requested.timeout_secs = Some(9_999);
        requested.max_context_tokens = Some(999_999);
        let resolved = resolve_limits(&requested, &limits, &rules, &PermissionsConfig::default())
            .expect("limits");
        assert_eq!(resolved.max_steps, 128);
        assert_eq!(resolved.timeout_secs, 600);
        assert_eq!(resolved.max_context_tokens, 128_000);
        assert!(resolved.use_worktree, "editor defaults to a worktree");
        assert!(!resolved.keep_worktree);
    }

    #[test]
    fn lower_requests_are_honoured_and_keep_worktree_requires_worktree() {
        let limits = LimitsConfig::default();
        let rules = RulesConfig::default();

        let mut requested = task(Some(PolicyProfile::Editor));
        requested.max_steps = Some(4);
        requested.timeout_secs = Some(30);
        requested.max_context_tokens = Some(1_000);
        let resolved = resolve_limits(&requested, &limits, &rules, &PermissionsConfig::default())
            .expect("limits");
        assert_eq!(resolved.max_steps, 4);
        assert_eq!(resolved.timeout_secs, 30);
        assert_eq!(resolved.max_context_tokens, 1_000);

        let mut scout = task(Some(PolicyProfile::Scout));
        scout.keep_worktree = Some(true);
        scout.use_worktree = Some(true);
        let resolved =
            resolve_limits(&scout, &limits, &rules, &PermissionsConfig::default()).expect("limits");
        assert!(
            !resolved.use_worktree,
            "a read-only worker can never request a worktree"
        );
        assert!(!resolved.keep_worktree);
    }

    #[test]
    fn too_many_skills_is_rejected_at_the_boundary() {
        let limits = LimitsConfig::default();
        let rules = RulesConfig::default();
        let mut requested = task(Some(PolicyProfile::Scout));
        requested.skills = (0..9).map(|i| format!("skill-{i}")).collect();
        let err = resolve_limits(&requested, &limits, &rules, &PermissionsConfig::default())
            .expect_err("too many skills");
        assert!(matches!(
            err,
            BrokerError::TooManySkills {
                requested: 9,
                max: 8
            }
        ));

        requested.skills = vec!["a".to_string(), "b".to_string()];
        let resolved = resolve_limits(&requested, &limits, &rules, &PermissionsConfig::default())
            .expect("limits");
        assert_eq!(resolved.skills, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn allow_publish_pr_applies_transport_defaults_and_the_ceiling() {
        let limits = LimitsConfig::default();
        let rules = RulesConfig::default();
        let permissions = PermissionsConfig::default();
        let caller = |kind| {
            Some(crate::protocol::CallerInfo {
                kind,
                client_name: None,
                client_version: None,
                pid: 1,
                parent_pid: None,
                parent_name: None,
                label: None,
            })
        };

        // Omitted request: MCP defaults off, ACP and CLI keep the legacy on.
        let mut mcp = task(Some(PolicyProfile::Editor));
        mcp.caller = caller(crate::protocol::CallerKind::Mcp);
        assert!(
            !resolve_limits(&mcp, &limits, &rules, &permissions)
                .expect("limits")
                .allow_publish_pr
        );
        let mut acp = task(Some(PolicyProfile::Editor));
        acp.caller = caller(crate::protocol::CallerKind::Acp);
        assert!(
            resolve_limits(&acp, &limits, &rules, &permissions)
                .expect("limits")
                .allow_publish_pr
        );

        // An explicit request is honoured inside the ceiling.
        mcp.allow_publish_pr = Some(true);
        assert!(
            resolve_limits(&mcp, &limits, &rules, &permissions)
                .expect("limits")
                .allow_publish_pr
        );

        // The ceiling cuts every request down, whatever the transport asked for.
        let capped = PermissionsConfig {
            allow_publish_pr: false,
            ..Default::default()
        };
        acp.allow_publish_pr = Some(true);
        assert!(
            !resolve_limits(&acp, &limits, &rules, &capped)
                .expect("limits")
                .allow_publish_pr
        );
    }

    #[test]
    fn meter_counters_are_independent_per_session() {
        let meter = SessionMeter::new();
        meter.set_steps(3);
        meter.add_exec_queue_wait(120);
        meter.add_ram_throttle(45);
        meter.record_cache_hit();
        meter.record_cache_miss();
        meter.record_cache_miss();

        assert_eq!(meter.steps(), 3);
        assert_eq!(meter.exec_queue_wait_ms(), 120);
        assert_eq!(meter.ram_throttle_ms(), 45);
        assert_eq!(meter.cache_counts(), (1, 2));

        let other = SessionMeter::new();
        assert_eq!(other.steps(), 0);
        assert_eq!(other.cache_counts(), (0, 0));
    }

    #[test]
    fn finished_record_exposes_telemetry_summary() {
        let mut record = SessionRecord::new(
            "sess_01J".to_string(),
            PolicyProfile::Scout,
            EffectiveLimits {
                profile: PolicyProfile::Scout,
                max_steps: 10,
                timeout_secs: 180,
                max_context_tokens: 32_000,
                skills: Vec::new(),
                use_worktree: false,
                keep_worktree: false,
                allow_publish_pr: false,
            },
            Some("proj_1".to_string()),
            Some("W-1".to_string()),
            Tags::from([("pr".to_string(), "42".to_string())]),
            PathBuf::from("/repo"),
        );
        assert!(record.status().telemetry_summary.is_none());
        let mut outcome = SessionOutcome::completed(3, "done");
        outcome.telemetry_summary = Some(SessionTelemetrySummary {
            steps: 3,
            max_steps: 10,
            duration_ms: 0,
            exec_queue_wait_ms: 7,
            ram_throttle_ms: 0,
            broker_read_cache_hits: 0,
            broker_read_cache_misses: 0,
            tokens: TokenMetrics {
                input: 11,
                cache_read: 3,
                cache_write: 2,
                output: 5,
            },
        });
        record.finish(outcome);
        let status = record.status();
        assert_eq!(status.state, SessionState::Finished);
        assert_eq!(status.stop_reason, Some(StopReason::Completed));
        assert_eq!(status.summary.as_deref(), Some("done"));
        assert_eq!(status.work_id.as_deref(), Some("W-1"));
        assert_eq!(status.project_id.as_deref(), Some("proj_1"));
        assert_eq!(status.tags.get("pr").map(String::as_str), Some("42"));
        assert_eq!(status.base_commit, None, "no worktree, no base commit");
        assert_eq!(status.completed_commit, None);
        let telemetry = status.telemetry_summary.expect("summary");
        assert_eq!(telemetry.steps, 3);
        assert_eq!(telemetry.max_steps, 10);
        assert_eq!(telemetry.exec_queue_wait_ms, 7);
        assert_eq!(telemetry.tokens.input, 11);
        assert_eq!(telemetry.tokens.output, 5);
        assert!(status.ended_at.is_some());
        let _ = BTreeMap::<String, String>::new();
    }

    #[tokio::test]
    async fn wait_until_observes_status_changes_and_times_out() {
        let (tx, mut rx) = watch::channel(0u64);
        let changed = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            tx.send_replace(1);
        });
        let check_rx = rx.clone();
        let ok = wait_until(&mut rx, Some(Duration::from_secs(5)), || {
            *check_rx.borrow() > 0
        })
        .await
        .expect("wait");
        assert!(ok);
        changed.await.expect("join");

        let (_tx, mut rx) = watch::channel(0u64);
        let timed_out = wait_until(&mut rx, Some(Duration::from_millis(20)), || false)
            .await
            .expect("wait");
        assert!(!timed_out);
    }
}
