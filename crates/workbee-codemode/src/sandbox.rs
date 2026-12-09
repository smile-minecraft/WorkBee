//! Isolated, ephemeral `rquickjs` (QuickJS-NG) sandbox execution engine.
//!
//! Enforces `.project-doc/workbee-v1-spec.md` §5.1 and §5.2:
//! - Every `execute_code` invocation creates a brand-new `AsyncRuntime` and `AsyncContext`
//!   and drops both immediately upon completion. The OS thread and the `current_thread`
//!   Tokio runtime hosting them are long-lived: a single worker thread per
//!   `CodeModeEngine` (per session) is spawned lazily on the first call and reused
//!   afterwards, so a step no longer pays for a fresh 4 MiB-stack thread plus a fresh
//!   Tokio runtime. Isolation is unchanged because the QuickJS runtime/context pair
//!   remains per-call.
//! - Global scope contains NO `fetch`, `import`, `eval`, `setTimeout`, `setInterval`, or
//!   `Proxy`; only policy-filtered `tools.*` and `mcp.<server>.<tool>` async functions are
//!   injected (and frozen). A `console` shim collects `log/info/warn/error/debug` output, and
//!   `require`, `process`, `fs`, `Deno`, `Bun` are throwing accessors whose message names the
//!   `tools.*` capability that replaces them.
//! - Hard runtime limits:
//!   1. `set_memory_limit(16 MiB)` -> `CodeModeError::MemoryLimitExceeded` + `sandboxOomKills`
//!   2. `set_interrupt_handler` (10 s wall-clock + external `CancellationToken`, also
//!      cancelling in-flight host futures) -> `CodeModeError::Timeout` / `Cancelled`.
//!      Time spent awaiting `tools.runPreset` does not count: the preset's own timeout bounds it.
//!   3. `max_host_calls = 12` -> immediate abort with `CodeModeError::HostCallLimitExceeded`

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rquickjs::context::intrinsic;
use rquickjs::function::{Async, Opt};
use rquickjs::{
    AsyncContext, AsyncRuntime, Ctx, Error as JsError, Function, Object, Promise, Value,
};
use serde_json::Value as JsonValue;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use workbee_core::PolicyEngine;

use crate::action_observer::{
    SandboxActionObserver, SandboxActionPhase, action_events, is_read_only_builtin,
};
use crate::error::CodeModeError;
use crate::host::{HostTools, dispatch_builtin_tool, enforce_builtin_policy};
use crate::mcp::McpBridge;
use crate::metrics::CodeModeMetricsCollector;
use crate::registry::{BuiltinTool, ToolEntry, ToolRegistry};
use crate::{
    MAX_HOST_CALLS, MAX_SCRIPT_BYTES, MAX_SEARCH_RESULTS, SANDBOX_MEMORY_LIMIT_BYTES,
    SANDBOX_TIMEOUT_SECS,
};

/// Configurable runtime limits for the QuickJS sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxConfig {
    /// Hard QuickJS memory limit in bytes (default: 64 MiB).
    pub memory_limit_bytes: usize,
    /// Hard script byte length cap enforced during pre-flight (default: 64 KiB).
    pub max_script_bytes: usize,
    /// Maximum host tool / MCP calls allowed per `execute_code` invocation (default: 64).
    pub max_host_calls: usize,
    /// Wall-clock timeout per `execute_code` invocation (default: 60 s).
    pub timeout: Duration,
    /// Maximum tool signatures returned by `search_tools` (default: 16).
    pub max_search_results: usize,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            memory_limit_bytes: SANDBOX_MEMORY_LIMIT_BYTES,
            max_script_bytes: MAX_SCRIPT_BYTES,
            max_host_calls: MAX_HOST_CALLS,
            timeout: Duration::from_secs(SANDBOX_TIMEOUT_SECS),
            max_search_results: MAX_SEARCH_RESULTS,
        }
    }
}

impl SandboxConfig {
    /// Builds a [`SandboxConfig`] from the `[code_mode]` section of `config.toml`.
    pub fn from_code_mode_config(cfg: &workbee_core::CodeModeConfig) -> Self {
        Self {
            memory_limit_bytes: cfg.memory_limit_mb.max(1).saturating_mul(1024 * 1024),
            max_script_bytes: cfg.max_script_bytes.max(1),
            max_host_calls: cfg.max_host_calls.max(1),
            timeout: Duration::from_secs(cfg.timeout_secs.max(1)),
            max_search_results: cfg.max_search_results.max(1),
        }
    }
}

/// Raw execution outcome produced by [`execute_in_sandbox`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SandboxRunOutput {
    /// Serialized return value from the async JavaScript snippet.
    pub output_text: String,
    /// Number of host calls actually attempted during this invocation.
    pub host_calls: u32,
}

/// Safe subset of QuickJS intrinsics (explicitly excludes `Proxy`; `Eval` is required by
/// QuickJS's internal parser/compiler and the global `eval` function is removed in `harden_globals`).
type SandboxIntrinsics = (
    intrinsic::Date,
    intrinsic::Eval,
    intrinsic::RegExpCompiler,
    intrinsic::RegExp,
    intrinsic::Json,
    intrinsic::MapSet,
    intrinsic::TypedArrays,
    intrinsic::Promise,
    intrinsic::DOMException,
);

/// How often the watcher re-checks the script clock while a `runPreset` holds it paused.
const PAUSED_CLOCK_POLL: Duration = Duration::from_millis(100);

/// Wall-clock budget of one `execute_code` run that stops while `tools.runPreset` is awaited.
///
/// A preset (`cargo check`, `cargo test`) is bounded by its own timeout, so letting the script's
/// 10 s budget also cut it off would cap every preset at 10 s. Paused time is credited back to the
/// deadline whenever a preset returns, so the script keeps exactly its own budget for JS work.
#[derive(Debug)]
struct ScriptClock {
    state: StdMutex<ClockState>,
}

#[derive(Debug)]
struct ClockState {
    deadline: Instant,
    /// Number of `runPreset` calls in flight.
    paused: usize,
    /// When the current pause (or the slice of it not yet credited) began.
    paused_since: Option<Instant>,
}

