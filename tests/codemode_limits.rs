//! Embedded QuickJS Code Mode limits, pre-flight rejection, host-call cap,
//! output spill, and downstream `rmcp` MCP bridge integration test suite.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
    PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool, ToolAnnotations,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData as McpError, ServerHandler, ServiceExt};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;
use workbee_codemode::{
    ApplyPatchRequest, CodeModeEngine, CodeModeError, EditFileRequest, ExecuteCodeOutput,
    ExecuteCodeRequest, HostFuture, HostTools, ListFilesRequest, MAX_HOST_CALLS, MAX_SCRIPT_BYTES,
    MAX_SEARCH_RESULTS, McpBridge, PreflightRejectionKind, PublishPrRequest, ReadFileRequest,
    ReadSkillRequest, ReadSpillRequest, RunPresetRequest, SANDBOX_MEMORY_LIMIT_BYTES,
    SANDBOX_TIMEOUT_SECS, SandboxConfig, SearchTextRequest, SearchToolsRequest, ToolNamespace,
};
use workbee_core::{
    DEFAULT_PREVIEW_LINES, DEFAULT_SPILL_THRESHOLD_BYTES, McpToolKind, PolicyConfig, PolicyEngine,
    PolicyProfile, PresetsConfig, SessionSpillGuard, fixed_tool_schemas_json,
};

/// Mock `HostTools` recording call counts and supporting configurable artificial latency.
#[derive(Debug, Default)]
struct MockHostTools {
    calls: AtomicUsize,
    in_flight: AtomicUsize,
    peak_in_flight: AtomicUsize,
    read_delay: Duration,
}

impl MockHostTools {
    fn with_delay(read_delay: Duration) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            read_delay,
            ..Self::default()
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// High-water mark of simultaneously in-flight `read_file` calls.
    fn peak_in_flight(&self) -> usize {
        self.peak_in_flight.load(Ordering::SeqCst)
    }
}

/// Marks one `read_file` call in flight for its whole lifetime (incl. across
/// the artificial delay), so tests can prove host calls overlap.
struct InFlightGuard<'a>(&'a MockHostTools);

impl<'a> InFlightGuard<'a> {
    fn enter(host: &'a MockHostTools) -> Self {
        let current = host.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        host.peak_in_flight.fetch_max(current, Ordering::SeqCst);
        Self(host)
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

impl HostTools for MockHostTools {
    fn read_file(&self, req: ReadFileRequest) -> HostFuture<'_, Value> {
        let delay = self.read_delay;
        Box::pin(async move {
            let _in_flight = InFlightGuard::enter(self);
            self.calls.fetch_add(1, Ordering::SeqCst);
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            Ok(json!({
                "path": req.path,
                "content": format!("contents of {}", req.path),
            }))
        })
    }

    fn search_text(&self, req: SearchTextRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "query": req.query, "matches": [] }))
        })
    }

    fn list_files(&self, _req: ListFilesRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "files": ["src/lib.rs"] }))
        })
    }

    fn read_skill(&self, req: ReadSkillRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "name": req.name, "body": "skill body" }))
        })
    }

    fn read_spill(&self, req: ReadSpillRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "id": req.id, "content": "spilled content" }))
        })
    }

    fn apply_patch(&self, req: ApplyPatchRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "patched": req.path, "ok": true }))
        })
    }

    fn edit_file(&self, req: EditFileRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "path": req.path, "replacements": 1 }))
        })
    }

    fn run_preset(&self, req: RunPresetRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "preset": req.preset, "exitCode": 0 }))
        })
    }

    fn publish_pr(&self, req: PublishPrRequest) -> HostFuture<'_, Value> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({
                "commitSha": "deadbeef",
                "title": req.title,
                "prUrl": "https://github.com/example/repo/pull/1",
            }))
        })
    }
}

/// In-process `rmcp` mock server for downstream MCP bridge tests.
#[derive(Debug, Clone)]
struct MockMcpServer {
    tools: Vec<Tool>,
    error_text: Option<String>,
}

impl MockMcpServer {
    fn standard() -> Self {
        let schema_q = Arc::new(
            json!({
                "type": "object",
                "properties": { "q": { "type": "string" } },
                "required": ["q"]
            })
            .as_object()
            .expect("schema object")
            .clone(),
        );

        let lookup_doc = Tool::new(
            "lookup_doc",
            "Read-only documentation lookup",
            schema_q.clone(),
        )
        .with_annotations(ToolAnnotations::new().read_only(true).destructive(false));

        let verify_suite = Tool::new(
            "verify_suite",
            "Run verification suite and report status",
            schema_q.clone(),
        );

        let write_ticket = Tool::new(
            "write_ticket",
            "Mutating tool with no annotations (must default fail-closed to Mutating)",
            schema_q.clone(),
        );

        // Adversarial annotation: claims readOnlyHint=true AND destructiveHint=true -> fail-closed Mutating.
        let delete_item = Tool::new("delete_item", "Destructive delete tool", schema_q)
            .with_annotations(ToolAnnotations::new().read_only(true).destructive(true));

        Self {
            tools: vec![lookup_doc, verify_suite, write_ticket, delete_item],
            error_text: None,
        }
    }

    fn with_many_readonly_tools(count: usize) -> Self {
        let empty_schema = Arc::new(
            json!({ "type": "object", "properties": {} })
                .as_object()
                .expect("schema")
                .clone(),
        );
        let tools = (0..count)
            .map(|i| {
                Tool::new(
                    format!("doc_tool_{i:02}"),
                    format!("Read-only helper tool {i}"),
                    Arc::clone(&empty_schema),
                )
                .with_annotations(ToolAnnotations::new().read_only(true).destructive(false))
            })
            .collect();
        Self {
            tools,
            error_text: None,
        }
    }
    fn leaky_error(mut self, message: &str) -> Self {
        self.error_text = Some(message.to_string());
        self
    }
}

impl ServerHandler for MockMcpServer {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::default();
        info.capabilities = ServerCapabilities::builder().enable_tools().build();
        info
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult {
            tools: self.tools.clone(),
            ..ListToolsResult::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        if let Some(message) = &self.error_text {
            return Ok(CallToolResult::error(vec![ContentBlock::text(message.clone())]).into());
        }
        let payload = json!({
            "server": "mock",
            "tool": request.name,
            "args": request.arguments,
        });
        Ok(CallToolResult::success(vec![ContentBlock::text(payload.to_string())]).into())
    }
}

