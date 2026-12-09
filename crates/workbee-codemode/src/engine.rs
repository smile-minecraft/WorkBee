//! High-level [`CodeModeEngine`] exposing the fixed 2-tool Code Mode interface
//! (`search_tools` and `execute_code`), pre-flight validation, sandbox execution,
//! 6 KB output spill handling, and telemetry accumulation.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use workbee_core::{
    CodeModeMetrics, PolicyEngine, SessionSpillGuard, SpillOutcome, SpillPreview,
    fixed_tool_schemas_json,
};

use crate::action_observer::SandboxActionObserver;
use crate::error::CodeModeError;
use crate::host::HostTools;
use crate::mcp::McpBridge;
use crate::metrics::CodeModeMetricsCollector;
use crate::preflight::run_preflight;
use crate::registry::{SearchToolsRequest, SearchToolsResponse, ToolRegistry};
use crate::sandbox::{SandboxConfig, SandboxRunParams, SandboxWorker, execute_in_sandbox};

/// Request payload for `execute_code`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteCodeRequest {
    pub code: String,
}

/// Output payload returned by a successful `execute_code` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecuteCodeOutput {
    /// Result fit within the 6 KiB threshold and is returned inline.
    Inline(String),
    /// Result exceeded 6 KiB, was written to the session spill directory, and only
    /// the 25-line preview, total byte count, and file path are returned inline.
    Spilled(SpillPreview),
}

/// Successful response from [`CodeModeEngine::execute_code`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecuteCodeResponse {
    /// Inline string or spill preview.
    pub output: ExecuteCodeOutput,
    /// Number of host calls performed during this execution.
    pub host_calls: u32,
}

/// Complete Code Mode execution facade for a single WorkBee session.
///
/// Exposes strictly the fixed 2-tool surface (`search_tools` and `execute_code`).
#[derive(Debug)]
pub struct CodeModeEngine {
    policy: Arc<PolicyEngine>,
    host_tools: Arc<dyn HostTools>,
    mcp_bridge: Arc<McpBridge>,
    registry: ToolRegistry,
    config: SandboxConfig,
    metrics: Arc<CodeModeMetricsCollector>,
    /// Long-lived sandbox worker (one thread + one Tokio runtime per engine,
    /// i.e. per session), created lazily on the first `execute_code`.
    sandbox_worker: SandboxWorker,
}

impl CodeModeEngine {
    /// Creates a new [`CodeModeEngine`] with default spec hard limits
    /// (16 MiB RAM, 16 KiB script cap, 12 host calls, 10 s timeout).
    pub fn new(
        policy: Arc<PolicyEngine>,
        host_tools: Arc<dyn HostTools>,
        mcp_bridge: Arc<McpBridge>,
    ) -> Self {
        Self::with_config(policy, host_tools, mcp_bridge, SandboxConfig::default())
    }

    /// Creates a new [`CodeModeEngine`] with explicit [`SandboxConfig`].
    pub fn with_config(
        policy: Arc<PolicyEngine>,
        host_tools: Arc<dyn HostTools>,
        mcp_bridge: Arc<McpBridge>,
        config: SandboxConfig,
    ) -> Self {
        let mcp_entries = mcp_bridge.tool_entries(&policy);
        let registry = ToolRegistry::build(&policy, mcp_entries);
        Self {
            policy,
            host_tools,
            mcp_bridge,
            registry,
            config,
            metrics: Arc::new(CodeModeMetricsCollector::new()),
            sandbox_worker: SandboxWorker::new(),
        }
    }

    /// Returns the deterministic JSON schema for the fixed 2-tool surface
    /// (`search_tools` and `execute_code`), matching `workbee_core::fixed_tool_schemas_json`.
    pub fn fixed_tool_schemas_json() -> String {
        fixed_tool_schemas_json()
    }

    /// Returns the active [`ToolRegistry`].
    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    /// Returns the active [`SandboxConfig`].
    pub fn config(&self) -> &SandboxConfig {
        &self.config
    }

    /// Returns a snapshot of `RunTelemetry.codeMode` counters accumulated so far.
    pub fn metrics(&self) -> CodeModeMetrics {
        self.metrics.snapshot()
    }

    /// Returns the shared metrics collector so callers can inspect or merge counters directly.
    pub fn metrics_collector(&self) -> Arc<CodeModeMetricsCollector> {
        Arc::clone(&self.metrics)
    }

    /// Executes the `search_tools` meta-tool against the profile-filtered tool index.
    pub fn search_tools(&self, req: &SearchToolsRequest) -> SearchToolsResponse {
        self.metrics.record_search_call();
        self.registry
            .search_with_limit(req, self.config.max_search_results)
    }