impl ScriptClock {
    fn new(timeout: Duration) -> Self {
        Self {
            state: StdMutex::new(ClockState {
                deadline: Instant::now() + timeout,
                paused: 0,
                paused_since: None,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ClockState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stops the clock until the returned guard drops (also when the host future is cancelled).
    fn pause(&self) -> ClockPause<'_> {
        let mut state = self.lock();
        if state.paused == 0 {
            state.paused_since = Some(Instant::now());
        }
        state.paused += 1;
        ClockPause(self)
    }

    fn resume(&self) {
        let mut state = self.lock();
        let now = Instant::now();
        // Credit the paused slice on every return, not only the last one, so JS that runs
        // between two concurrent presets settling is not judged against a stale deadline.
        if let Some(since) = state.paused_since.take() {
            state.deadline += now.saturating_duration_since(since);
        }
        state.paused = state.paused.saturating_sub(1);
        if state.paused > 0 {
            state.paused_since = Some(now);
        }
    }

    /// Time left for the watcher to sleep, or `None` while a preset holds the clock paused.
    fn remaining(&self) -> Option<Duration> {
        let state = self.lock();
        (state.paused == 0).then(|| state.deadline.saturating_duration_since(Instant::now()))
    }

    /// Whether the budget is spent; never while a preset holds the clock paused.
    fn expired(&self) -> bool {
        self.remaining().is_some_and(|left| left.is_zero())
    }

    /// Whether running JS has used up the budget, for the QuickJS interrupt handler.
    ///
    /// No JS runs while a script awaits a preset, and each preset credits its pause before its
    /// promise settles, so the uncredited part of a pause is ignored here: a script that starts a
    /// preset without awaiting it and then spins still stops at the original deadline.
    fn js_over_budget(&self) -> bool {
        Instant::now() >= self.lock().deadline
    }
}

/// Keeps a [`ScriptClock`] paused while alive.
#[derive(Debug)]
struct ClockPause<'a>(&'a ScriptClock);

impl Drop for ClockPause<'_> {
    fn drop(&mut self) {
        self.0.resume();
    }
}

/// Shared cancellation, limit, and error state for a single `execute_code` run.
struct ExecState {
    clock: ScriptClock,
    timeout: Duration,
    max_host_calls: usize,
    host_calls: AtomicUsize,
    action_index: AtomicUsize,
    timed_out: AtomicBool,
    cancelled: AtomicBool,
    host_call_exceeded: AtomicBool,
    timeout_recorded: AtomicBool,
    oom_recorded: AtomicBool,
    fatal_error: StdMutex<Option<CodeModeError>>,
    external_cancel: CancellationToken,
    exec_cancel: CancellationToken,
    metrics: Arc<CodeModeMetricsCollector>,
}

impl ExecState {
    fn record_timeout_once(&self) {
        if !self.timeout_recorded.swap(true, Ordering::AcqRel) {
            self.metrics.record_timeout();
        }
    }

    fn record_oom_once(&self) {
        if !self.oom_recorded.swap(true, Ordering::AcqRel) {
            self.metrics.record_oom_kill();
        }
    }

    fn record_fatal_if_empty(&self, err: CodeModeError) {
        if let Ok(mut slot) = self.fatal_error.lock()
            && slot.is_none()
        {
            *slot = Some(err);
        }
    }

    fn take_fatal(&self) -> Option<CodeModeError> {
        self.fatal_error.lock().ok().and_then(|mut s| s.take())
    }