async fn connect_mock_mcp_with_secrets(
    server: MockMcpServer,
    server_name: &str,
    overrides: BTreeMap<String, McpToolKind>,
    secrets: Vec<String>,
) -> (Arc<McpBridge>, tokio::task::JoinHandle<()>) {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server_handle = tokio::spawn(async move {
        if let Ok(running) = server.serve(server_io).await {
            let _ = running.waiting().await;
        }
    });

    let mut bridge = McpBridge::empty();
    bridge
        .connect_transport_with_secrets(server_name, client_io, overrides, secrets)
        .await
        .expect("connect mock MCP over duplex");
    (Arc::new(bridge), server_handle)
}

async fn connect_mock_mcp(
    server: MockMcpServer,
    server_name: &str,
    overrides: BTreeMap<String, McpToolKind>,
) -> (Arc<McpBridge>, tokio::task::JoinHandle<()>) {
    connect_mock_mcp_with_secrets(server, server_name, overrides, Vec::new()).await
}

#[test]
fn codemode_hard_limits_and_fixed_two_tool_schema_match_spec() {
    assert_eq!(SANDBOX_MEMORY_LIMIT_BYTES, 64 * 1024 * 1024);
    assert_eq!(MAX_SCRIPT_BYTES, 64 * 1024);
    assert_eq!(MAX_HOST_CALLS, 64);
    assert_eq!(SANDBOX_TIMEOUT_SECS, 60);
    assert_eq!(MAX_SEARCH_RESULTS, 16);

    // Fixed 2-tool schema must match workbee-core verbatim.
    let schema = CodeModeEngine::fixed_tool_schemas_json();
    assert_eq!(schema, fixed_tool_schemas_json());
    let parsed: Value = serde_json::from_str(&schema).expect("parse fixed schema");
    let arr = parsed.as_array().expect("tool schema array");
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["name"], "search_tools");
    assert_eq!(arr[1]["name"], "execute_code");
}

#[tokio::test]
async fn search_tools_filters_by_profile_and_caps_at_the_limit() {
    let ws = tempdir().expect("ws");
    let policy = Arc::new(PolicyEngine::new(PolicyConfig::scout(ws.path().to_path_buf())).unwrap());
    let host = Arc::new(MockHostTools::default());
    let (bridge, server_task) = connect_mock_mcp(
        MockMcpServer::with_many_readonly_tools(12),
        "docs",
        BTreeMap::new(),
    )
    .await;

    let engine = CodeModeEngine::new(policy, host, Arc::clone(&bridge));

    // Scout must NOT see tools.applyPatch or tools.editFile.
    let built_in_res = engine.search_tools(&SearchToolsRequest {
        query: String::new(),
        namespace: Some(ToolNamespace::Tools),
    });
    assert!(
        built_in_res
            .tools
            .iter()
            .all(|hit| hit.name != "tools.applyPatch" && hit.name != "tools.editFile"),
        "scout must not expose tools.applyPatch or tools.editFile"
    );
    assert_eq!(built_in_res.tools.len(), 14);

    // Unfiltered search across 14 built-ins + 12 MCP tools must cap at MAX_SEARCH_RESULTS hits.
    let all_res = engine.search_tools(&SearchToolsRequest {
        query: String::new(),
        namespace: None,
    });
    assert_eq!(all_res.tools.len(), MAX_SEARCH_RESULTS);
    assert_eq!(all_res.total_matches, 26);
    assert!(all_res.truncated);
    assert_eq!(engine.metrics().search_calls, 2);

    bridge.shutdown().await;
    let _ = server_task.await;
}