    /// Executes the `execute_code` meta-tool:
    /// 1. Runs zero-side-effect pre-flight validation (failures return
    ///    `CodeModeError::PreflightRejected` with `consumes_step() == false` and increment
    ///    `preflightRejects` without incrementing `execCalls`).
    /// 2. Runs the snippet inside a fresh, ephemeral QuickJS-NG `AsyncContext`.
    /// 3. Spills outputs exceeding 6 KiB via `spill_guard` (when provided) and increments
    ///    `outputSpillCount`.
    pub async fn execute_code(
        &self,
        req: &ExecuteCodeRequest,
        spill_guard: Option<&mut SessionSpillGuard>,
        cancel_token: CancellationToken,
    ) -> Result<ExecuteCodeResponse, CodeModeError> {
        self.execute_code_with_observer(req, spill_guard, cancel_token, None)
            .await
    }

    /// Same as [`Self::execute_code`], with a side-channel observer for host actions.
    ///
    /// The observer only receives events over IPC; its presence never changes the script result,
    /// the tool surface, or the model-facing payload.
    pub async fn execute_code_with_observer(
        &self,
        req: &ExecuteCodeRequest,
        spill_guard: Option<&mut SessionSpillGuard>,
        cancel_token: CancellationToken,
        observer: Option<Arc<dyn SandboxActionObserver>>,
    ) -> Result<ExecuteCodeResponse, CodeModeError> {
        if let Err(rejection) =
            run_preflight(&req.code, &self.registry, self.config.max_script_bytes)
        {
            self.metrics.record_preflight_reject();
            return Err(CodeModeError::PreflightRejected(rejection));
        }

        self.metrics.record_exec_call();

        let run = execute_in_sandbox(
            SandboxRunParams {
                code: req.code.clone(),
                config: self.config.clone(),
                policy: Arc::clone(&self.policy),
                registry: self.registry.clone(),
                host_tools: Arc::clone(&self.host_tools),
                mcp_bridge: Arc::clone(&self.mcp_bridge),
                metrics: Arc::clone(&self.metrics),
                external_cancel: cancel_token,
                observer,
            },
            &self.sandbox_worker,
        )
        .await?;

        let output = match spill_guard {
            Some(guard) => match guard.spill_if_needed("execute_code", &run.output_text)? {
                SpillOutcome::Inline(text) => ExecuteCodeOutput::Inline(text),
                SpillOutcome::Spilled(preview) => {
                    self.metrics.record_output_spill();
                    ExecuteCodeOutput::Spilled(preview)
                }
            },
            None => ExecuteCodeOutput::Inline(run.output_text),
        };

        Ok(ExecuteCodeResponse {
            output,
            host_calls: run.host_calls,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use workbee_core::{PolicyConfig, PolicyProfile, PresetsConfig};

    use super::*;
    use crate::host::{
        ApplyPatchRequest, DiagnosticsRequest, EditFileRequest, HostFuture, ListFilesRequest,
        PublishPrRequest, ReadFileRequest, ReadSkillRequest, ReadSpillRequest, RunPresetRequest,
        SearchTextRequest,
    };

    /// Host whose `readFile` and `runPreset` each take `delay` before succeeding.
    #[derive(Debug)]
    struct SlowHost {
        delay: Duration,
    }

    impl SlowHost {
        fn after_delay(&self, value: Value) -> HostFuture<'_, Value> {
            Box::pin(async move {
                tokio::time::sleep(self.delay).await;
                Ok(value)
            })
        }
    }

    impl HostTools for SlowHost {
        fn read_file(&self, _req: ReadFileRequest) -> HostFuture<'_, Value> {
            self.after_delay(json!("file"))
        }
        fn search_text(&self, _req: SearchTextRequest) -> HostFuture<'_, Value> {
            self.after_delay(json!([]))
        }
        fn list_files(&self, _req: ListFilesRequest) -> HostFuture<'_, Value> {
            self.after_delay(json!([]))
        }
        fn read_skill(&self, _req: ReadSkillRequest) -> HostFuture<'_, Value> {
            self.after_delay(json!(""))
        }
        fn read_spill(&self, _req: ReadSpillRequest) -> HostFuture<'_, Value> {
            self.after_delay(json!({}))
        }
        fn apply_patch(&self, _req: ApplyPatchRequest) -> HostFuture<'_, Value> {
            self.after_delay(json!({}))
        }
        fn edit_file(&self, _req: EditFileRequest) -> HostFuture<'_, Value> {
            self.after_delay(json!({}))
        }
        fn run_preset(&self, req: RunPresetRequest) -> HostFuture<'_, Value> {
            self.after_delay(json!({ "preset": req.preset, "exitCode": 0 }))
        }
        fn publish_pr(&self, _req: PublishPrRequest) -> HostFuture<'_, Value> {
            self.after_delay(json!({}))
        }
        fn diagnostics(&self, req: DiagnosticsRequest) -> HostFuture<'_, Value> {
            self.after_delay(json!({ "runner": req.runner.as_deref().unwrap_or("cargo") }))
        }
    }

    fn engine(root: PathBuf, delay: Duration, timeout: Duration) -> CodeModeEngine {
        let policy = PolicyEngine::new(PolicyConfig {
            profile: PolicyProfile::Editor,
            worktree_root: root,
            scope_paths: vec!["src/**".to_string()],
            session_temp_dir: None,
            allow_in_place: true,
            network_access: workbee_core::NetworkAccess::Deny,
            presets: PresetsConfig {
                editor: vec!["cargo test".to_string(), "cargo check".to_string()],
                verifier: vec!["verifier-only".to_string()],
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
            Arc::new(SlowHost { delay }),
            Arc::new(McpBridge::empty()),
            SandboxConfig {
                timeout,
                ..SandboxConfig::default()
            },
        )
    }

    async fn run(
        engine: &CodeModeEngine,
        code: &str,
    ) -> Result<ExecuteCodeResponse, CodeModeError> {
        engine
            .execute_code(
                &ExecuteCodeRequest {
                    code: code.to_string(),
                },
                None,
                CancellationToken::new(),
            )
            .await
    }

    fn inline(response: &ExecuteCodeResponse) -> &str {
        match &response.output {
            ExecuteCodeOutput::Inline(text) => text,
            ExecuteCodeOutput::Spilled(preview) => &preview.preview,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn diagnostics_may_outlast_the_script_timeout() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let engine = engine(
            tmp.path().to_path_buf(),
            Duration::from_millis(1_500),
            Duration::from_secs(1),
        );
        let response = run(
            &engine,
            "const d = await tools.diagnostics({ runner: 'cargo' });\n\
             return d.runner;",
        )
        .await
        .expect("time spent inside diagnostics must not count against the script timeout");
        assert!(inline(&response).contains("cargo"), "{}", inline(&response));
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_preset_may_outlast_the_script_timeout() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let engine = engine(
            tmp.path().to_path_buf(),
            Duration::from_millis(1_500),
            Duration::from_secs(1),
        );
        let response = run(
            &engine,
            "const a = await tools.runPreset({ preset: 'cargo test' });\n\
             const b = await tools.runPreset({ preset: 'cargo check' });\n\
             return [a.preset, b.preset].join(',');",
        )
        .await
        .expect("time spent inside runPreset must not count against the script timeout");
        assert!(inline(&response).contains("cargo test,cargo check"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn other_host_calls_and_plain_js_still_time_out() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let engine = engine(
            tmp.path().to_path_buf(),
            Duration::from_millis(1_500),
            Duration::from_secs(1),
        );
        let slow_read = run(
            &engine,
            "return await tools.readFile({ path: 'src/lib.rs' });",
        )
        .await;
        assert!(
            matches!(slow_read, Err(CodeModeError::Timeout { .. })),
            "{slow_read:?}"
        );

        let started = Instant::now();
        let spin = run(
            &engine,
            "await tools.runPreset({ preset: 'cargo test' }); while (true) {}",
        )
        .await;
        assert!(
            matches!(spin, Err(CodeModeError::Timeout { .. })),
            "{spin:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the JS budget resumes after the preset returns: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unawaited_preset_does_not_shield_spinning_js() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let engine = engine(
            tmp.path().to_path_buf(),
            Duration::from_secs(60),
            Duration::from_secs(1),
        );
        let started = Instant::now();
        let spin = run(
            &engine,
            "tools.runPreset({ preset: 'cargo test' }); while (true) {}",
        )
        .await;
        assert!(
            matches!(spin, Err(CodeModeError::Timeout { .. })),
            "{spin:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "JS that keeps running while a preset is pending stays on the script budget: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn denied_preset_is_recoverable_and_lists_the_allowlist() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let engine = engine(
            tmp.path().to_path_buf(),
            Duration::ZERO,
            Duration::from_secs(5),
        );
        let err = run(
            &engine,
            "return await tools.runPreset({ preset: '__list__' });",
        )
        .await
        .expect_err("a preset outside the allowlist is denied");
        let message = err.to_string();
        assert!(
            message.contains("allowed presets: \"cargo check\", \"cargo test\""),
            "{message}"
        );
        assert!(!message.contains("verifier-only"), "{message}");
        assert!(
            !matches!(err, CodeModeError::PolicyDenied { .. }),
            "a preset denial must not be classified as a hard policy denial: {err:?}"
        );

        let write = run(
            &engine,
            "return await tools.applyPatch({ path: '.git/config', patch: '+x' });",
        )
        .await;
        assert!(
            matches!(write, Err(CodeModeError::PolicyDenied { .. })),
            "{write:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sandbox_worker_thread_is_reused_across_calls_and_exits_on_drop() {
        use std::sync::atomic::Ordering;

        let tmp = tempfile::tempdir().expect("tempdir");
        let engine = engine(
            tmp.path().to_path_buf(),
            Duration::ZERO,
            Duration::from_secs(5),
        );

        // No worker thread exists until the first execute_code.
        assert_eq!(engine.sandbox_worker.spawned.load(Ordering::SeqCst), 0);
        assert!(!engine.sandbox_worker.alive.load(Ordering::SeqCst));

        for _ in 0..25 {
            run(&engine, "return 1 + 1;").await.expect("run");
        }
        // The same OS thread + Tokio runtime served every call.
        assert_eq!(
            engine.sandbox_worker.spawned.load(Ordering::SeqCst),
            1,
            "execute_code must reuse one long-lived worker thread"
        );
        assert!(engine.sandbox_worker.alive.load(Ordering::SeqCst));

        let alive = Arc::clone(&engine.sandbox_worker.alive);
        drop(engine);
        assert!(
            !alive.load(Ordering::SeqCst),
            "worker thread must exit when the engine is dropped"
        );
    }

    #[test]
    fn search_tools_shows_the_profile_preset_allowlist() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let engine = engine(
            tmp.path().to_path_buf(),
            Duration::ZERO,
            Duration::from_secs(5),
        );
        let response = engine.search_tools(&SearchToolsRequest {
            query: "runPreset".to_string(),
            namespace: None,
        });
        let hit = response
            .tools
            .iter()
            .find(|hit| hit.name == "tools.runPreset")
            .expect("runPreset is listed");
        assert!(
            hit.signature
                .contains("preset: \"cargo check\" | \"cargo test\""),
            "{}",
            hit.signature
        );
        assert!(
            !hit.signature.contains("verifier-only"),
            "{}",
            hit.signature
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn console_shim_collects_logs_without_changing_plain_output() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let engine = engine(
            tmp.path().to_path_buf(),
            Duration::ZERO,
            Duration::from_secs(5),
        );

        // No console output: byte-for-byte the previous rendering.
        let plain = run(&engine, "return { ok: true, n: 2 };")
            .await
            .expect("plain return");
        assert_eq!(inline(&plain), "{\"ok\":true,\"n\":2}");
        let nothing = run(&engine, "return undefined;")
            .await
            .expect("undefined return");
        assert_eq!(inline(&nothing), "null");

        // Logs only (the script returned undefined) become the answer.
        let logs = run(
            &engine,
            "console.log('hello', 42); console.warn('careful');",
        )
        .await
        .expect("logs only");
        assert_eq!(inline(&logs), "hello 42\n[warn] careful");

        // A real return value keeps the logs after the marker.
        let both = run(&engine, "console.info('note'); return 'done';")
            .await
            .expect("value and logs");
        assert_eq!(inline(&both), "done\n[console logs]\n[info] note");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn console_logs_go_through_the_spill_guard() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let engine = engine(
            tmp.path().to_path_buf(),
            Duration::ZERO,
            Duration::from_secs(5),
        );
        let mut guard = SessionSpillGuard::with_limits(tmp.path().join("spills"), 256, 5);
        let response = engine
            .execute_code(
                &ExecuteCodeRequest {
                    code: "for (let i = 0; i < 200; i++) console.log('log line', i);".to_string(),
                },
                Some(&mut guard),
                CancellationToken::new(),
            )
            .await
            .expect("overflowing logs run");
        match response.output {
            ExecuteCodeOutput::Spilled(preview) => {
                assert!(preview.total_bytes > 256, "{preview:?}");
                assert!(preview.preview.contains("log line"), "{preview:?}");
            }
            other => panic!("expected a spill, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocked_runtime_globals_point_at_the_builtin_tools() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let engine = engine(
            tmp.path().to_path_buf(),
            Duration::ZERO,
            Duration::from_secs(5),
        );
        for (code, expected) in [
            ("return process.env.HOME;", "tools.runPreset"),
            ("return require('fs');", "tools.readFile"),
            ("return fs.readFileSync('x');", "tools.readFile"),
            ("return Deno.cwd();", "tools.runPreset"),
            ("return Bun.version;", "tools.runPreset"),
        ] {
            let err = run(&engine, code).await.expect_err(code);
            assert!(err.to_string().contains(expected), "{code}: {err}");
            assert!(!err.to_string().contains("is not defined"), "{code}: {err}");
        }
    }
}