    fn check_and_increment_host_calls(&self) -> Result<(), CodeModeError> {
        let prev = self.host_calls.fetch_add(1, Ordering::AcqRel);
        let next = prev + 1;
        if next > self.max_host_calls {
            self.host_call_exceeded.store(true, Ordering::Release);
            self.exec_cancel.cancel();
            let err = CodeModeError::HostCallLimitExceeded {
                max_calls: self.max_host_calls,
            };
            self.record_fatal_if_empty(CodeModeError::HostCallLimitExceeded {
                max_calls: self.max_host_calls,
            });
            return Err(err);
        }
        self.metrics.record_host_calls(1);
        Ok(())
    }
}

/// Input parameters bundled for [`execute_in_sandbox`].
pub(crate) struct SandboxRunParams {
    pub code: String,
    pub config: SandboxConfig,
    pub policy: Arc<PolicyEngine>,
    pub registry: ToolRegistry,
    pub host_tools: Arc<dyn HostTools>,
    pub mcp_bridge: Arc<McpBridge>,
    pub metrics: Arc<CodeModeMetricsCollector>,
    pub external_cancel: CancellationToken,
    /// Optional side-channel observer for actions with side effects.
    pub observer: Option<Arc<dyn SandboxActionObserver>>,
}

/// One queued `execute_code` run dispatched to a [`SandboxWorker`].
struct SandboxJob {
    code: String,
    config: SandboxConfig,
    policy: Arc<PolicyEngine>,
    registry: ToolRegistry,
    host_tools: Arc<dyn HostTools>,
    mcp_bridge: Arc<McpBridge>,
    state: Arc<ExecState>,
    observer: Option<Arc<dyn SandboxActionObserver>>,
    reply: oneshot::Sender<Result<SandboxRunOutput, CodeModeError>>,
}

/// Long-lived QuickJS execution worker bound to a single [`crate::CodeModeEngine`]
/// (i.e. one per session).
///
/// Owns one dedicated OS thread (4 MiB stack) running a persistent `current_thread`
/// Tokio runtime + `LocalSet`, created lazily on the first `execute_code` and reused
/// for the engine's lifetime. A step therefore no longer pays for spawning a fresh
/// OS thread and building a fresh Tokio runtime.
///
/// Every job still builds a brand-new `AsyncRuntime`/`AsyncContext` from scratch,
/// applies the memory limit, stack-size cap, interrupt handler, and host-call
/// guardrails, and drops both on completion — only the thread and Tokio runtime are
/// pooled, so the isolation guarantees are unchanged.
///
/// Dropping the owning engine closes the job channel and joins the thread, so a
/// worker never outlives its engine.
#[derive(Debug)]
pub(crate) struct SandboxWorker {
    state: StdMutex<Option<WorkerState>>,
    /// Total worker threads spawned over this handle's lifetime. Stays at 1 across
    /// arbitrarily many `execute_code` calls unless a dead worker had to be replaced.
    pub(crate) spawned: AtomicUsize,
    /// `true` while the worker thread is running. Shared with the thread so
    /// lifecycle checks can observe it race-free.
    pub(crate) alive: Arc<AtomicBool>,
}

#[derive(Debug)]
struct WorkerState {
    tx: mpsc::UnboundedSender<SandboxJob>,
    handle: JoinHandle<()>,
}

impl SandboxWorker {
    /// Creates an idle worker handle; no thread is spawned until the first job.
    pub(crate) fn new() -> Self {
        Self {
            state: StdMutex::new(None),
            spawned: AtomicUsize::new(0),
            alive: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Queues `job` on the worker, (re)starting the thread if needed.
    fn submit(&self, job: SandboxJob) -> Result<(), CodeModeError> {
        let tx = self.ensure_running()?;
        tx.send(job).map_err(|_| {
            CodeModeError::RuntimeInit("sandbox worker terminated unexpectedly".to_string())
        })
    }

    /// Returns a sender for the live worker, starting (or restarting) the
    /// thread when none is alive.
    fn ensure_running(&self) -> Result<mpsc::UnboundedSender<SandboxJob>, CodeModeError> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let running = guard.as_ref().is_some_and(|ws| !ws.tx.is_closed());
        if !running {
            if let Some(dead) = guard.take() {
                // The previous thread has exited (its channel is closed), so
                // joining it returns immediately and reaps it.
                let WorkerState { handle, .. } = dead;
                let _ = handle.join();
            }
            let started = start_worker(Arc::clone(&self.alive))?;
            self.spawned.fetch_add(1, Ordering::AcqRel);
            *guard = Some(started);
        }
        Ok(guard.as_ref().expect("worker just started").tx.clone())
    }
}

impl Drop for SandboxWorker {
    fn drop(&mut self) {
        let slot = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        if let Some(WorkerState { tx, handle }) = slot.take() {
            // Close the job channel, then wait for the worker to finish its
            // current job (if any) and exit. `execute_code` borrows the
            // engine, so no job is in flight here unless its caller future
            // was dropped — in which case the job observes abandonment,
            // cancels promptly, and this join still returns quickly.
            drop(tx);
            let _ = handle.join();
        }
    }
}

/// Clears the worker's `alive` flag when the worker thread exits (incl. panic).
struct WorkerAliveGuard(Arc<AtomicBool>);

impl Drop for WorkerAliveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn start_worker(alive: Arc<AtomicBool>) -> Result<WorkerState, CodeModeError> {
    let (tx, mut rx) = mpsc::unbounded_channel::<SandboxJob>();
    let handle = std::thread::Builder::new()
        .name("workbee-qjs".to_string())
        .stack_size(4 * 1024 * 1024)
        .spawn(move || {
            alive.store(true, Ordering::Release);
            let _alive_guard = WorkerAliveGuard(Arc::clone(&alive));
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                // Nothing can run without a runtime; `ensure_running` sees the
                // closed channel and respawns on the next submit.
                Err(_) => return,
            };
            let local = tokio::task::LocalSet::new();
            local.block_on(&rt, async move {
                while let Some(job) = rx.recv().await {
                    run_job(job).await;
                }
            });
        })
        .map_err(|err| {
            CodeModeError::RuntimeInit(format!("failed to spawn QuickJS worker thread: {err}"))
        })?;
    Ok(WorkerState { tx, handle })
}

/// Runs one queued job on the worker: arms the timeout watchdog, executes the
/// snippet in a fresh QuickJS runtime/context, and replies on the job's
/// oneshot channel.
///
/// If the caller abandons the run (drops its receive future) the job is
/// cancelled promptly instead of occupying the worker until its own timeout;
/// a job that was still queued when abandoned is skipped entirely.
async fn run_job(job: SandboxJob) {
    let SandboxJob {
        code,
        config,
        policy,
        registry,
        host_tools,
        mcp_bridge,
        state,
        observer,
        mut reply,
    } = job;
    let outcome = if reply.is_closed() {
        Err(CodeModeError::Cancelled)
    } else {
        // Watchdog: cancels in-flight host futures immediately on timeout or
        // external cancel. It runs as a local task on this worker's runtime; the
        // guard stops it when the job ends (also on panic).
        let watcher_done = CancellationToken::new();
        let _watcher = WatcherGuard {
            done: watcher_done.clone(),
            handle: Some(tokio::task::spawn_local(watch_limits(
                Arc::clone(&state),
                watcher_done,
            ))),
        };

        let mut run = Box::pin(run_quickjs_async(QuickJsRun {
            code,
            config,
            policy,
            registry,
            host_tools,
            mcp_bridge,
            state: Arc::clone(&state),
            observer,
        }));
        let mut abandoned = false;
        loop {
            tokio::select! {
                biased;
                res = &mut run => break res,
                _ = reply.closed(), if !abandoned => {
                    abandoned = true;
                    state.cancelled.store(true, Ordering::Release);
                    state.exec_cancel.cancel();
                }
            }
        }
    };
    let _ = reply.send(outcome);
}

/// Aborts a per-job watchdog task on drop (job end, panic, or abandonment).
struct WatcherGuard {
    done: CancellationToken,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for WatcherGuard {
    fn drop(&mut self) {
        self.done.cancel();
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

/// Timeout/cancel watchdog for one run: flags the terminal state and cancels
/// in-flight host futures immediately on timeout or external cancellation.
async fn watch_limits(state: Arc<ExecState>, done: CancellationToken) {
    loop {
        let wait = state.clock.remaining().unwrap_or(PAUSED_CLOCK_POLL);
        tokio::select! {
            () = tokio::time::sleep(wait) => {
                if state.clock.expired() {
                    state.timed_out.store(true, Ordering::Release);
                    state.exec_cancel.cancel();
                    break;
                }
            }
            () = state.external_cancel.cancelled() => {
                state.cancelled.store(true, Ordering::Release);
                state.exec_cancel.cancel();
                break;
            }
            () = done.cancelled() => break,
        }
    }
}

/// Executes a pre-flight-validated JavaScript snippet inside a brand-new, ephemeral
/// QuickJS-NG `AsyncRuntime` / `AsyncContext`, dispatched to the engine's long-lived
/// sandbox worker thread.
pub(crate) async fn execute_in_sandbox(
    params: SandboxRunParams,
    worker: &SandboxWorker,
) -> Result<SandboxRunOutput, CodeModeError> {
    let SandboxRunParams {
        code,
        config,
        policy,
        registry,
        host_tools,
        mcp_bridge,
        metrics,
        external_cancel,
        observer,
    } = params;
    if external_cancel.is_cancelled() {
        return Err(CodeModeError::Cancelled);
    }

    let exec_cancel = external_cancel.child_token();
    let state = Arc::new(ExecState {
        clock: ScriptClock::new(config.timeout),
        timeout: config.timeout,
        max_host_calls: config.max_host_calls,
        host_calls: AtomicUsize::new(0),
        action_index: AtomicUsize::new(0),
        timed_out: AtomicBool::new(false),
        cancelled: AtomicBool::new(false),
        host_call_exceeded: AtomicBool::new(false),
        timeout_recorded: AtomicBool::new(false),
        oom_recorded: AtomicBool::new(false),
        fatal_error: StdMutex::new(None),
        external_cancel: external_cancel.clone(),
        exec_cancel: exec_cancel.clone(),
        metrics: Arc::clone(&metrics),
    });

    let (reply_tx, reply_rx) = oneshot::channel();
    worker.submit(SandboxJob {
        code,
        config,
        policy,
        registry,
        host_tools,
        mcp_bridge,
        state,
        observer,
        reply: reply_tx,
    })?;

    reply_rx.await.map_err(|_| {
        CodeModeError::RuntimeInit("sandbox worker terminated unexpectedly".to_string())
    })?
}

/// Inputs of one QuickJS execution, grouped so the entry point stays readable.
struct QuickJsRun {
    code: String,
    config: SandboxConfig,
    policy: Arc<PolicyEngine>,
    registry: ToolRegistry,
    host_tools: Arc<dyn HostTools>,
    mcp_bridge: Arc<McpBridge>,
    state: Arc<ExecState>,
    observer: Option<Arc<dyn SandboxActionObserver>>,
}

async fn run_quickjs_async(run: QuickJsRun) -> Result<SandboxRunOutput, CodeModeError> {
    let QuickJsRun {
        code,
        config,
        policy,
        registry,
        host_tools,
        mcp_bridge,
        state,
        observer,
    } = run;
    let qjs_rt = AsyncRuntime::new()
        .map_err(|err| CodeModeError::RuntimeInit(format!("AsyncRuntime::new failed: {err}")))?;

    qjs_rt.set_memory_limit(config.memory_limit_bytes).await;
    qjs_rt.set_max_stack_size(512 * 1024).await;

    let int_state = Arc::clone(&state);
    qjs_rt
        .set_interrupt_handler(Some(Box::new(move || {
            if int_state.host_call_exceeded.load(Ordering::Acquire) {
                return true;
            }
            // Also covers caller abandonment (the execute_code future was
            // dropped): abort promptly instead of spinning until the clock ends.
            if int_state.cancelled.load(Ordering::Acquire) {
                int_state.exec_cancel.cancel();
                return true;
            }
            if int_state.external_cancel.is_cancelled() {
                int_state.cancelled.store(true, Ordering::Release);
                int_state.exec_cancel.cancel();
                return true;
            }
            if int_state.clock.js_over_budget() {
                int_state.timed_out.store(true, Ordering::Release);
                int_state.exec_cancel.cancel();
                return true;
            }
            false
        })))
        .await;

    let qjs_ctx = AsyncContext::builder()
        .with::<SandboxIntrinsics>()
        .build_async(&qjs_rt)
        .await
        .map_err(|err| {
            CodeModeError::RuntimeInit(format!("AsyncContext::build_async failed: {err}"))
        })?;

    let allowed_builtins = registry.allowed_builtins();
    let allowed_mcp: Vec<ToolEntry> = registry.allowed_mcp_tools().into_iter().cloned().collect();
    let exec_state = Arc::clone(&state);
    let tools_observer = observer.clone();

    let eval_result = qjs_ctx
        .async_with(async move |ctx| -> Result<String, CodeModeError> {
            harden_globals(&ctx)?;
            inject_tools_object(
                &ctx,
                &allowed_builtins,
                &policy,
                &host_tools,
                &exec_state,
                &tools_observer,
            )?;
            inject_mcp_object(&ctx, &allowed_mcp, &policy, &mcp_bridge, &exec_state)?;

            let wrapped = format!("(async function __workbee_entry__() {{\n{code}\n}})()");
            let promise: Promise<'_> = ctx.eval(wrapped).map_err(|err| {
                classify_js_error(&ctx, err, &exec_state, config.memory_limit_bytes)
            })?;

            let value: Value<'_> = promise.into_future().await.map_err(|err| {
                classify_js_error(&ctx, err, &exec_state, config.memory_limit_bytes)
            })?;
            let was_undefined = value.is_undefined();
            let rendered =
                js_value_to_output_string(&ctx, value, &exec_state, config.memory_limit_bytes)?;
            Ok(compose_console_output(
                rendered,
                was_undefined,
                console_logs(&ctx),
            ))
        })
        .await;