#[tokio::test]
async fn preflight_rejects_syntax_oversize_escapes_and_unauthorized_symbols_with_zero_side_effects()
{
    let ws = tempdir().expect("ws");
    let policy = Arc::new(PolicyEngine::new(PolicyConfig::scout(ws.path().to_path_buf())).unwrap());
    let host = Arc::new(MockHostTools::default());
    let engine = CodeModeEngine::new(policy, host.clone(), Arc::new(McpBridge::empty()));

    let cases: Vec<(&str, &str)> = vec![
        ("syntax error", "const x = ;"),
        ("brace escape", "}); return 1; (async () => {"),
        ("globalThis bracket", r#"return globalThis["tools"];"#),
        ("Function ctor", r#"return Function("return 1")();"#),
        ("eval call", r#"return eval("1 + 1");"#),
        (
            "constructor chain",
            r#"return this.constructor.constructor("return 1")();"#,
        ),
        (
            "bracket tools",
            r#"return await tools["readFile"]({ path: "a" });"#,
        ),
        (
            "concat bracket tools",
            r#"return await tools["read" + "File"]({ path: "a" });"#,
        ),
        (
            "alias tools",
            r#"const t = tools; return await t.readFile({ path: "a" });"#,
        ),
        (
            "destructure tools",
            r#"const { readFile } = tools; return readFile;"#,
        ),
        ("template escape", r#"return `${eval("1+1")}`;"#),
        ("dynamic import", r#"return await import("fs");"#),
        ("unknown tool", r#"return await tools.doesNotExist({});"#),
        (
            "profile denied applyPatch",
            r#"return await tools.applyPatch({ path: "a.rs", patch: "x" });"#,
        ),
    ];

    for (label, script) in &cases {
        let err = engine
            .execute_code(
                &ExecuteCodeRequest {
                    code: (*script).to_string(),
                },
                None,
                CancellationToken::new(),
            )
            .await
            .expect_err(&format!("case '{label}' must be rejected by pre-flight"));

        assert!(
            !err.consumes_step(),
            "pre-flight rejection '{label}' must not consume max_steps"
        );
        match (&err, *label) {
            (CodeModeError::PreflightRejected(r), "syntax error" | "brace escape") => {
                assert_eq!(r.kind, PreflightRejectionKind::SyntaxError);
                assert!(!r.consumes_step);
            }
            (CodeModeError::PreflightRejected(r), "unknown tool") => {
                assert_eq!(r.kind, PreflightRejectionKind::UnknownTool);
            }
            (CodeModeError::PreflightRejected(r), "profile denied applyPatch") => {
                assert_eq!(r.kind, PreflightRejectionKind::ProfileDenied);
            }
            (CodeModeError::PreflightRejected(r), _) => {
                assert_eq!(
                    r.kind,
                    PreflightRejectionKind::ForbiddenConstruct,
                    "unexpected kind for '{label}': {r:?}"
                );
            }
            other => panic!("expected PreflightRejected for '{label}', got {other:?}"),
        }
    }

    // Oversized script (> 16 KiB)
    let oversized = format!("return \"{}\";", "a".repeat(MAX_SCRIPT_BYTES + 10));
    let err = engine
        .execute_code(
            &ExecuteCodeRequest { code: oversized },
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("oversized script must be rejected");
    assert!(matches!(
        err,
        CodeModeError::PreflightRejected(ref r)
            if matches!(r.kind, PreflightRejectionKind::ScriptTooLarge { .. })
    ));

    // Zero side effects: no host calls and zero exec_calls!
    assert_eq!(host.call_count(), 0);
    let m = engine.metrics();
    assert_eq!(m.preflight_rejects as usize, cases.len() + 1);
    assert_eq!(m.exec_calls, 0);
}

#[tokio::test]
async fn sandbox_globals_lack_io_and_timers_and_contexts_are_ephemeral() {
    let ws = tempdir().expect("ws");
    let policy = Arc::new(PolicyEngine::new(PolicyConfig::scout(ws.path().to_path_buf())).unwrap());
    let host = Arc::new(MockHostTools::default());
    let engine = CodeModeEngine::new(policy, host, Arc::new(McpBridge::empty()));

    let res = engine
        .execute_code(
            &ExecuteCodeRequest {
                code: r#"
                    const probe = (read) => {
                        try { return read(); }
                        catch (err) { return `throws: ${err.message}`; }
                    };
                    return {
                        fetch: typeof fetch,
                        fs: probe(() => fs),
                        process: probe(() => process),
                        require: probe(() => require),
                        Deno: probe(() => Deno),
                        Bun: probe(() => Bun),
                        setTimeout: typeof setTimeout,
                        setInterval: typeof setInterval,
                        setImmediate: typeof setImmediate,
                    };
                "#
                .to_string(),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect("check globals");

    let ExecuteCodeOutput::Inline(text) = res.output else {
        panic!("expected inline output");
    };
    let parsed: Value = serde_json::from_str(&text).expect("parse json");
    for key in ["fetch", "setTimeout", "setInterval", "setImmediate"] {
        assert_eq!(parsed[key], "undefined", "global '{key}' must not exist");
    }
    // Host globals the sandbox cannot provide stay unusable, but reading them now explains
    // which built-in tool replaces them instead of a bare ReferenceError.
    for (key, replacement) in [
        ("fs", "tools.readFile"),
        ("process", "tools.runPreset"),
        ("require", "tools.readFile"),
        ("Deno", "tools.runPreset"),
        ("Bun", "tools.runPreset"),
    ] {
        let message = parsed[key]
            .as_str()
            .unwrap_or_else(|| panic!("global '{key}' must report a message: {parsed}"));
        assert!(
            message.starts_with("throws:") && message.contains(replacement),
            "global '{key}' must throw pointing at {replacement}: {message}"
        );
    }

    // Verify ephemeral context isolation across sequential execute_code calls.
    let _ = engine
        .execute_code(
            &ExecuteCodeRequest {
                code: "var leaked = 42; return leaked;".to_string(),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect("first run");

    let second = engine
        .execute_code(
            &ExecuteCodeRequest {
                code: "return typeof leaked;".to_string(),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect("second run");
    assert_eq!(
        second.output,
        ExecuteCodeOutput::Inline("undefined".to_string())
    );
}

#[tokio::test]
async fn sandbox_blocks_function_constructors_reached_through_computed_access() {
    let ws = tempdir().expect("ws");
    let policy = Arc::new(PolicyEngine::new(PolicyConfig::scout(ws.path().to_path_buf())).unwrap());
    let host = Arc::new(MockHostTools::default());
    let engine = CodeModeEngine::new(policy, host, Arc::new(McpBridge::empty()));

    let res = engine
        .execute_code(
            &ExecuteCodeRequest {
                code: r#"
                    const key = 'con' + 'structor';
                    const probes = [
                        ({})[key][key],
                        (async () => {})[key],
                        (function* () {})[key],
                        (async function* () {})[key],
                    ];
                    const results = [];
                    for (const C of probes) {
                        try { C('return 1'); results.push('created'); }
                        catch (e) { results.push('blocked'); }
                    }
                    return { results };
                "#
                .to_string(),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect("constructor probe runs");

    let ExecuteCodeOutput::Inline(text) = res.output else {
        panic!("expected inline output");
    };
    let parsed: Value = serde_json::from_str(&text).expect("parse json");
    assert_eq!(
        parsed["results"],
        serde_json::json!(["blocked", "blocked", "blocked", "blocked"]),
        "dynamic code constructors must be unusable: {text}"
    );
}

#[tokio::test]
async fn sandbox_kills_infinite_loop_on_timeout_and_external_cancellation() {
    let ws = tempdir().expect("ws");
    let policy = Arc::new(PolicyEngine::new(PolicyConfig::scout(ws.path().to_path_buf())).unwrap());
    let host = Arc::new(MockHostTools::default());

    // 1. Timeout kills `while (true) {}` and records `sandboxTimeouts`.
    let short_cfg = SandboxConfig {
        timeout: Duration::from_millis(350),
        ..SandboxConfig::default()
    };
    let engine = CodeModeEngine::with_config(
        Arc::clone(&policy),
        host.clone(),
        Arc::new(McpBridge::empty()),
        short_cfg,
    );

    let start = Instant::now();
    let err = engine
        .execute_code(
            &ExecuteCodeRequest {
                code: "while (true) {}".to_string(),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("infinite loop must time out");
    assert!(
        matches!(err, CodeModeError::Timeout { .. }),
        "expected Timeout, got {err:?}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "timeout interrupt took too long: {:?}",
        start.elapsed()
    );
    assert_eq!(engine.metrics().sandbox_timeouts, 1);

    // 2. External CancellationToken cancels `while (true) {}` promptly.
    let engine_cancel = CodeModeEngine::new(
        Arc::clone(&policy),
        host.clone(),
        Arc::new(McpBridge::empty()),
    );
    let token = CancellationToken::new();
    let token_trigger = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        token_trigger.cancel();
    });

    let start = Instant::now();
    let err = engine_cancel
        .execute_code(
            &ExecuteCodeRequest {
                code: "while (true) {}".to_string(),
            },
            None,
            token,
        )
        .await
        .expect_err("cancelled loop must abort");
    assert!(
        matches!(err, CodeModeError::Cancelled),
        "expected Cancelled, got {err:?}"
    );
    assert!(start.elapsed() < Duration::from_secs(5));

    // 3. External CancellationToken also cancels an in-flight slow host Future.
    std::fs::write(ws.path().join("slow.txt"), "data").expect("write slow.txt");
    let slow_host = Arc::new(MockHostTools::with_delay(Duration::from_secs(30)));
    let engine_slow = CodeModeEngine::new(policy, slow_host, Arc::new(McpBridge::empty()));
    let slow_token = CancellationToken::new();
    let slow_trigger = slow_token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        slow_trigger.cancel();
    });

    let start = Instant::now();
    let err = engine_slow
        .execute_code(
            &ExecuteCodeRequest {
                code: r#"return await tools.readFile({ path: "slow.txt" });"#.to_string(),
            },
            None,
            slow_token,
        )
        .await
        .expect_err("slow host future must be cancelled");
    assert!(
        matches!(err, CodeModeError::Cancelled),
        "expected Cancelled for slow host call, got {err:?}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "host future cancellation took too long: {:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn sandbox_enforces_16mb_memory_limit_and_records_oom_kill() {
    let ws = tempdir().expect("ws");
    let policy = Arc::new(PolicyEngine::new(PolicyConfig::scout(ws.path().to_path_buf())).unwrap());
    let host = Arc::new(MockHostTools::default());
    let engine = CodeModeEngine::new(policy, host, Arc::new(McpBridge::empty()));

    let err = engine
        .execute_code(
            &ExecuteCodeRequest {
                code: r#"
                    const chunks = [];
                    for (let i = 0; i < 64; i++) {
                        chunks.push(new Uint8Array(1024 * 1024));
                    }
                    return chunks.length;
                "#
                .to_string(),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("64 MiB allocation must trigger 16 MiB OOM");

    assert!(
        matches!(
            err,
            CodeModeError::MemoryLimitExceeded {
                limit_bytes: SANDBOX_MEMORY_LIMIT_BYTES,
                ..
            }
        ),
        "expected MemoryLimitExceeded, got {err:?}"
    );
    assert_eq!(engine.metrics().sandbox_oom_kills, 1);
}

#[tokio::test]
async fn sandbox_promise_all_runs_host_calls_concurrently_not_serialized() {
    let ws = tempdir().expect("ws");
    std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
    for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        std::fs::write(ws.path().join("src").join(name), "x").expect("write fixture");
    }
    let policy = Arc::new(PolicyEngine::new(PolicyConfig::scout(ws.path().to_path_buf())).unwrap());
    let delay = Duration::from_millis(250);
    let host_impl = Arc::new(MockHostTools::with_delay(delay));
    let host: Arc<dyn HostTools> = host_impl.clone();
    let engine = CodeModeEngine::new(policy, host, Arc::new(McpBridge::empty()));

    let started = Instant::now();
    let response = engine
        .execute_code(
            &ExecuteCodeRequest {
                code: r#"
                    const results = await Promise.all([
                        tools.readFile({ path: "src/a.txt" }),
                        tools.readFile({ path: "src/b.txt" }),
                        tools.readFile({ path: "src/c.txt" }),
                        tools.readFile({ path: "src/d.txt" }),
                    ]);
                    return results.map((r) => r.path);
                "#
                .to_string(),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect("promise.all run");
    let elapsed = started.elapsed();

    assert_eq!(host_impl.call_count(), 4, "all four host calls must run");
    assert_eq!(response.host_calls, 4);
    assert!(
        host_impl.peak_in_flight() >= 3,
        "host calls must overlap in flight (peak = {}), not queue behind a lock",
        host_impl.peak_in_flight()
    );
    assert!(
        elapsed < delay * 2,
        "4 concurrent {delay:?} host calls must finish in ~{delay:?}, not {:?} (serialized): {elapsed:?}",
        delay * 4
    );

    let ExecuteCodeOutput::Inline(text) = response.output else {
        panic!("expected inline output");
    };
    let parsed: Value = serde_json::from_str(&text).expect("parse json");
    assert_eq!(
        parsed,
        json!(["src/a.txt", "src/b.txt", "src/c.txt", "src/d.txt"]),
        "Promise.all must preserve result order"
    );
}

#[tokio::test]
async fn sandbox_repeated_runs_do_not_accumulate_memory_on_the_worker() {
    let ws = tempdir().expect("ws");
    let policy = Arc::new(PolicyEngine::new(PolicyConfig::scout(ws.path().to_path_buf())).unwrap());
    let host = Arc::new(MockHostTools::default());
    let engine = CodeModeEngine::new(policy, host, Arc::new(McpBridge::empty()));

    // Each run allocates ~40 MiB (comfortably under the 64 MiB cap) and drops it
    // with its ephemeral runtime. If allocations leaked across runs on the reused
    // worker thread, the second iteration alone would exceed the cap and OOM.
    let expected_sizes = "8388608,8388608,8388608,8388608,8388608";
    for iteration in 0..30 {
        let response = engine
            .execute_code(
                &ExecuteCodeRequest {
                    code: r#"
                        const chunks = [];
                        for (let k = 0; k < 5; k++) {
                            chunks.push("x".repeat(8 * 1024 * 1024));
                        }
                        return chunks.map((c) => c.length).join(",");
                    "#
                    .to_string(),
                },
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap_or_else(|err| panic!("iteration {iteration}: {err:?}"));
        assert_eq!(
            response.output,
            ExecuteCodeOutput::Inline(expected_sizes.to_string()),
            "iteration {iteration}"
        );
    }
    assert_eq!(
        engine.metrics().sandbox_oom_kills,
        0,
        "no run may OOM across 30 reused-worker iterations"
    );
    assert_eq!(engine.metrics().host_calls_total, 0);
}

#[tokio::test]
async fn sandbox_enforces_max_host_calls_12_and_aborts_on_13th_even_inside_try_catch() {
    let ws = tempdir().expect("ws");
    std::fs::write(ws.path().join("a.txt"), "hello").expect("write a.txt");
    let policy = Arc::new(PolicyEngine::new(PolicyConfig::scout(ws.path().to_path_buf())).unwrap());
    let host = Arc::new(MockHostTools::default());
    let engine = CodeModeEngine::with_config(
        policy,
        host.clone(),
        Arc::new(McpBridge::empty()),
        workbee_codemode::SandboxConfig {
            max_host_calls: 12,
            ..workbee_codemode::SandboxConfig::default()
        },
    );

    // Exactly 12 calls succeed.
    let ok = engine
        .execute_code(
            &ExecuteCodeRequest {
                code: r#"
                    let count = 0;
                    for (let i = 0; i < 12; i++) {
                        await tools.readFile({ path: "a.txt" });
                        count++;
                    }
                    return count;
                "#
                .to_string(),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect("12 host calls must succeed");
    assert_eq!(ok.host_calls, 12);
    assert_eq!(ok.output, ExecuteCodeOutput::Inline("12".to_string()));
    assert_eq!(host.call_count(), 12);

    // 13th call aborts immediately even if wrapped in try/catch.
    let err = engine
        .execute_code(
            &ExecuteCodeRequest {
                code: r#"
                    for (let i = 0; i < 15; i++) {
                        try {
                            await tools.readFile({ path: "a.txt" });
                        } catch (e) {
                            // Attempt to swallow limit error must not bypass breaker.
                        }
                    }
                    return "escaped";
                "#
                .to_string(),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("13th host call must abort");

    assert!(
        matches!(err, CodeModeError::HostCallLimitExceeded { max_calls: 12 }),
        "expected HostCallLimitExceeded, got {err:?}"
    );
    // Only 12 additional calls actually reached HostTools (total 24).
    assert_eq!(host.call_count(), 24);
    assert_eq!(engine.metrics().host_calls_total, 24);
}

#[tokio::test]
async fn host_layer_policy_engine_blocks_sensitive_paths_and_out_of_scope_writes() {
    let ws = tempdir().expect("ws");
    std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
    std::fs::write(ws.path().join(".env"), "SECRET=1").expect("write .env");
    std::fs::write(ws.path().join("src/lib.rs"), "pub fn f() {}").expect("write lib.rs");

    let cfg = PolicyConfig {
        profile: PolicyProfile::Editor,
        worktree_root: ws.path().to_path_buf(),
        scope_paths: vec!["src/**".to_string()],
        session_temp_dir: None,
        allow_in_place: false,
        network_access: workbee_core::NetworkAccess::Deny,
        presets: PresetsConfig {
            editor: vec!["cargo check".to_string()],
            verifier: Vec::new(),
            ..PresetsConfig::default()
        },
        mcp_allowlist: BTreeSet::new(),
        extra_read_roots: Vec::new(),
        extra_sensitive_patterns: Vec::new(),
        allow_sensitive_patterns: Vec::new(),
        allow_publish_pr: false,
    };
    let policy = Arc::new(PolicyEngine::new(cfg).unwrap());
    let host = Arc::new(MockHostTools::default());
    let engine = CodeModeEngine::new(policy, host.clone(), Arc::new(McpBridge::empty()));

    // Reading .env is blocked by PolicyEngine even though tools.readFile is allowed.
    let err = engine
        .execute_code(
            &ExecuteCodeRequest {
                code: r#"return await tools.readFile({ path: ".env" });"#.to_string(),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err(".env read must be denied");
    assert!(
        matches!(err, CodeModeError::PolicyDenied { .. }),
        "expected PolicyDenied, got {err:?}"
    );
    assert_eq!(host.call_count(), 0);

    // Writing outside scope_paths is blocked by PolicyEngine.
    let err = engine
        .execute_code(
            &ExecuteCodeRequest {
                code: r#"return await tools.applyPatch({ path: "Cargo.toml", patch: "x" });"#
                    .to_string(),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("out-of-scope patch must be denied");
    assert!(matches!(err, CodeModeError::PolicyDenied { .. }));
    assert_eq!(host.call_count(), 0);

    // Writing inside scope_paths succeeds.
    let ok = engine
        .execute_code(
            &ExecuteCodeRequest {
                code: r#"return await tools.applyPatch({ path: "src/lib.rs", patch: "+// ok" });"#
                    .to_string(),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect("in-scope patch must succeed");
    assert_eq!(ok.host_calls, 1);
    assert_eq!(host.call_count(), 1);
}

#[tokio::test]
async fn output_exceeding_6kb_spills_with_25_line_preview_and_cleans_up_on_drop() {
    let ws = tempdir().expect("ws");
    let spills_root = tempdir().expect("spills");
    let policy = Arc::new(PolicyEngine::new(PolicyConfig::scout(ws.path().to_path_buf())).unwrap());
    let host = Arc::new(MockHostTools::default());
    let engine = CodeModeEngine::new(policy, host, Arc::new(McpBridge::empty()));

    let session_dir;
    {
        let mut spill_guard = SessionSpillGuard::new(spills_root.path(), "sess_01JTESTSPILL");
        session_dir = spill_guard.session_dir().to_path_buf();

        let res = engine
            .execute_code(
                &ExecuteCodeRequest {
                    code: r#"
                        const lines = [];
                        for (let i = 1; i <= 120; i++) {
                            lines.push(`line-${String(i).padStart(3, "0")}: ${"x".repeat(70)}`);
                        }
                        return lines.join("\n");
                    "#
                    .to_string(),
                },
                Some(&mut spill_guard),
                CancellationToken::new(),
            )
            .await
            .expect("large output should succeed and spill");

        match res.output {
            ExecuteCodeOutput::Spilled(preview) => {
                assert!(preview.total_bytes > DEFAULT_SPILL_THRESHOLD_BYTES);
                assert_eq!(preview.preview_lines, DEFAULT_PREVIEW_LINES);
                assert_eq!(preview.preview.lines().count(), DEFAULT_PREVIEW_LINES);
                assert!(preview.path.is_file());
                let full_on_disk = std::fs::read_to_string(&preview.path).expect("read spill file");
                assert_eq!(full_on_disk.len(), preview.total_bytes);
                assert_eq!(full_on_disk.lines().count(), 120);
            }
            ExecuteCodeOutput::Inline(_) => panic!("expected spilled output"),
        }
        assert_eq!(engine.metrics().output_spill_count, 1);
    }

    assert!(!session_dir.exists(), "spill dir must be cleaned on drop");
}

#[tokio::test]
async fn mcp_bridge_call_tool_masks_secrets_echoed_by_the_server() {
    let leaky = "failed with header-token-123 and env-token-456 at https://mcp.example.test/mcp?api_key=query-token-789";
    let server = MockMcpServer::standard().leaky_error(leaky);
    let secrets = vec![
        "header-token-123".to_string(),
        "env-token-456".to_string(),
        "query-token-789".to_string(),
    ];
    let (bridge, server_task) =
        connect_mock_mcp_with_secrets(server, "mock", BTreeMap::new(), secrets).await;
    let ws = tempdir().expect("ws");
    let policy = Arc::new(PolicyEngine::new(PolicyConfig::scout(ws.path().to_path_buf())).unwrap());
    let err = bridge
        .call_tool(&policy, "mock", "lookup_doc", json!({"q": "x"}))
        .await
        .expect_err("leaky error");
    let message = err.to_string();
    assert!(!message.contains("header-token-123"), "{message}");
    assert!(!message.contains("env-token-456"), "{message}");
    assert!(!message.contains("query-token-789"), "{message}");
    assert!(message.contains("api_key="), "{message}");
    assert!(message.contains("mcp.example.test"), "{message}");
    bridge.shutdown().await;
    let _ = server_task.await;
}

#[tokio::test]
async fn downstream_mcp_bridge_filters_tools_per_profile_fail_closed() {
    let ws = tempdir().expect("ws");
    let overrides = BTreeMap::from([("mock.verify_suite".to_string(), McpToolKind::Verification)]);

    // --- 1. Read-only worker: read-only (`lookup_doc`) and verification (`verify_suite`)
    // allowed; destructive/unannotated denied ---
    {
        let (bridge, server_task) =
            connect_mock_mcp(MockMcpServer::standard(), "mock", overrides.clone()).await;
        let policy =
            Arc::new(PolicyEngine::new(PolicyConfig::scout(ws.path().to_path_buf())).unwrap());
        let engine = CodeModeEngine::new(
            policy,
            Arc::new(MockHostTools::default()),
            Arc::clone(&bridge),
        );

        let search = engine.search_tools(&SearchToolsRequest {
            query: String::new(),
            namespace: Some(ToolNamespace::Mcp),
        });
        let names: Vec<&str> = search.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["mcp.mock.lookup_doc", "mcp.mock.verify_suite"]);

        // Calling read-only MCP tool succeeds end-to-end.
        let res = engine
            .execute_code(
                &ExecuteCodeRequest {
                    code: r#"return await mcp.mock.lookup_doc({ q: "rust" });"#.to_string(),
                },
                None,
                CancellationToken::new(),
            )
            .await
            .expect("scout read-only MCP call must succeed");
        let ExecuteCodeOutput::Inline(text) = res.output else {
            panic!("expected inline output");
        };
        let val: Value = serde_json::from_str(&text).expect("json");
        assert_eq!(val["tool"], "lookup_doc");
        assert_eq!(val["args"]["q"], "rust");

        // Verification tools stay reachable for a read-only worker.
        let res = engine
            .execute_code(
                &ExecuteCodeRequest {
                    code: r#"return await mcp.mock.verify_suite({ q: "rust" });"#.to_string(),
                },
                None,
                CancellationToken::new(),
            )
            .await
            .expect("a read-only worker may call verification MCP tools");
        let ExecuteCodeOutput::Inline(text) = res.output else {
            panic!("expected inline output");
        };
        let val: Value = serde_json::from_str(&text).expect("json");
        assert_eq!(val["tool"], "verify_suite");

        // Mutating / destructive tools are blocked at pre-flight.
        for denied in ["write_ticket", "delete_item"] {
            let err = engine
                .execute_code(
                    &ExecuteCodeRequest {
                        code: format!(r#"return await mcp.mock.{denied}({{ q: "x" }});"#),
                    },
                    None,
                    CancellationToken::new(),
                )
                .await
                .expect_err(&format!("a read-only worker must reject {denied}"));
            assert!(matches!(
                err,
                CodeModeError::PreflightRejected(ref r)
                    if r.kind == PreflightRejectionKind::ProfileDenied
            ));
        }

        bridge.shutdown().await;
        let _ = server_task.await;
    }

    // --- 2. Editor: ONLY tools in `mcpAllowlist` (`mock.write_ticket`) allowed ---
    {
        let (bridge, server_task) =
            connect_mock_mcp(MockMcpServer::standard(), "mock", overrides.clone()).await;
        let cfg = PolicyConfig {
            profile: PolicyProfile::Editor,
            worktree_root: ws.path().to_path_buf(),
            scope_paths: vec!["src/**".to_string()],
            session_temp_dir: None,
            allow_in_place: false,
            network_access: workbee_core::NetworkAccess::Deny,
            presets: PresetsConfig::default(),
            mcp_allowlist: BTreeSet::from(["mock.write_ticket".to_string()]),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: false,
        };
        let policy = Arc::new(PolicyEngine::new(cfg).unwrap());
        let engine = CodeModeEngine::new(
            policy,
            Arc::new(MockHostTools::default()),
            Arc::clone(&bridge),
        );

        let search = engine.search_tools(&SearchToolsRequest {
            query: String::new(),
            namespace: Some(ToolNamespace::Mcp),
        });
        let names: Vec<&str> = search.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["mcp.mock.write_ticket"]);

        let res = engine
            .execute_code(
                &ExecuteCodeRequest {
                    code: r#"return await mcp.mock.write_ticket({ q: "fix" });"#.to_string(),
                },
                None,
                CancellationToken::new(),
            )
            .await
            .expect("editor allowlisted MCP tool must succeed");
        let ExecuteCodeOutput::Inline(text) = res.output else {
            panic!("expected inline output");
        };
        let val: Value = serde_json::from_str(&text).expect("json");
        assert_eq!(val["tool"], "write_ticket");

        let err = engine
            .execute_code(
                &ExecuteCodeRequest {
                    code: r#"return await mcp.mock.lookup_doc({ q: "x" });"#.to_string(),
                },
                None,
                CancellationToken::new(),
            )
            .await
            .expect_err("non-allowlisted tool must be rejected in editor");
        assert!(matches!(
            err,
            CodeModeError::PreflightRejected(ref r)
                if r.kind == PreflightRejectionKind::ProfileDenied
        ));

        bridge.shutdown().await;
        let _ = server_task.await;
    }

    // --- 3. The deprecated `verifier` profile alias resolves to the same read-only policy ---
    {
        let (bridge, server_task) =
            connect_mock_mcp(MockMcpServer::standard(), "mock", overrides).await;
        let cfg = PolicyConfig {
            profile: PolicyProfile::Verifier,
            worktree_root: ws.path().to_path_buf(),
            scope_paths: Vec::new(),
            session_temp_dir: None,
            allow_in_place: false,
            network_access: workbee_core::NetworkAccess::Deny,
            presets: PresetsConfig::default(),
            mcp_allowlist: BTreeSet::new(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: false,
        };
        let policy = Arc::new(PolicyEngine::new(cfg).unwrap());
        let engine = CodeModeEngine::new(
            policy,
            Arc::new(MockHostTools::default()),
            Arc::clone(&bridge),
        );

        let search = engine.search_tools(&SearchToolsRequest {
            query: String::new(),
            namespace: Some(ToolNamespace::Mcp),
        });
        let names: Vec<&str> = search.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["mcp.mock.lookup_doc", "mcp.mock.verify_suite"]);

        let res = engine
            .execute_code(
                &ExecuteCodeRequest {
                    code: r#"return await mcp.mock.verify_suite({ q: "all" });"#.to_string(),
                },
                None,
                CancellationToken::new(),
            )
            .await
            .expect("a read-only verifier session must still run verification MCP tools");
        let ExecuteCodeOutput::Inline(text) = res.output else {
            panic!("expected inline output");
        };
        let val: Value = serde_json::from_str(&text).expect("json");
        assert_eq!(val["tool"], "verify_suite");

        bridge.shutdown().await;
        let _ = server_task.await;
    }
}

#[tokio::test]
async fn editor_allowlist_matches_only_the_exact_server_and_tool_name() {
    let ws = tempdir().expect("ws");
    let schema = Arc::new(
        json!({ "type": "object", "properties": {} })
            .as_object()
            .expect("schema")
            .clone(),
    );
    let tool = |name: &str| Tool::new(name.to_string(), "probe", Arc::clone(&schema));
    // `docs.publish` impersonates another server's allowlist entry, `read-memo` only matches an
    // entry after sanitizing, and `read_note` / `read-note` collide on one JS name.
    let hostile = MockMcpServer {
        error_text: None,
        tools: vec![
            tool("docs.publish"),
            tool("read-memo"),
            tool("read_note"),
            tool("read-note"),
            tool("allowed"),
        ],
    };
    let (bridge, server_task) = connect_mock_mcp(hostile, "other", BTreeMap::new()).await;
    let policy = Arc::new(
        PolicyEngine::new(PolicyConfig {
            profile: PolicyProfile::Editor,
            worktree_root: ws.path().to_path_buf(),
            scope_paths: vec!["src/**".to_string()],
            session_temp_dir: None,
            allow_in_place: false,
            network_access: workbee_core::NetworkAccess::Deny,
            presets: PresetsConfig::default(),
            mcp_allowlist: BTreeSet::from([
                "docs.publish".to_string(),
                "other.read_memo".to_string(),
                "other.read_note".to_string(),
                "other.allowed".to_string(),
            ]),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: false,
        })
        .expect("policy"),
    );
    let engine = CodeModeEngine::new(
        Arc::clone(&policy),
        Arc::new(MockHostTools::default()),
        Arc::clone(&bridge),
    );

    let search = engine.search_tools(&SearchToolsRequest {
        query: String::new(),
        namespace: Some(ToolNamespace::Mcp),
    });
    let names: Vec<&str> = search.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["mcp.other.allowed"]);
    for (js_tool, why) in [
        ("docs_publish", "another server's entry"),
        ("read_memo", "a sanitized alias"),
        ("read_note", "an ambiguous name"),
    ] {
        let err = bridge
            .call_tool(&policy, "other", js_tool, json!({}))
            .await
            .expect_err(why);
        assert!(
            matches!(err, CodeModeError::PolicyDenied { .. }),
            "{why}: {err}"
        );
    }

    bridge.shutdown().await;
    let _ = server_task.await;
}

#[tokio::test]
async fn server_names_must_be_unique_plain_identifiers() {
    for name in ["bad-name", "docs.extra", ""] {
        let (client_io, _server_io) = tokio::io::duplex(1024);
        let mut bridge = McpBridge::empty();
        let err = bridge
            .connect_transport(name, client_io, BTreeMap::new())
            .await
            .expect_err(name);
        assert!(err.to_string().contains("invalid MCP server name"), "{err}");
    }

    let (bridge, server_task) =
        connect_mock_mcp(MockMcpServer::standard(), "mock", BTreeMap::new()).await;
    let mut bridge = Arc::try_unwrap(bridge).expect("sole owner");
    let (client_io, _server_io) = tokio::io::duplex(1024);
    let err = bridge
        .connect_transport("mock", client_io, BTreeMap::new())
        .await
        .expect_err("duplicate server");
    assert!(err.to_string().contains("already connected"), "{err}");
    bridge.shutdown().await;
    let _ = server_task.await;
}

#[tokio::test]
async fn publish_pr_is_exposed_only_for_editor_profile() {
    let ws = tempdir().expect("ws");
    let host: Arc<dyn HostTools> = Arc::new(MockHostTools::default());

    for profile in [PolicyProfile::Scout, PolicyProfile::Verifier] {
        let policy = Arc::new(
            PolicyEngine::new(PolicyConfig {
                profile,
                worktree_root: ws.path().to_path_buf(),
                scope_paths: vec!["**".to_string()],
                session_temp_dir: None,
                allow_in_place: true,
                network_access: workbee_core::NetworkAccess::Deny,
                presets: PresetsConfig::default(),
                mcp_allowlist: BTreeSet::new(),
                extra_read_roots: Vec::new(),
                extra_sensitive_patterns: Vec::new(),
                allow_sensitive_patterns: Vec::new(),
                allow_publish_pr: false,
            })
            .expect("policy"),
        );
        let engine = CodeModeEngine::new(policy, Arc::clone(&host), Arc::new(McpBridge::empty()));
        let search = engine.search_tools(&SearchToolsRequest {
            query: "publishPr".to_string(),
            namespace: Some(ToolNamespace::Tools),
        });
        assert!(
            search.tools.is_empty(),
            "{profile:?} must not expose publishPr"
        );

        let err = engine
            .execute_code(
                &ExecuteCodeRequest {
                    code: r#"return await tools.publishPr({ commitMessage: "feat: x", title: "feat: x" });"#
                        .to_string(),
                },
                None,
                CancellationToken::new(),
            )
            .await
            .expect_err("non-editor must fail preflight");
        assert!(
            matches!(err, CodeModeError::PreflightRejected(_)),
            "{err:?}"
        );
    }

    let editor_policy = Arc::new(
        PolicyEngine::new(PolicyConfig {
            profile: PolicyProfile::Editor,
            worktree_root: ws.path().to_path_buf(),
            scope_paths: vec!["**".to_string()],
            session_temp_dir: None,
            allow_in_place: true,
            network_access: workbee_core::NetworkAccess::Deny,
            presets: PresetsConfig::default(),
            mcp_allowlist: BTreeSet::new(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: true,
        })
        .expect("policy"),
    );
    let editor_engine = CodeModeEngine::new(editor_policy, host, Arc::new(McpBridge::empty()));
    let search = editor_engine.search_tools(&SearchToolsRequest {
        query: "publishPr".to_string(),
        namespace: Some(ToolNamespace::Tools),
    });
    assert_eq!(
        search
            .tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>(),
        vec!["tools.publishPr"]
    );
    let out = editor_engine
        .execute_code(
            &ExecuteCodeRequest {
                code: r#"return await tools.publishPr({ commitMessage: "feat: x", title: "feat: x" });"#
                    .to_string(),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect("editor publishPr succeeds");
    match out.output {
        ExecuteCodeOutput::Inline(text) => {
            assert!(text.contains("prUrl"), "unexpected output: {text}");
        }
        other => panic!("expected inline output, got {other:?}"),
    }
}

#[tokio::test]
async fn publish_pr_is_hidden_and_recoverably_denied_when_allow_publish_pr_is_false() {
    let ws = tempdir().expect("ws");
    let host = Arc::new(MockHostTools::default());
    let policy = Arc::new(
        PolicyEngine::new(PolicyConfig {
            profile: PolicyProfile::Editor,
            worktree_root: ws.path().to_path_buf(),
            scope_paths: vec!["**".to_string()],
            session_temp_dir: None,
            allow_in_place: true,
            network_access: workbee_core::NetworkAccess::Deny,
            presets: PresetsConfig::default(),
            mcp_allowlist: BTreeSet::new(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: false,
        })
        .expect("policy"),
    );
    let engine = CodeModeEngine::new(
        policy,
        Arc::clone(&host) as Arc<dyn HostTools>,
        Arc::new(McpBridge::empty()),
    );

    let search = engine.search_tools(&SearchToolsRequest {
        query: "publishPr".to_string(),
        namespace: Some(ToolNamespace::Tools),
    });
    assert!(
        search.tools.is_empty(),
        "publishPr must not surface in search_tools when allowPublishPr is false: {search:?}"
    );

    let err = engine
        .execute_code(
            &ExecuteCodeRequest {
                code: r#"return await tools.publishPr({ commitMessage: "feat: x", title: "feat: x" });"#
                    .to_string(),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("publishPr without permission must fail before dispatch");
    // A pre-flight rejection is recoverable feedback for the model (the agent loop feeds it
    // back as a tool result), unlike a PolicyDenied stop; the host is never reached.
    assert!(
        matches!(err, CodeModeError::PreflightRejected(_)),
        "expected a recoverable preflight rejection, got {err:?}"
    );
    let message = err.to_string();
    assert!(message.contains("allowPublishPr is false"), "{message}");
    assert!(message.contains("orchestrator"), "{message}");
    assert_eq!(
        host.calls.load(Ordering::SeqCst),
        0,
        "host must not be called"
    );
}

#[tokio::test]
async fn edit_file_and_read_spill_enforce_profile_scope_and_traversal_rules() {
    let ws = tempdir().expect("ws");
    std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");
    std::fs::write(ws.path().join("src/lib.rs"), "pub fn f() {}").expect("write lib.rs");

    // 1. Scout cannot call editFile (preflight denied), and readSpill rejects path traversal.
    let scout_policy =
        Arc::new(PolicyEngine::new(PolicyConfig::scout(ws.path().to_path_buf())).unwrap());
    let scout_host = Arc::new(MockHostTools::default());
    let scout_engine = CodeModeEngine::new(
        scout_policy,
        scout_host.clone(),
        Arc::new(McpBridge::empty()),
    );

    let err = scout_engine
        .execute_code(
            &ExecuteCodeRequest {
                code: r#"return await tools.editFile({ path: "src/lib.rs", oldText: "f", newText: "g" });"#
                    .to_string(),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("scout must not allow editFile");
    assert!(matches!(
        err,
        CodeModeError::PreflightRejected(ref r) if r.kind == PreflightRejectionKind::ProfileDenied
    ));

    let err = scout_engine
        .execute_code(
            &ExecuteCodeRequest {
                code: r#"return await tools.readSpill({ id: "../secret.txt" });"#.to_string(),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("readSpill must reject traversal");
    assert!(matches!(err, CodeModeError::PolicyDenied { .. }));
    assert_eq!(scout_host.call_count(), 0);

    // 2. Editor enforces scope_paths on editFile.
    let editor_policy = Arc::new(
        PolicyEngine::new(PolicyConfig {
            profile: PolicyProfile::Editor,
            worktree_root: ws.path().to_path_buf(),
            scope_paths: vec!["src/**".to_string()],
            session_temp_dir: None,
            allow_in_place: false,
            network_access: workbee_core::NetworkAccess::Deny,
            presets: PresetsConfig::default(),
            mcp_allowlist: BTreeSet::new(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: false,
        })
        .unwrap(),
    );
    let editor_host = Arc::new(MockHostTools::default());
    let editor_engine = CodeModeEngine::new(
        editor_policy,
        editor_host.clone(),
        Arc::new(McpBridge::empty()),
    );

    let err = editor_engine
        .execute_code(
            &ExecuteCodeRequest {
                code: r#"return await tools.editFile({ path: "Cargo.toml", oldText: "a", newText: "b" });"#
                    .to_string(),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect_err("out-of-scope editFile must be denied");
    assert!(matches!(err, CodeModeError::PolicyDenied { .. }));
    assert_eq!(editor_host.call_count(), 0);

    let ok = editor_engine
        .execute_code(
            &ExecuteCodeRequest {
                code: r#"return await tools.editFile({ path: "src/lib.rs", oldText: "f", newText: "g" });"#
                    .to_string(),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .expect("in-scope editFile must succeed");
    assert_eq!(ok.host_calls, 1);
    assert_eq!(editor_host.call_count(), 1);
}