    // Explicitly drop context and runtime before returning so memory is reclaimed immediately.
    drop(qjs_ctx);
    drop(qjs_rt);

    // The run is over: let a collapsing observer settle its summary card with the final count.
    if let Some(observer) = observer.as_ref() {
        observer.on_finish();
    }

    match eval_result {
        Ok(Ok(output_text)) => {
            // Double-check if a fatal host error or timeout occurred concurrently.
            if let Some(err) = check_terminal_flags(&state) {
                return Err(err);
            }
            let host_calls = state
                .host_calls
                .load(Ordering::Acquire)
                .min(u32::MAX as usize) as u32;
            Ok(SandboxRunOutput {
                output_text,
                host_calls,
            })
        }
        Ok(Err(err)) => {
            if let Some(override_err) = check_terminal_flags(&state) {
                return Err(override_err);
            }
            Err(err)
        }
        Err(job_err) => {
            if let Some(override_err) = check_terminal_flags(&state) {
                return Err(override_err);
            }
            let msg = job_err.to_string();
            if is_oom_message(&msg) {
                state.record_oom_once();
                return Err(CodeModeError::MemoryLimitExceeded {
                    limit_bytes: config.memory_limit_bytes,
                    detail: msg,
                });
            }
            Err(CodeModeError::JsException(msg))
        }
    }
}

fn check_terminal_flags(state: &ExecState) -> Option<CodeModeError> {
    if state.host_call_exceeded.load(Ordering::Acquire) {
        return Some(CodeModeError::HostCallLimitExceeded {
            max_calls: state.max_host_calls,
        });
    }
    if state.timed_out.load(Ordering::Acquire) {
        state.record_timeout_once();
        return Some(CodeModeError::Timeout {
            timeout_secs: state.timeout.as_secs().max(1),
        });
    }
    if state.cancelled.load(Ordering::Acquire) || state.external_cancel.is_cancelled() {
        return Some(CodeModeError::Cancelled);
    }
    if let Some(fatal) = state.take_fatal() {
        return Some(fatal);
    }
    None
}

fn harden_globals(ctx: &Ctx<'_>) -> Result<(), CodeModeError> {
    let globals = ctx.globals();
    for name in [
        "eval",
        "fetch",
        "setTimeout",
        "setInterval",
        "setImmediate",
        "clearTimeout",
        "clearInterval",
        "queueMicrotask",
    ] {
        let _ = globals.remove(name);
    }

    // The Eval intrinsic must stay loaded so the host can compile the entry wrapper, which means
    // the `Function` family of constructors could still be reached at runtime through computed
    // property access (e.g. `({})['con' + 'structor']['con' + 'structor']`). Replace every
    // dynamic-code constructor with a thrower so model code can never compile new code.
    ctx.eval::<(), _>(
        r#"(() => {
            const thrower = function () { throw new TypeError("dynamic code generation is disabled"); };
            const ctors = [
                Function,
                (async function () {}).constructor,
                (function* () {}).constructor,
                (async function* () {}).constructor,
            ];
            for (const C of ctors) {
                Object.defineProperty(C.prototype, "constructor", {
                    value: thrower, writable: false, enumerable: false, configurable: false,
                });
            }
            delete globalThis.Function;
        })();"#,
    )
    .map_err(|err| CodeModeError::RuntimeInit(format!("disable dynamic code failed: {err}")))?;
    install_runtime_globals(ctx)
}

/// Installs the `console` shim and readable errors for host globals the sandbox does not provide.
///
/// `console.log/info/warn/error/debug` append to a hidden array that the engine appends to the
/// returned value (see [`compose_console_output`]). `require`, `process`, `fs`, `Deno` and `Bun`
/// stay unavailable, but using them now throws one sentence naming the `tools.*` capability that
/// replaces them instead of a bare `X is not defined` ReferenceError.
fn install_runtime_globals(ctx: &Ctx<'_>) -> Result<(), CodeModeError> {
    ctx.eval::<(), _>(
        r#"(() => {
            delete globalThis.console;
            const logs = [];
            const format = (value) => {
                if (typeof value === "string") return value;
                if (value instanceof Error) return value.stack || String(value);
                try {
                    const text = JSON.stringify(value);
                    return text === undefined ? String(value) : text;
                } catch (_) {
                    return String(value);
                }
            };
            const shim = {};
            for (const level of ["log", "info", "warn", "error", "debug"]) {
                shim[level] = (...args) => {
                    const line = args.map(format).join(" ");
                    logs.push(level === "log" ? line : `[${level}] ${line}`);
                };
            }
            Object.freeze(shim);
            Object.defineProperty(globalThis, "console", {
                value: shim, writable: false, configurable: false,
            });
            Object.defineProperty(globalThis, "__workbee_console_logs__", {
                value: logs, writable: false, configurable: false,
            });

            const blocked = {
                require: "`require` is not available in this sandbox; use the built-in tools.* functions (for example tools.readFile or tools.runPreset) or mcp.* tools instead.",
                process: "`process` is not available in this sandbox; use tools.runPreset to run an allowlisted project command and tools.* for files and search.",
                fs: "`fs` is not available in this sandbox; use tools.readFile, tools.readFiles, tools.writeFile, tools.editFile or tools.applyPatch instead.",
                Deno: "`Deno` is not available in this sandbox; use tools.runPreset to run an allowlisted project command.",
                Bun: "`Bun` is not available in this sandbox; use tools.runPreset to run an allowlisted project command.",
            };
            for (const [name, message] of Object.entries(blocked)) {
                delete globalThis[name];
                Object.defineProperty(globalThis, name, {
                    get() { throw new Error(message); },
                    set() { throw new Error(message); },
                    enumerable: false,
                    configurable: false,
                });
            }
        })();"#,
    )
    .map_err(|err| CodeModeError::RuntimeInit(format!("install sandbox globals failed: {err}")))?;
    Ok(())
}

/// Collects the lines `console.*` recorded during this run.
fn console_logs(ctx: &Ctx<'_>) -> Vec<String> {
    let Ok(logs) = ctx
        .globals()
        .get::<_, rquickjs::Array>("__workbee_console_logs__")
    else {
        return Vec::new();
    };
    logs.iter::<String>().flatten().collect()
}

/// Combines the script's return value with the `console` output of the run.
///
/// With no console output the text is exactly the return value's rendering, unchanged. Logs alone
/// (the script returned `undefined`) become the answer, and a real return value keeps the logs
/// after a `[console logs]` marker.
fn compose_console_output(rendered: String, was_undefined: bool, logs: Vec<String>) -> String {
    if logs.is_empty() {
        return rendered;
    }
    let block = logs.join("\n");
    if was_undefined {
        block
    } else {
        format!("{rendered}\n[console logs]\n{block}")
    }
}

fn inject_tools_object<'js>(
    ctx: &Ctx<'js>,
    allowed_builtins: &[BuiltinTool],
    policy: &Arc<PolicyEngine>,
    host_tools: &Arc<dyn HostTools>,
    state: &Arc<ExecState>,
    observer: &Option<Arc<dyn SandboxActionObserver>>,
) -> Result<(), CodeModeError> {
    let tools_obj = Object::new(ctx.clone())
        .map_err(|err| CodeModeError::RuntimeInit(format!("create tools object failed: {err}")))?;

    for builtin in allowed_builtins {
        let js_name = builtin.js_name();
        let pauses_script_clock = matches!(
            builtin,
            BuiltinTool::RunPreset | BuiltinTool::PublishPr | BuiltinTool::Diagnostics
        );
        let policy = Arc::clone(policy);
        let host_tools = Arc::clone(host_tools);
        let state = Arc::clone(state);
        let observer = observer.clone();

        let func = Function::new(
            ctx.clone(),
            Async(move |ctx: Ctx<'js>, raw_args: Opt<Value<'js>>| {
                let policy = Arc::clone(&policy);
                let host_tools = Arc::clone(&host_tools);
                let state = Arc::clone(&state);
                let observer = observer.clone();
                async move {
                    state
                        .check_and_increment_host_calls()
                        .map_err(|err| throw_js_error(&ctx, err.to_string()))?;
                    let step = state.host_calls.load(Ordering::Acquire) as u32;
                    if is_read_only_builtin(js_name)
                        && let Some(observer) = observer.as_ref()
                    {
                        observer.on_read_only_call();
                    }

                    let args_json = js_opt_arg_to_json(&ctx, raw_args)
                        .map_err(|err| throw_js_error(&ctx, err.to_string()))?;

                    if let Err(err) = enforce_builtin_policy(&policy, js_name, &args_json) {
                        let msg = err.to_string();
                        emit_sandbox_actions(
                            observer.as_ref(),
                            js_name,
                            &args_json,
                            None,
                            Some(msg.as_str()),
                            step,
                            &state,
                        );
                        state.record_fatal_if_empty(err);
                        return Err(throw_js_error(&ctx, msg));
                    }

                    // Long-running calls open their card before the host work starts so the
                    // client shows `Running` for the whole preset or publish.
                    let early_index = (pauses_script_clock && observer.is_some())
                        .then(|| state.action_index.fetch_add(1, Ordering::AcqRel));
                    if let Some(index) = early_index {
                        emit_sandbox_phase(
                            observer.as_ref(),
                            js_name,
                            &args_json,
                            CardEvent::Started,
                            step,
                            index,
                        );
                    }

                    let exec_cancel = state.exec_cancel.clone();
                    let _clock_pause = pauses_script_clock.then(|| state.clock.pause());
                    let call_res = tokio::select! {
                        res = dispatch_builtin_tool(host_tools.as_ref(), js_name, args_json.clone()) => res,
                        () = exec_cancel.cancelled() => {
                            if state.timed_out.load(Ordering::Acquire) {
                                Err(CodeModeError::Timeout {
                                    timeout_secs: state.timeout.as_secs().max(1),
                                })
                            } else {
                                Err(CodeModeError::Cancelled)
                            }
                        }
                    };

                    match call_res {
                        Ok(val) => {
                            match early_index {
                                Some(index) => emit_sandbox_phase(
                                    observer.as_ref(),
                                    js_name,
                                    &args_json,
                                    CardEvent::FinishedOk(&val),
                                    step,
                                    index,
                                ),
                                None => emit_sandbox_actions(
                                    observer.as_ref(),
                                    js_name,
                                    &args_json,
                                    Some(&val),
                                    None,
                                    step,
                                    &state,
                                ),
                            }
                            json_to_js_value(&ctx, &val)
                                .map_err(|err| throw_js_error(&ctx, err.to_string()))
                        }
                        Err(err) => {
                            let msg = err.to_string();
                            match early_index {
                                Some(index) => emit_sandbox_phase(
                                    observer.as_ref(),
                                    js_name,
                                    &args_json,
                                    CardEvent::FinishedErr(msg.as_str()),
                                    step,
                                    index,
                                ),
                                None => emit_sandbox_actions(
                                    observer.as_ref(),
                                    js_name,
                                    &args_json,
                                    None,
                                    Some(msg.as_str()),
                                    step,
                                    &state,
                                ),
                            }
                            Err(throw_js_error(&ctx, msg))
                        }
                    }
                }
            }),
        )
        .map_err(|err| CodeModeError::RuntimeInit(format!("bind tools.{js_name} failed: {err}")))?;

        tools_obj.set(js_name, func).map_err(|err| {
            CodeModeError::RuntimeInit(format!("set tools.{js_name} failed: {err}"))
        })?;
    }

    freeze_object(ctx, &tools_obj)?;
    ctx.globals()
        .set("tools", tools_obj)
        .map_err(|err| CodeModeError::RuntimeInit(format!("set global tools failed: {err}")))?;
    Ok(())
}

fn inject_mcp_object<'js>(
    ctx: &Ctx<'js>,
    allowed_mcp: &[ToolEntry],
    policy: &Arc<PolicyEngine>,
    mcp_bridge: &Arc<McpBridge>,
    state: &Arc<ExecState>,
) -> Result<(), CodeModeError> {
    let mcp_root = Object::new(ctx.clone())
        .map_err(|err| CodeModeError::RuntimeInit(format!("create mcp object failed: {err}")))?;

    let mut by_server: BTreeMap<String, Vec<&ToolEntry>> = BTreeMap::new();
    for entry in allowed_mcp {
        if let Some(server) = &entry.mcp_server {
            by_server.entry(server.clone()).or_default().push(entry);
        }
    }

    for (server_name, entries) in by_server {
        let server_obj = Object::new(ctx.clone()).map_err(|err| {
            CodeModeError::RuntimeInit(format!("create mcp.{server_name} object failed: {err}"))
        })?;

        for entry in entries {
            let Some(tool_name) = entry.mcp_tool.clone() else {
                continue;
            };
            let srv = server_name.clone();
            let tool = tool_name.clone();
            let policy = Arc::clone(policy);
            let bridge = Arc::clone(mcp_bridge);
            let state = Arc::clone(state);

            let func = Function::new(
                ctx.clone(),
                Async(move |ctx: Ctx<'js>, raw_args: Opt<Value<'js>>| {
                    let srv = srv.clone();
                    let tool = tool.clone();
                    let policy = Arc::clone(&policy);
                    let bridge = Arc::clone(&bridge);
                    let state = Arc::clone(&state);
                    async move {
                        state
                            .check_and_increment_host_calls()
                            .map_err(|err| throw_js_error(&ctx, err.to_string()))?;

                        let args_json = js_opt_arg_to_json(&ctx, raw_args)
                            .map_err(|err| throw_js_error(&ctx, err.to_string()))?;

                        let exec_cancel = state.exec_cancel.clone();
                        let _clock_pause = state.clock.pause();
                        let call_res = tokio::select! {
                            res = bridge.call_tool(&policy, &srv, &tool, args_json) => res,
                            () = exec_cancel.cancelled() => {
                                if state.timed_out.load(Ordering::Acquire) {
                                    Err(CodeModeError::Timeout {
                                        timeout_secs: state.timeout.as_secs().max(1),
                                    })
                                } else {
                                    Err(CodeModeError::Cancelled)
                                }
                            }
                        };

                        match call_res {
                            Ok(val) => json_to_js_value(&ctx, &val)
                                .map_err(|err| throw_js_error(&ctx, err.to_string())),
                            Err(err) => {
                                let msg = err.to_string();
                                if matches!(err, CodeModeError::PolicyDenied { .. }) {
                                    state.record_fatal_if_empty(err);
                                }
                                Err(throw_js_error(&ctx, msg))
                            }
                        }
                    }
                }),
            )
            .map_err(|err| {
                CodeModeError::RuntimeInit(format!(
                    "bind mcp.{server_name}.{tool_name} failed: {err}"
                ))
            })?;

            server_obj.set(tool_name.as_str(), func).map_err(|err| {
                CodeModeError::RuntimeInit(format!(
                    "set mcp.{server_name}.{tool_name} failed: {err}"
                ))
            })?;
        }

        freeze_object(ctx, &server_obj)?;
        mcp_root
            .set(server_name.as_str(), server_obj)
            .map_err(|err| {
                CodeModeError::RuntimeInit(format!("set mcp.{server_name} failed: {err}"))
            })?;
    }

    freeze_object(ctx, &mcp_root)?;
    ctx.globals()
        .set("mcp", mcp_root)
        .map_err(|err| CodeModeError::RuntimeInit(format!("set global mcp failed: {err}")))?;
    Ok(())
}

/// One side of a host call whose card opens before the call and settles after it.
enum CardEvent<'a> {
    Started,
    FinishedOk(&'a JsonValue),
    FinishedErr(&'a str),
}

/// Emits only one phase of such a host call.
fn emit_sandbox_phase(
    observer: Option<&Arc<dyn SandboxActionObserver>>,
    tool_name: &str,
    args: &JsonValue,
    card: CardEvent<'_>,
    step: u32,
    action_index: usize,
) {
    let Some(observer) = observer else {
        return;
    };
    let (result, error, phase) = match card {
        CardEvent::Started => (None, None, SandboxActionPhase::Started),
        CardEvent::FinishedOk(result) => (Some(result), None, SandboxActionPhase::Finished),
        CardEvent::FinishedErr(error) => (None, Some(error), SandboxActionPhase::Finished),
    };
    for event in action_events(tool_name, args, result, error, step, action_index, None) {
        if event.phase == phase {
            observer.on_action(event);
        }
    }
}

fn emit_sandbox_actions(
    observer: Option<&Arc<dyn SandboxActionObserver>>,
    tool_name: &str,
    args: &JsonValue,
    result: Option<&JsonValue>,
    error: Option<&str>,
    step: u32,
    state: &ExecState,
) {
    let Some(observer) = observer else {
        return;
    };
    if is_read_only_builtin(tool_name) {
        return;
    }
    let mut index = state.action_index.fetch_add(1, Ordering::AcqRel);
    let files = if tool_name == "applyPatch" {
        result
            .and_then(|value| value.get("files"))
            .and_then(JsonValue::as_array)
            .cloned()
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let targets: Vec<Option<&JsonValue>> = if files.is_empty() {
        vec![None]
    } else {
        files.iter().map(Some).collect()
    };
    for per_file in targets {
        let events = action_events(tool_name, args, result, error, step, index, per_file);
        for event in events {
            observer.on_action(event);
        }
        index = index.wrapping_add(1);
    }
}

fn freeze_object<'js>(ctx: &Ctx<'js>, obj: &Object<'js>) -> Result<(), CodeModeError> {
    let object_ctor: Object<'js> = ctx
        .globals()
        .get("Object")
        .map_err(|err| CodeModeError::RuntimeInit(format!("get Object failed: {err}")))?;
    let freeze: Function<'js> = object_ctor
        .get("freeze")
        .map_err(|err| CodeModeError::RuntimeInit(format!("get Object.freeze failed: {err}")))?;
    let _: Value<'js> = freeze
        .call((obj.clone(),))
        .map_err(|err| CodeModeError::RuntimeInit(format!("Object.freeze failed: {err}")))?;
    Ok(())
}

fn js_opt_arg_to_json<'js>(
    ctx: &Ctx<'js>,
    raw_args: Opt<Value<'js>>,
) -> Result<JsonValue, CodeModeError> {
    let Some(val) = raw_args.0 else {
        return Ok(JsonValue::Object(serde_json::Map::new()));
    };
    if val.is_undefined() || val.is_null() {
        return Ok(JsonValue::Object(serde_json::Map::new()));
    }
    let json_str = ctx
        .json_stringify(&val)
        .map_err(|err| CodeModeError::JsException(format!("failed to serialize arguments: {err}")))?
        .and_then(|s| s.to_string().ok())
        .unwrap_or_else(|| "{}".to_string());
    serde_json::from_str(&json_str).map_err(|err| {
        CodeModeError::JsException(format!("failed to parse serialized arguments: {err}"))
    })
}

fn json_to_js_value<'js>(ctx: &Ctx<'js>, value: &JsonValue) -> Result<Value<'js>, CodeModeError> {
    let raw = serde_json::to_string(value).map_err(|err| {
        CodeModeError::JsException(format!("serialize host result failed: {err}"))
    })?;
    ctx.json_parse(raw).map_err(|err| {
        CodeModeError::JsException(format!("parse host result into JS failed: {err}"))
    })
}

fn js_value_to_output_string<'js>(
    ctx: &Ctx<'js>,
    value: Value<'js>,
    state: &ExecState,
    memory_limit_bytes: usize,
) -> Result<String, CodeModeError> {
    if value.is_undefined() {
        return Ok("null".to_string());
    }
    if let Some(s) = value.as_string() {
        return s
            .to_string()
            .map_err(|err| classify_js_error(ctx, err, state, memory_limit_bytes));
    }
    match ctx.json_stringify(&value) {
        Ok(Some(s)) => s
            .to_string()
            .map_err(|err| classify_js_error(ctx, err, state, memory_limit_bytes)),
        Ok(None) => Ok("null".to_string()),
        Err(err) => Err(classify_js_error(ctx, err, state, memory_limit_bytes)),
    }
}

fn throw_js_error(ctx: &Ctx<'_>, msg: String) -> JsError {
    match rquickjs::String::from_str(ctx.clone(), &msg) {
        Ok(js_str) => ctx.throw(js_str.into_value()),
        Err(err) => err,
    }
}

fn classify_js_error(
    ctx: &Ctx<'_>,
    err: JsError,
    state: &ExecState,
    memory_limit_bytes: usize,
) -> CodeModeError {
    if let Some(terminal) = check_terminal_flags(state) {
        return terminal;
    }

    if matches!(err, JsError::Allocation) {
        state.record_oom_once();
        return CodeModeError::MemoryLimitExceeded {
            limit_bytes: memory_limit_bytes,
            detail: "QuickJS allocation failed".to_string(),
        };
    }

    let caught = ctx.catch();
    let detail = if let Some(exc) = caught.as_exception() {
        exc.message().unwrap_or_else(|| format!("{exc:?}"))
    } else if let Some(s) = caught.as_string() {
        s.to_string().unwrap_or_else(|_| err.to_string())
    } else {
        err.to_string()
    };

    if is_oom_message(&detail) {
        state.record_oom_once();
        return CodeModeError::MemoryLimitExceeded {
            limit_bytes: memory_limit_bytes,
            detail,
        };
    }

    if detail.to_ascii_lowercase().contains("interrupted") {
        if state.host_call_exceeded.load(Ordering::Acquire) {
            return CodeModeError::HostCallLimitExceeded {
                max_calls: state.max_host_calls,
            };
        }
        if state.timed_out.load(Ordering::Acquire) {
            state.record_timeout_once();
            return CodeModeError::Timeout {
                timeout_secs: state.timeout.as_secs().max(1),
            };
        }
        if state.cancelled.load(Ordering::Acquire) || state.external_cancel.is_cancelled() {
            return CodeModeError::Cancelled;
        }
    }

    CodeModeError::JsException(detail)
}

fn is_oom_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("out of memory") || lower.contains("allocation failed")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::{Value, json};
    use tokio::sync::Notify;
    use workbee_core::{PolicyConfig, PolicyProfile, PresetsConfig};

    use super::*;
    use crate::engine::{CodeModeEngine, ExecuteCodeRequest};
    use crate::host::{
        ApplyPatchRequest, EditFileRequest, HostFuture, ListFilesRequest, PublishPrRequest,
        ReadFileRequest, ReadSkillRequest, ReadSpillRequest, RunPresetRequest, SearchTextRequest,
    };

    /// Records the side-channel events one sandbox run produced.
    #[derive(Debug, Default)]
    struct RecordingObserver {
        events: StdMutex<Vec<crate::action_observer::SandboxActionEvent>>,
    }

    impl RecordingObserver {
        fn events(&self) -> Vec<crate::action_observer::SandboxActionEvent> {
            self.events.lock().expect("events lock").clone()
        }
    }

    impl crate::action_observer::SandboxActionObserver for RecordingObserver {
        fn on_action(&self, event: crate::action_observer::SandboxActionEvent) {
            self.events.lock().expect("events lock").push(event);
        }

        fn on_read_only_call(&self) {}
    }

    /// Host whose `runPreset` blocks until the test releases it, proving when the card opened.
    #[derive(Debug, Default)]
    struct BlockingPresetHost {
        entered: Notify,
        release: Notify,
    }

    impl HostTools for BlockingPresetHost {
        fn read_file(&self, _req: ReadFileRequest) -> HostFuture<'_, Value> {
            Box::pin(async { Ok(json!("file")) })
        }
        fn search_text(&self, _req: SearchTextRequest) -> HostFuture<'_, Value> {
            Box::pin(async { Ok(json!([])) })
        }
        fn list_files(&self, _req: ListFilesRequest) -> HostFuture<'_, Value> {
            Box::pin(async { Ok(json!([])) })
        }
        fn read_skill(&self, _req: ReadSkillRequest) -> HostFuture<'_, Value> {
            Box::pin(async { Ok(json!("")) })
        }
        fn read_spill(&self, _req: ReadSpillRequest) -> HostFuture<'_, Value> {
            Box::pin(async { Ok(json!({})) })
        }
        fn apply_patch(&self, _req: ApplyPatchRequest) -> HostFuture<'_, Value> {
            Box::pin(async { Ok(json!({})) })
        }
        fn edit_file(&self, _req: EditFileRequest) -> HostFuture<'_, Value> {
            Box::pin(async { Ok(json!({})) })
        }
        fn run_preset(&self, req: RunPresetRequest) -> HostFuture<'_, Value> {
            Box::pin(async move {
                self.entered.notify_one();
                self.release.notified().await;
                Ok(json!({
                    "preset": req.preset,
                    "exitCode": 0,
                    "stdout": "ok",
                    "stderr": "",
                    "timedOut": false,
                }))
            })
        }
        fn publish_pr(&self, _req: PublishPrRequest) -> HostFuture<'_, Value> {
            Box::pin(async { Ok(json!({})) })
        }
        fn diagnostics(&self, _req: crate::host::DiagnosticsRequest) -> HostFuture<'_, Value> {
            Box::pin(async move {
                self.entered.notify_one();
                self.release.notified().await;
                Ok(json!({
                    "runner": "cargo",
                    "preset": "cargo",
                    "exitCode": 0,
                    "timedOut": false,
                    "errorCount": 0,
                    "warningCount": 0,
                    "diagnostics": [],
                    "filteredSensitive": 0,
                    "truncated": false,
                }))
            })
        }
    }

    fn test_engine(root: PathBuf, host: Arc<dyn HostTools>) -> CodeModeEngine {
        let policy = PolicyEngine::new(PolicyConfig {
            profile: PolicyProfile::Editor,
            worktree_root: root,
            scope_paths: vec!["src/**".to_string()],
            session_temp_dir: None,
            allow_in_place: true,
            network_access: workbee_core::NetworkAccess::Deny,
            presets: PresetsConfig {
                editor: vec!["cargo test".to_string()],
                ..PresetsConfig::default()
            },
            mcp_allowlist: Default::default(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: true,
        })
        .expect("policy");
        CodeModeEngine::with_config(
            Arc::new(policy),
            host,
            Arc::new(McpBridge::empty()),
            SandboxConfig::default(),
        )
    }

    fn request(code: &str) -> ExecuteCodeRequest {
        ExecuteCodeRequest {
            code: code.to_string(),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn diagnostics_card_starts_before_the_host_call_returns() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let host = Arc::new(BlockingPresetHost::default());
        let engine = test_engine(tmp.path().to_path_buf(), host.clone());
        let observer = Arc::new(RecordingObserver::default());
        let run_observer = Arc::clone(&observer);
        let running = tokio::spawn(async move {
            engine
                .execute_code_with_observer(
                    &request("return await tools.diagnostics({ runner: 'cargo' });"),
                    None,
                    CancellationToken::new(),
                    Some(run_observer),
                )
                .await
        });

        host.entered.notified().await;
        let during = observer.events();
        let started = during
            .iter()
            .find(|event| event.tool_name == "diagnostics")
            .expect("diagnostics emits an Execute card");
        assert_eq!(
            started.kind,
            crate::action_observer::SandboxActionKind::Execute
        );
        assert_eq!(started.title, "Diagnostics (cargo)");
        assert_eq!(
            started.phase,
            crate::action_observer::SandboxActionPhase::Started
        );

        host.release.notify_waiters();
        let _ = running.await.expect("spawned run joins");
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_preset_card_starts_before_the_host_call_returns() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let host = Arc::new(BlockingPresetHost::default());
        let engine = test_engine(tmp.path().to_path_buf(), host.clone());
        let observer = Arc::new(RecordingObserver::default());
        let run_observer = Arc::clone(&observer);
        let running = tokio::spawn(async move {
            engine
                .execute_code_with_observer(
                    &request("return await tools.runPreset({ preset: 'cargo test' });"),
                    None,
                    CancellationToken::new(),
                    Some(run_observer),
                )
                .await
        });

        host.entered.notified().await;
        let during = observer.events();
        let started = during
            .iter()
            .find(|event| {
                event.tool_name == "runPreset" && event.phase == SandboxActionPhase::Started
            })
            .unwrap_or_else(|| panic!("the card must open before the host finishes: {during:?}"));
        assert_eq!(started.command.as_deref(), Some("cargo test"));
        assert!(
            !during
                .iter()
                .any(|event| event.phase == SandboxActionPhase::Finished),
            "the call is still running: {during:?}"
        );

        host.release.notify_one();
        running.await.expect("join").expect("run");
        let after = observer.events();
        let finished = after
            .iter()
            .find(|event| {
                event.tool_name == "runPreset" && event.phase == SandboxActionPhase::Finished
            })
            .expect("the card settles");
        assert_eq!(finished.action_id, started.action_id);
        assert!(finished.success);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_policy_denied_preset_emits_exactly_one_event_pair() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let host = Arc::new(BlockingPresetHost::default());
        let engine = test_engine(tmp.path().to_path_buf(), host);
        let observer = Arc::new(RecordingObserver::default());
        let run_observer: Arc<dyn crate::action_observer::SandboxActionObserver> = observer.clone();
        engine
            .execute_code_with_observer(
                &request("return await tools.runPreset({ preset: '__list__' });"),
                None,
                CancellationToken::new(),
                Some(run_observer),
            )
            .await
            .expect_err("a preset outside the allowlist is denied");

        let events = observer.events();
        let preset: Vec<_> = events
            .iter()
            .filter(|event| event.tool_name == "runPreset")
            .collect();
        assert_eq!(preset.len(), 2, "{preset:?}");
        assert_eq!(preset[0].action_id, preset[1].action_id);
        assert_eq!(preset[0].phase, SandboxActionPhase::Started);
        assert_eq!(preset[1].phase, SandboxActionPhase::Finished);
        assert!(!preset[1].success);
    }
}
