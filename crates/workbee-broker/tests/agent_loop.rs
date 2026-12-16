//! Deterministic end-to-end Agent Loop tests against a local mock OpenAI-compatible SSE server.
//!
//! The mock server never reaches the internet: it binds `127.0.0.1:0`, records every request body
//! (so tests can assert frozen-prefix stability), and replays one scripted response per request.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use workbee_broker::llm::LlmProtocol;
use workbee_broker::protocol::{Event, EventFrame, SandboxActionKind, SandboxActionPhase};
use workbee_broker::{
    AgentLoopConfig, AgentLoopRunner, ApiKeyFuture, ApiKeyProvider, FixedMemoryProbe,
    LlmClientConfig, RamGate, ReadCache, Scheduler, SessionMeter, SessionRunner, SessionTask,
};
use workbee_core::llm_config::CacheControlMode;
use workbee_core::{
    LimitsConfig, McpServerConfig, McpToolKind, MissingDataDirPolicy, PolicyProfile,
    RetentionConfig, RunTelemetry, StopReason, StorageLayout, TranscriptEntry, TranscriptWriter,
    TranscriptsMode, WorkbeeConfig,
};

/// One scripted HTTP response for the mock endpoint.
#[derive(Debug)]
enum MockResponse {
    /// Stream these SSE chunks, then `data: [DONE]`.
    Chunks(Vec<Value>),
    /// Reply with a bare HTTP status and close.
    Status(u16),
    /// Reply with a bare HTTP status carrying `Retry-After: secs` and close.
    StatusWithRetryAfter(u16, u64),
    /// Stream these SSE chunks after a delay, then `data: [DONE]`.
    SlowChunks(Vec<Value>, Duration),
    /// Send a 200 with a body that is not valid SSE JSON.
    InvalidSse,
    /// Send 200 headers and keep the body open until the server shuts down.
    Hang,
    /// Reject an empty `"tools": []` array the way several gateways do (HTTP 400), otherwise
    /// replay the chunks. Reproduces the summary-turn failure this task fixes.
    RejectEmptyTools(Vec<Value>),
    /// Reject any request carrying `tool_choice` (HTTP 400), otherwise replay the chunks.
    /// Exercises the fallback to a request with no `tools` field at all.
    RejectToolChoice(Vec<Value>),
    /// Stream a pre-built SSE body verbatim (used by non-OpenAI protocols).
    Sse(String),
}

/// Read-only view of a [`MockLlmServer`]'s received requests, usable from another task.
#[derive(Debug, Clone)]
struct RequestProbe {
    requests: Arc<Mutex<Vec<Value>>>,
}

impl RequestProbe {
    /// Returns the requests received so far.
    fn requests(&self) -> Vec<Value> {
        self.requests.lock().expect("requests").clone()
    }
}

/// Minimal HTTP/1.1 server replaying scripted responses, one per request.
#[derive(Debug)]
struct MockLlmServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<Value>>>,
    heads: Arc<Mutex<Vec<String>>>,
    api_keys: Arc<Mutex<Vec<Option<String>>>>,
    shutdown: CancellationToken,
    handle: tokio::task::JoinHandle<()>,
}

impl MockLlmServer {
    async fn start(scripts: Vec<MockResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let addr = listener.local_addr().expect("mock address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let heads = Arc::new(Mutex::new(Vec::new()));
        let api_keys = Arc::new(Mutex::new(Vec::new()));
        let scripts = Arc::new(Mutex::new(scripts));
        let shutdown = CancellationToken::new();

        let handle = {
            let requests = Arc::clone(&requests);
            let heads = Arc::clone(&heads);
            let api_keys = Arc::clone(&api_keys);
            let scripts = Arc::clone(&scripts);
            let shutdown = shutdown.clone();
            tokio::spawn(async move {
                loop {
                    let accept = tokio::select! {
                        _ = shutdown.cancelled() => break,
                        accept = listener.accept() => accept,
                    };
                    let Ok((mut socket, _)) = accept else {
                        break;
                    };
                    let requests = Arc::clone(&requests);
                    let heads = Arc::clone(&heads);
                    let api_keys = Arc::clone(&api_keys);
                    let scripts = Arc::clone(&scripts);
                    let shutdown = shutdown.clone();
                    tokio::spawn(async move {
                        let Some((head, body)) = read_request(&mut socket).await else {
                            return;
                        };
                        heads.lock().expect("heads").push(head.clone());
                        let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                        let api_key = head.lines().find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("authorization")
                                .then(|| value.trim().to_string())
                        });

                        let response = {
                            let mut guard = scripts.lock().expect("scripts");
                            if guard.is_empty() {
                                MockResponse::Status(500)
                            } else {
                                guard.remove(0)
                            }
                        };
                        requests.lock().expect("requests").push(parsed.clone());
                        api_keys.lock().expect("keys").push(api_key);

                        // A rejection variant answers 400 without consuming its chunks, so the
                        // next request still replays them.
                        let response = match response {
                            MockResponse::RejectEmptyTools(chunks) => {
                                if parsed
                                    .get("tools")
                                    .and_then(Value::as_array)
                                    .is_some_and(Vec::is_empty)
                                {
                                    MockResponse::Status(400)
                                } else {
                                    MockResponse::Chunks(chunks)
                                }
                            }
                            MockResponse::RejectToolChoice(chunks) => {
                                if parsed.get("tool_choice").is_some() {
                                    MockResponse::Status(400)
                                } else {
                                    MockResponse::Chunks(chunks)
                                }
                            }
                            other => other,
                        };

                        match response {
                            MockResponse::Chunks(chunks) => {
                                let payload = chunks_payload(chunks);
                                let _ = socket
                                    .write_all(streaming_response(&payload).as_bytes())
                                    .await;
                                let _ = socket.flush().await;
                            }
                            MockResponse::SlowChunks(chunks, delay) => {
                                tokio::time::sleep(delay).await;
                                let payload = chunks_payload(chunks);
                                let _ = socket
                                    .write_all(streaming_response(&payload).as_bytes())
                                    .await;
                                let _ = socket.flush().await;
                            }
                            MockResponse::Sse(payload) => {
                                let _ = socket
                                    .write_all(streaming_response(&payload).as_bytes())
                                    .await;
                                let _ = socket.flush().await;
                            }
                            MockResponse::Status(status) => {
                                let _ = socket
                                    .write_all(
                                        format!(
                                            "HTTP/1.1 {status} error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                        )
                                        .as_bytes(),
                                    )
                                    .await;
                                let _ = socket.flush().await;
                            }
                            MockResponse::StatusWithRetryAfter(status, secs) => {
                                let _ = socket
                                    .write_all(
                                        format!(
                                            "HTTP/1.1 {status} error\r\nContent-Length: 0\r\nRetry-After: {secs}\r\nConnection: close\r\n\r\n"
                                        )
                                        .as_bytes(),
                                    )
                                    .await;
                                let _ = socket.flush().await;
                            }
                            MockResponse::InvalidSse => {
                                let _ = socket
                                    .write_all(
                                        streaming_response("data: {not-json}\n\n").as_bytes(),
                                    )
                                    .await;
                                let _ = socket.flush().await;
                            }
                            MockResponse::Hang => {
                                let _ = socket
                                    .write_all(
                                        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n",
                                    )
                                    .await;
                                let _ = socket.flush().await;
                                tokio::select! {
                                    _ = shutdown.cancelled() => {}
                                    _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                                }
                            }
                            MockResponse::RejectEmptyTools(_)
                            | MockResponse::RejectToolChoice(_) => {
                                unreachable!("rejection variants are resolved before replying")
                            }
                        }
                    });
                }
            })
        };

        Self {
            addr,
            requests,
            heads,
            api_keys,
            shutdown,
            handle,
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    fn requests(&self) -> Vec<Value> {
        self.requests.lock().expect("requests").clone()
    }

    /// Raw request heads, so a test can assert on headers as they reached the endpoint.
    fn heads(&self) -> Vec<String> {
        self.heads.lock().expect("heads").clone()
    }

    /// Handle that can observe requests from another task without owning the server.
    fn clone_for_probe(&self) -> RequestProbe {
        RequestProbe {
            requests: Arc::clone(&self.requests),
        }
    }

    fn api_keys(&self) -> Vec<Option<String>> {
        self.api_keys.lock().expect("keys").clone()
    }

    async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.handle.await;
    }
}

/// Every value of one header in a captured request head.
fn head_values<'a>(head: &'a str, name: &str) -> Vec<&'a str> {
    head.lines()
        .filter_map(|line| {
            let (header, value) = line.split_once(':')?;
            header.eq_ignore_ascii_case(name).then(|| value.trim())
        })
        .collect()
}

fn streaming_response(payload: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        payload.len(),
        payload
    )
}

/// Serializes scripted chunks as an SSE body terminated by `data: [DONE]`.
fn chunks_payload(chunks: Vec<Value>) -> String {
    let mut payload = String::new();
    for chunk in chunks {
        payload.push_str("data: ");
        payload.push_str(&chunk.to_string());
        payload.push_str("\n\n");
    }
    payload.push_str("data: [DONE]\n\n");
    payload
}

/// Reads one HTTP request, returning its head and the exact `Content-Length` body.
async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<(String, String)> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break position;
        }
    };

    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);

    let mut body = buffer[header_end + 4..].to_vec();
    while body.len() < content_length {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => body.extend_from_slice(&chunk[..read]),
        }
    }
    body.truncate(content_length);
    Some((head, String::from_utf8_lossy(&body).to_string()))
}

/// Builds SSE chunks for a text-only completion.
fn text_chunks(text: &str, usage: Value) -> Vec<Value> {
    vec![
        json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":usage}),
    ]
}

/// Builds SSE chunks for a single tool call with optional assistant preamble text.
fn tool_chunks(name: &str, arguments: &Value, preamble: &str, usage: Value) -> Vec<Value> {
    vec![
        json!({"choices":[{"index":0,"delta":{"content":preamble},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":name,"arguments":""}}]},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":arguments.to_string()}}]},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":usage}),
    ]
}

fn usage(input: u64, cache_read: u64, cache_write: u64, output: u64) -> Value {
    json!({
        "input": input,
        "cacheRead": cache_read,
        "cacheWrite": cache_write,
        "output": output,
    })
}

#[derive(Debug)]
struct StaticKeys(&'static str);

impl ApiKeyProvider for StaticKeys {
    fn api_key(&self) -> ApiKeyFuture<'_> {
        Box::pin(async move { Some(self.0.to_string()) })
    }
}

struct Harness {
    _tmp: TempDir,
    root: PathBuf,
    layout: StorageLayout,
    workbee: WorkbeeConfig,
}

impl Harness {
    fn new(mode: TranscriptsMode) -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        std::fs::create_dir_all(root.join(".workbee")).expect("mkdir .workbee");
        std::fs::write(root.join(".workbee/RULES.md"), "cargo test\n").expect("rules");
        std::fs::write(root.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").expect("lib");
        std::fs::write(root.join("src/large.txt"), "0123456789".repeat(800)).expect("large");
        let layout = StorageLayout::resolve(
            tmp.path().join("data"),
            MissingDataDirPolicy::Fail,
            RetentionConfig {
                transcripts_mode: mode,
                ..RetentionConfig::default()
            },
        )
        .expect("layout");
        layout.ensure_dirs().expect("ensure dirs");
        Self {
            _tmp: tmp,
            root,
            layout,
            workbee: WorkbeeConfig::default(),
        }
    }

    fn runner(
        &self,
        server: &MockLlmServer,
        events: broadcast::Sender<EventFrame>,
    ) -> Arc<AgentLoopRunner> {
        self.runner_with_keys(server, events, None)
    }

    fn runner_with_keys(
        &self,
        server: &MockLlmServer,
        events: broadcast::Sender<EventFrame>,
        keys: Option<Arc<dyn ApiKeyProvider>>,
    ) -> Arc<AgentLoopRunner> {
        self.runner_with_protocol(server, events, keys, LlmProtocol::OpenAiChat)
    }

    fn runner_with_protocol(
        &self,
        server: &MockLlmServer,
        events: broadcast::Sender<EventFrame>,
        keys: Option<Arc<dyn ApiKeyProvider>>,
        protocol: LlmProtocol,
    ) -> Arc<AgentLoopRunner> {
        self.runner_with_protocol_and_cache(server, events, keys, protocol, 8 * 1024 * 1024)
    }

    fn runner_with_cache(
        &self,
        server: &MockLlmServer,
        events: broadcast::Sender<EventFrame>,
        keys: Option<Arc<dyn ApiKeyProvider>>,
        cache_bytes: usize,
    ) -> Arc<AgentLoopRunner> {
        self.runner_with_protocol_and_cache(
            server,
            events,
            keys,
            LlmProtocol::OpenAiChat,
            cache_bytes,
        )
    }

    fn runner_with_protocol_and_cache(
        &self,
        server: &MockLlmServer,
        events: broadcast::Sender<EventFrame>,
        keys: Option<Arc<dyn ApiKeyProvider>>,
        protocol: LlmProtocol,
        cache_bytes: usize,
    ) -> Arc<AgentLoopRunner> {
        let scheduler = Arc::new(Scheduler::new(
            4,
            2,
            Arc::new(RamGate::new(Arc::new(FixedMemoryProbe::new(0.9)), 0.2)),
        ));
        let cache = Arc::new(ReadCache::new(cache_bytes));
        let config = AgentLoopConfig::new(self.workbee.clone(), self.layout.clone()).with_llm(
            LlmClientConfig::new(server.base_url(), "mock-model").with_protocol(protocol),
        );
        match keys {
            Some(keys) => AgentLoopRunner::with_api_key_provider(
                config,
                scheduler,
                cache,
                events,
                keys,
                workbee_broker::agent::confirmations::shared(),
            ),
            None => AgentLoopRunner::new(
                config,
                scheduler,
                cache,
                events,
                workbee_broker::agent::confirmations::shared(),
            ),
        }
        .into()
    }

    /// Builds a runner pointed at Magpie's managed directory.
    fn runner_with_managed_dir(
        &self,
        server: &MockLlmServer,
        events: broadcast::Sender<EventFrame>,
        workbee: WorkbeeConfig,
        managed_dir: Option<PathBuf>,
    ) -> Arc<AgentLoopRunner> {
        let scheduler = Arc::new(Scheduler::new(
            4,
            2,
            Arc::new(RamGate::new(Arc::new(FixedMemoryProbe::new(0.9)), 0.2)),
        ));
        let cache = Arc::new(ReadCache::new(8 * 1024 * 1024));
        let config = AgentLoopConfig::new(workbee, self.layout.clone())
            .with_llm(LlmClientConfig::new(server.base_url(), "mock-model"))
            .with_managed_dir(managed_dir);
        Arc::new(AgentLoopRunner::new(
            config,
            scheduler,
            cache,
            events,
            workbee_broker::agent::confirmations::shared(),
        ))
    }

    /// Builds a runner over an explicit scheduler, so a test can observe or saturate one pool.
    fn runner_with_scheduler(
        &self,
        server: &MockLlmServer,
        events: broadcast::Sender<EventFrame>,
        scheduler: Arc<Scheduler>,
    ) -> Arc<AgentLoopRunner> {
        let cache = Arc::new(ReadCache::new(8 * 1024 * 1024));
        let config = AgentLoopConfig::new(self.workbee.clone(), self.layout.clone())
            .with_llm(LlmClientConfig::new(server.base_url(), "mock-model"));
        Arc::new(AgentLoopRunner::new(
            config,
            scheduler,
            cache,
            events,
            workbee_broker::agent::confirmations::shared(),
        ))
    }

    fn task(&self, session_id: &str, cancel: CancellationToken) -> SessionTask {
        SessionTask {
            session_id: session_id.to_string(),
            working_dir: self.root.clone(),
            repo_root: self.root.clone(),
            prompt: "Summarize src/lib.rs".to_string(),
            images: Vec::new(),
            model: None,
            project_id: Some("proj_test".to_string()),
            work_id: Some("W-1".to_string()),
            tags: BTreeMap::new(),
            scope_paths: vec!["src/**".to_string()],
            limits: workbee_broker::protocol::EffectiveLimits {
                profile: PolicyProfile::Editor,
                max_steps: 4,
                timeout_secs: 30,
                max_context_tokens: LimitsConfig::default().max_context_tokens,
                skills: Vec::new(),
                use_worktree: false,
                keep_worktree: false,
                allow_publish_pr: false,
            },
            acceptance: vec!["answer returns 42".to_string()],
            system_prompt_append: None,
            additional_directories: Vec::new(),
            env: BTreeMap::new(),
            worktree_path: None,
            branch_name: None,
            base_commit: None,
            batch_id: None,
            output_schema: None,
            cost: Arc::new(workbee_broker::cost::CostLedger::default()),
            cancel,
        }
    }

    fn telemetry_records(&self) -> Vec<RunTelemetry> {
        let path = self.layout.data_dir().join("telemetry.jsonl");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Vec::new();
        };
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("telemetry line"))
            .collect()
    }

    fn transcript(&self, session_id: &str) -> Option<Vec<TranscriptEntry>> {
        let path = self.layout.transcript_path(session_id);
        if !path.exists() {
            return None;
        }
        TranscriptWriter::read_file(&path).ok()
    }
}

/// Runs one session and returns its outcome plus the single telemetry record it produced.
async fn run_once(
    harness: &Harness,
    server: &MockLlmServer,
    session_id: &str,
    cancel: CancellationToken,
    configure: impl FnOnce(&mut SessionTask),
) -> (StopReason, u32, RunTelemetry) {
    let (events, _rx) = broadcast::channel(256);
    let runner = harness.runner(server, events);
    let mut task = harness.task(session_id, cancel);
    configure(&mut task);
    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session runs");
    let records = harness.telemetry_records();
    let record = records
        .iter()
        .find(|record| record.session_id == session_id)
        .expect("telemetry record for the session")
        .clone();
    (outcome.stop_reason, outcome.steps, record)
}

/// Runs one session and returns its outcome plus every broker event it broadcast.
async fn run_once_with_events(
    harness: &Harness,
    server: &MockLlmServer,
    session_id: &str,
    cancel: CancellationToken,
    configure: impl FnOnce(&mut SessionTask),
) -> (StopReason, Vec<Event>) {
    let (events, mut rx) = broadcast::channel(1024);
    let runner = harness.runner(server, events);
    let mut task = harness.task(session_id, cancel);
    configure(&mut task);
    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session runs");
    let mut collected = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        collected.push(frame.event);
    }
    (outcome.stop_reason, collected)
}

/// Every sandbox action event, in broadcast order.
fn sandbox_actions(events: &[Event]) -> Vec<&workbee_broker::protocol::BrokerSandboxAction> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::SandboxAction(action) => Some(action.as_ref()),
            _ => None,
        })
        .collect()
}

/// Waits until the mock server has received `count` requests.
async fn wait_for_requests(probe: &RequestProbe, count: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while probe.requests().len() < count {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {count} request(s)"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Scheduler with the given I/O ceiling and no RAM pressure.
fn test_scheduler(max_io: usize) -> Arc<Scheduler> {
    Arc::new(Scheduler::new(
        max_io,
        2,
        Arc::new(RamGate::new(Arc::new(FixedMemoryProbe::new(0.9)), 0.2)),
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn completed_session_writes_v1_telemetry_and_transcript() {
    let harness = Harness::new(TranscriptsMode::All);
    let server = MockLlmServer::start(vec![MockResponse::Chunks(text_chunks(
        "src/lib.rs defines answer() -> 42",
        usage(120, 100, 10, 8),
    ))])
    .await;
    let (events, mut rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);
    let meter = Arc::new(SessionMeter::new());

    let outcome = runner
        .run(
            harness.task("sess_completed", CancellationToken::new()),
            Arc::clone(&meter),
        )
        .await
        .expect("session runs");
    assert_eq!(outcome.stop_reason, StopReason::Completed);

    let mut progress = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        if let Event::AgentProgress(update) = frame.event {
            progress.push(*update);
        }
    }
    let finished = progress
        .iter()
        .find(|update| update.phase == "finished")
        .expect("finished progress event");
    assert_eq!(finished.stop_reason, Some(StopReason::Completed));
    assert_eq!(finished.session_id, "sess_completed");

    let records = harness.telemetry_records();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    record.validate().expect("valid v1 telemetry");
    assert_eq!(record.stop_reason, StopReason::Completed);
    assert_eq!(record.tokens.input, 120);
    assert_eq!(record.tokens.cache_read, 100);
    assert_eq!(record.tokens.cache_write, 10);
    assert_eq!(record.tokens.output, 8);
    assert_eq!(record.cache.prefix_drift_count, 0);
    assert!(record.prompt_prefix_hash.starts_with("blake3:"));
    assert_eq!(
        record.project_root,
        harness
            .root
            .canonicalize()
            .expect("canonical root")
            .to_string_lossy()
    );

    let transcript = harness
        .transcript("sess_completed")
        .expect("transcript written");
    assert_eq!(transcript[0].role, workbee_core::TranscriptRole::System);
    assert_eq!(transcript[1].role, workbee_core::TranscriptRole::User);
    assert!(transcript[1].content.contains("work_id: W-1"));
    assert!(transcript[1].content.contains("scope_paths: src/**"));
    assert!(transcript[1].content.contains("answer returns 42"));
    for entry in &transcript {
        entry.validate().expect("valid transcript entry");
    }

    assert!(!harness.layout.session_spill_dir("sess_completed").exists());
    // Short session tmp (<data_dir>/t/<8-hex-hash>) is removed when the session ends.
    let done_hex = blake3::hash("sess_completed".as_bytes()).to_hex();
    let done_leaf: String = done_hex.chars().take(8).collect();
    let done_tmp = harness.layout.data_dir().join("t").join(&done_leaf);
    // Tail below data_dir must stay at t/<8-hex> (10 chars); the absolute real-data-dir
    // length is asserted in the session_tmp unit tests.
    assert_eq!(
        done_tmp
            .strip_prefix(harness.layout.data_dir())
            .expect("under data_dir")
            .as_os_str()
            .len(),
        10
    );
    assert!(
        !done_tmp.exists(),
        "session tmp dir must be removed after completion"
    );

    server.stop().await;
}

/// Drains every frame the runner pushed before it returned.
fn drain_events(rx: &mut broadcast::Receiver<EventFrame>) -> Vec<Event> {
    let mut events = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        events.push(frame.event);
    }
    events
}

fn tool_calls_started(events: &[Event]) -> Vec<workbee_broker::protocol::ToolCallStarted> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::ToolCallStarted(started) => Some(started.as_ref().clone()),
            _ => None,
        })
        .collect()
}

fn tool_calls_finished(events: &[Event]) -> Vec<workbee_broker::protocol::ToolCallFinished> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::ToolCallFinished(finished) => Some(finished.as_ref().clone()),
            _ => None,
        })
        .collect()
}

fn thoughts(events: &[Event]) -> Vec<workbee_broker::protocol::AgentThought> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::AgentThought(thought) => Some(thought.as_ref().clone()),
            _ => None,
        })
        .collect()
}

fn usage_updates(events: &[Event]) -> Vec<workbee_broker::protocol::TokenUsageUpdate> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::UsageUpdate(usage) => Some(usage.as_ref().clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn structured_tool_thought_and_usage_events_reach_subscribers() {
    let harness = Harness::new(TranscriptsMode::All);
    let code = json!({"code": "return await tools.readFile({ path: 'src/lib.rs' });"});
    let tool_turn = vec![
        json!({"choices":[{"index":0,"delta":{"reasoning_content":"one read of a small file is enough"},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{"content":"reading the library"},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"execute_code","arguments":""}}]},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":code.to_string()}}]},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":usage(120, 40, 10, 12)}),
    ];
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_turn),
        MockResponse::Chunks(text_chunks("answer() returns 42", usage(200, 120, 0, 9))),
    ])
    .await;

    let mut task = harness.task("sess_structured", CancellationToken::new());
    task.limits.max_steps = 4;
    let context_size = task.limits.max_context_tokens as u64;
    let (events, mut rx) = broadcast::channel(256);
    let runner = harness.runner(&server, events);
    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session runs");
    assert_eq!(outcome.stop_reason, StopReason::Completed);
    let events = drain_events(&mut rx);

    assert!(
        events
            .iter()
            .all(|event| event.session_id() == Some("sess_structured")),
        "every frame must stay scoped to its session"
    );

    let started = tool_calls_started(&events);
    assert_eq!(started.len(), 1, "one start per meta-tool call");
    let started = &started[0];
    assert_eq!(started.call_id, "call_1");
    assert_eq!(started.tool_name, "execute_code");
    assert_eq!(
        started.step, 0,
        "the call was issued before any step settled"
    );
    assert!(
        started.arguments.contains("src/lib.rs"),
        "{}",
        started.arguments
    );
    assert!(!started.truncated);

    let finished = tool_calls_finished(&events);
    assert_eq!(finished.len(), 1, "one completion per meta-tool call");
    let finished = &finished[0];
    assert_eq!(finished.call_id, started.call_id, "the card id is stable");
    assert_eq!(finished.tool_name, "execute_code");
    assert_eq!(
        finished.status,
        workbee_broker::protocol::ToolCallOutcome::Completed
    );
    assert!(finished.error.is_none());
    let output = finished.output.as_deref().expect("output preview");
    assert!(output.contains("answer"), "{output}");
    assert!(!finished.truncated);

    let thoughts = thoughts(&events);
    assert!(
        thoughts
            .iter()
            .any(|thought| thought.phase == "reasoning" && thought.text.contains("one read")),
        "{thoughts:?}"
    );
    assert!(
        thoughts
            .iter()
            .any(|thought| thought.phase == "intermediate_text"
                && thought.text.contains("reading the library")),
        "{thoughts:?}"
    );
    assert!(
        !thoughts
            .iter()
            .any(|thought| thought.text.contains("answer() returns 42")),
        "the final answer is not thought material"
    );

    let usage_events = usage_updates(&events);
    assert_eq!(usage_events.len(), 2, "one usage event per LLM response");
    assert_eq!(usage_events[0].step, 0);
    assert_eq!(
        (
            usage_events[0].input_tokens,
            usage_events[0].cache_read_tokens,
            usage_events[0].cache_write_tokens,
            usage_events[0].output_tokens,
        ),
        (120, 40, 10, 12)
    );
    assert_eq!(usage_events[0].total_tokens, 132);
    assert_eq!(usage_events[0].context_used_tokens, 132);
    assert_eq!(usage_events[0].context_size_tokens, context_size);
    assert_eq!(usage_events[1].step, 1);
    assert_eq!(usage_events[1].total_tokens, 209);

    let progress: Vec<&workbee_broker::protocol::AgentProgress> = events
        .iter()
        .filter_map(|event| match event {
            Event::AgentProgress(progress) => Some(progress.as_ref()),
            _ => None,
        })
        .collect();
    assert!(
        !progress.iter().any(|event| event.phase == "tool_result"),
        "tool completion is a structured event, not progress text"
    );
    assert!(
        progress
            .iter()
            .any(|event| event.phase == "finished"
                && event.stop_reason == Some(StopReason::Completed))
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_tool_calls_close_their_card_with_the_error() {
    let harness = Harness::new(TranscriptsMode::All);
    let code = json!({"code": "return await tools.readFile({ path: '../outside.rs' });"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("giving up", usage(10, 0, 0, 1))),
    ])
    .await;

    let mut task = harness.task("sess_tool_failure", CancellationToken::new());
    task.limits.max_steps = 4;
    let (events, mut rx) = broadcast::channel(256);
    let runner = harness.runner(&server, events);
    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session runs");
    assert_eq!(outcome.stop_reason, StopReason::Completed);
    let events = drain_events(&mut rx);

    let started = tool_calls_started(&events);
    let finished = tool_calls_finished(&events);
    assert_eq!((started.len(), finished.len()), (1, 1));
    assert_eq!(
        finished[0].status,
        workbee_broker::protocol::ToolCallOutcome::Failed
    );
    assert_eq!(finished[0].call_id, started[0].call_id);
    assert!(
        finished[0].output.is_none(),
        "a failed call carries an error, not output"
    );
    let error = finished[0].error.as_deref().expect("error preview");
    assert!(error.contains("outside.rs"), "{error}");
    assert!(
        !finished[0].truncated
            && error.chars().count() <= workbee_broker::protocol::MAX_PREVIEW_CHARS,
        "a short error arrives whole"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oversized_tool_payloads_are_truncated_before_they_reach_the_event_stream() {
    let harness = Harness::new(TranscriptsMode::All);
    let script = format!("/*{}*/ return 'z'.repeat(2000);", "y".repeat(1200));
    let code = json!({ "code": script });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let mut task = harness.task("sess_oversized", CancellationToken::new());
    task.limits.max_steps = 4;
    let (events, mut rx) = broadcast::channel(256);
    let runner = harness.runner(&server, events);
    runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session runs");
    let events = drain_events(&mut rx);

    let started = tool_calls_started(&events);
    let finished = tool_calls_finished(&events);
    assert_eq!((started.len(), finished.len()), (1, 1));
    assert!(started[0].truncated, "the argument preview must be bounded");
    assert_eq!(
        started[0].arguments.chars().count(),
        workbee_broker::protocol::MAX_PREVIEW_CHARS
    );
    assert!(finished[0].truncated, "the output preview must be bounded");
    assert_eq!(
        finished[0]
            .output
            .as_deref()
            .expect("output")
            .chars()
            .count(),
        workbee_broker::protocol::MAX_PREVIEW_CHARS
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn five_concurrent_sessions_share_a_frozen_prefix_hash_without_drift() {
    let harness = Harness::new(TranscriptsMode::All);
    let server = MockLlmServer::start(
        (0..5)
            .map(|_| MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))))
            .collect(),
    )
    .await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);

    let mut handles = Vec::new();
    for index in 0..5 {
        let runner = Arc::clone(&runner);
        let task = harness.task(&format!("sess_swarm_{index}"), CancellationToken::new());
        handles.push(tokio::spawn(async move {
            runner
                .run(task, Arc::new(SessionMeter::new()))
                .await
                .expect("session")
        }));
    }
    for handle in handles {
        assert_eq!(
            handle.await.expect("join").stop_reason,
            StopReason::Completed
        );
    }

    let requests = server.requests();
    assert_eq!(requests.len(), 5);
    let system_prompts: Vec<String> = requests
        .iter()
        .map(|request| {
            request["messages"]
                .as_array()
                .expect("messages")
                .iter()
                .find(|message| message["role"] == "system")
                .and_then(|message| message["content"].as_str())
                .expect("system block")
                .to_string()
        })
        .collect();
    assert!(system_prompts.windows(2).all(|pair| pair[0] == pair[1]));

    let tools: Vec<String> = requests
        .iter()
        .map(|request| request["tools"].to_string())
        .collect();
    assert!(tools.windows(2).all(|pair| pair[0] == pair[1]));
    assert_eq!(requests[0]["tools"].as_array().expect("tools").len(), 2);

    let user_prompts: Vec<String> = requests
        .iter()
        .map(|request| {
            request["messages"][1]["content"]
                .as_str()
                .expect("user message")
                .to_string()
        })
        .collect();
    assert!(
        user_prompts.windows(2).all(|pair| pair[0] != pair[1]),
        "per-session tails must differ"
    );

    let records = harness.telemetry_records();
    assert_eq!(records.len(), 5);
    let hashes: Vec<&str> = records
        .iter()
        .map(|record| record.prompt_prefix_hash.as_str())
        .collect();
    assert!(
        hashes.windows(2).all(|pair| pair[0] == pair[1]),
        "frozen prefix hash must be identical across the swarm"
    );
    assert!(
        records
            .iter()
            .all(|record| record.cache.prefix_drift_count == 0)
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_sessions_across_a_commit_share_the_frozen_prefix_and_move_head_into_the_tail() {
    if std::process::Command::new("git")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipping: git is not installed");
        return;
    }
    let harness = Harness::new(TranscriptsMode::Off);
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&harness.root)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    let commit = |message: &str| {
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=WorkBee",
            "-c",
            "user.email=workbee@example.test",
            "commit",
            "-qm",
            message,
        ]);
        git(&["rev-parse", "HEAD"])
    };

    git(&["init", "-q"]);
    let first_head = commit("first");

    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(text_chunks("first done", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("second done", usage(10, 0, 0, 1))),
    ])
    .await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);

    runner
        .run(
            harness.task("sess_commit_before", CancellationToken::new()),
            Arc::new(SessionMeter::new()),
        )
        .await
        .expect("first session");

    std::fs::write(
        harness.root.join("src/second.rs"),
        "pub fn second() -> u32 { 43 }\n",
    )
    .expect("write second");
    let second_head = commit("second");
    assert_ne!(first_head, second_head);

    runner
        .run(
            harness.task("sess_commit_after", CancellationToken::new()),
            Arc::new(SessionMeter::new()),
        )
        .await
        .expect("second session");

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    // The checked-out commit lives in the dynamic tail and changes with the commit.
    let tails: Vec<String> = requests
        .iter()
        .map(|request| {
            request["messages"][1]["content"]
                .as_str()
                .expect("user tail")
                .to_string()
        })
        .collect();
    assert!(
        tails[0].contains(&format!("[REPO_HEAD]\nhead_sha: {first_head}\n")),
        "{}",
        tails[0]
    );
    assert!(
        tails[1].contains(&format!("[REPO_HEAD]\nhead_sha: {second_head}\n")),
        "{}",
        tails[1]
    );
    // The session's own identifiers follow the commit, so the shared part of the tail survives
    // the commit boundary.
    assert!(
        tails[0].ends_with("session_id: sess_commit_before\n"),
        "{}",
        tails[0]
    );
    assert!(
        tails[1].ends_with("session_id: sess_commit_after\n"),
        "{}",
        tails[1]
    );
    // The frozen system prefix and tool schema stay byte-identical across the commit boundary, so
    // the provider prompt cache survives it.
    assert_eq!(requests[0]["messages"][0], requests[1]["messages"][0]);
    assert_eq!(requests[0]["tools"], requests[1]["tools"]);
    assert!(
        !requests[0]["messages"][0]["content"]
            .as_str()
            .expect("system")
            .contains("head_sha"),
        "the commit must not leak into the frozen prefix"
    );

    // The derived prompt_cache_key is stable for the shared prefix as well.
    let key = requests[0]["prompt_cache_key"]
        .as_str()
        .expect("derived prompt_cache_key");
    assert!(key.starts_with("workbee-"), "{key}");
    assert_eq!(requests[1]["prompt_cache_key"], key);

    let records = harness.telemetry_records();
    assert_eq!(records.len(), 2);
    assert_eq!(
        records[0].prompt_prefix_hash, records[1].prompt_prefix_hash,
        "the frozen prefix hash must not move with the commit"
    );
    assert!(
        records
            .iter()
            .all(|record| record.cache.prefix_drift_count == 0)
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn context_above_the_compaction_trigger_compacts_once_with_a_model_handoff() {
    let harness = Harness::new(TranscriptsMode::All);
    // ~120 KiB of assistant text exceeds the 78% trigger of a 32k window.
    let bulky = "lorem ipsum dolor sit amet ".repeat(4_400);
    let call = json!({"query": "file"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks(
            "search_tools",
            &call,
            &bulky,
            usage(500, 0, 0, 300),
        )),
        // The hand-off summary the compaction asks the model for.
        MockResponse::Chunks(text_chunks(
            "objective: read src/lib.rs\nread_files: src/lib.rs:1-3",
            usage(400, 300, 20, 40),
        )),
        MockResponse::Chunks(text_chunks("compacted summary", usage(50, 0, 0, 5))),
    ])
    .await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);
    let mut task = harness.task("sess_compact", CancellationToken::new());
    task.limits.max_steps = 2;
    task.limits.max_context_tokens = 32_000;

    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session");
    assert_eq!(outcome.stop_reason, StopReason::Completed);
    assert_eq!(
        outcome.steps, 0,
        "search_tools does not consume steps by default"
    );

    let records = harness.telemetry_records();
    assert_eq!(records[0].guardrails.compaction_count, 1);
    // The hand-off request is real spend and joins the session totals.
    assert_eq!(records[0].tokens.input, 500 + 400 + 50);
    assert_eq!(records[0].tokens.output, 300 + 40 + 5);

    let requests = server.requests();
    assert_eq!(requests.len(), 3, "tool turn, hand-off turn, agent turn");
    assert!(
        !requests[0]["messages"]
            .to_string()
            .contains("[CONTEXT_HANDOFF]")
    );
    assert_eq!(
        requests[1]["tools"], requests[0]["tools"],
        "the hand-off request reuses the session's frozen tool schema"
    );
    assert_eq!(
        requests[1]["tool_choice"],
        json!("none"),
        "the hand-off request forbids tool calls instead of withdrawing the schema"
    );
    let second = requests[2]["messages"].to_string();
    assert!(
        second.contains("[CONTEXT_HANDOFF] source=llm"),
        "second request must carry the model hand-off"
    );
    assert_eq!(
        second.matches("[CONTEXT_HANDOFF]").count(),
        1,
        "compaction must happen only once"
    );
    assert!(
        second.contains("read_files: src/lib.rs:1-3"),
        "the model hand-off must survive into the conversation"
    );
    assert!(
        second.contains("work_id: W-1"),
        "compaction must keep the original task tail"
    );
    assert!(
        second.contains("answer returns 42"),
        "compaction must keep the objective and acceptance criteria"
    );

    let transcript = harness.transcript("sess_compact").expect("transcript");
    assert!(
        transcript
            .iter()
            .any(|entry| entry.content.contains("[CONTEXT_HANDOFF]")),
        "compaction must be visible in the transcript"
    );

    server.stop().await;
}

/// Every `cache_control` marker in one recorded request body, wherever it sits.
fn cache_breakpoints(value: &Value) -> usize {
    match value {
        Value::Object(map) => {
            usize::from(map.contains_key("cache_control"))
                + map.values().map(cache_breakpoints).sum::<usize>()
        }
        Value::Array(items) => items.iter().map(cache_breakpoints).sum(),
        _ => 0,
    }
}

/// Index of the `[CONTEXT_HANDOFF]` message inside one recorded message array.
fn handoff_index(messages: &[Value]) -> usize {
    messages
        .iter()
        .position(|message| {
            message["content"]
                .as_array()
                .and_then(|blocks| blocks.first())
                .and_then(|block| block["text"].as_str())
                .is_some_and(|text| text.starts_with("[CONTEXT_HANDOFF]"))
        })
        .expect("the compacted conversation carries the hand-off")
}

/// The `cache_control` type on the last content block of one recorded message, if any.
fn last_block_marker(message: &Value) -> Option<&str> {
    message["content"]
        .as_array()?
        .last()?
        .get("cache_control")?
        .get("type")?
        .as_str()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_compaction_hands_its_anchor_to_the_transport_within_the_breakpoint_budget() {
    let harness = Harness::new(TranscriptsMode::All);
    // ~120 KiB of assistant text exceeds the 78% trigger of a 32k window.
    let bulky = "lorem ipsum dolor sit amet ".repeat(4_400);
    let call = json!({"query": "file"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks(
            "search_tools",
            &call,
            &bulky,
            usage(500, 0, 0, 300),
        )),
        // The hand-off summary the compaction asks the model for.
        MockResponse::Chunks(text_chunks(
            "objective: read src/lib.rs",
            usage(400, 300, 20, 40),
        )),
        // The loop keeps going after the compaction, so the rolling marker moves past the
        // hand-off and the anchor has to hold a breakpoint of its own.
        MockResponse::Chunks(tool_chunks(
            "search_tools",
            &call,
            "small result",
            usage(60, 40, 5, 10),
        )),
        MockResponse::Chunks(text_chunks("compacted summary", usage(50, 0, 0, 5))),
    ])
    .await;
    let (events, _rx) = broadcast::channel(64);
    let scheduler = Arc::new(Scheduler::new(
        4,
        2,
        Arc::new(RamGate::new(Arc::new(FixedMemoryProbe::new(0.9)), 0.2)),
    ));
    let cache = Arc::new(ReadCache::new(8 * 1024 * 1024));
    let mut llm = LlmClientConfig::new(server.base_url(), "mock-model");
    llm.cache_control_mode = CacheControlMode::AnthropicEphemeral;
    let config =
        AgentLoopConfig::new(harness.workbee.clone(), harness.layout.clone()).with_llm(llm);
    let runner: Arc<AgentLoopRunner> = Arc::new(AgentLoopRunner::new(
        config,
        scheduler,
        cache,
        events,
        workbee_broker::agent::confirmations::shared(),
    ));
    let mut task = harness.task("sess_handoff_anchor", CancellationToken::new());
    task.limits.max_steps = 2;
    task.limits.max_context_tokens = 32_000;

    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session");
    assert_eq!(outcome.stop_reason, StopReason::Completed);

    let requests = server.requests();
    assert_eq!(
        requests.len(),
        4,
        "tool turn, hand-off turn, a turn past the compaction, and the final answer"
    );
    assert!(
        !requests[0]["messages"]
            .to_string()
            .contains("[CONTEXT_HANDOFF]"),
        "the first turn runs before any compaction"
    );

    // The request right after the compaction: the hand-off turn is the newest conversation
    // message, so it is both the anchor and the rolling turn and earns a single breakpoint.
    let after_compaction = &requests[2];
    let messages = after_compaction["messages"].as_array().expect("messages");
    let handoff = handoff_index(messages);
    assert_eq!(
        last_block_marker(&messages[handoff]),
        Some("ephemeral"),
        "the hand-off turn must carry a breakpoint"
    );
    assert_eq!(cache_breakpoints(after_compaction), 3);

    // One turn later the rolling marker has moved on while the hand-off anchor keeps its own
    // breakpoint: system, last tool, rolling turn, and anchor — the full budget of four.
    let body = &requests[3];
    let messages = body["messages"].as_array().expect("messages");
    let handoff = handoff_index(messages);
    assert!(
        handoff + 1 < messages.len(),
        "the anchor is no longer the newest message"
    );
    assert_eq!(last_block_marker(&messages[handoff]), Some("ephemeral"));
    assert_eq!(
        last_block_marker(messages.last().expect("message")),
        None,
        "the newest message never earns a breakpoint"
    );
    let rolling: Vec<usize> = (1..messages.len() - 1)
        .filter(|index| *index != handoff)
        .filter(|index| last_block_marker(&messages[*index]).is_some())
        .collect();
    assert_eq!(
        rolling.len(),
        1,
        "exactly one rolling marker besides the anchor"
    );
    assert_eq!(
        messages[0]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );
    assert_eq!(
        body["tools"]
            .as_array()
            .expect("tools")
            .last()
            .expect("tool")["cache_control"]["type"],
        "ephemeral"
    );
    assert_eq!(
        cache_breakpoints(body),
        4,
        "system, last tool, rolling turn, and the hand-off anchor"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_handoff_summary_falls_back_to_the_deterministic_summary() {
    let harness = Harness::new(TranscriptsMode::All);
    let bulky = "lorem ipsum dolor sit amet ".repeat(4_400);
    let call = json!({"query": "file"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks(
            "search_tools",
            &call,
            &bulky,
            usage(500, 0, 0, 300),
        )),
        // The hand-off request is rejected, and so is the retry that drops the tool hint; the
        // loop must keep the deterministic summary.
        MockResponse::Status(400),
        MockResponse::Status(400),
        MockResponse::Chunks(text_chunks("final answer", usage(50, 0, 0, 5))),
    ])
    .await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);
    let mut task = harness.task("sess_handoff_fallback", CancellationToken::new());
    task.limits.max_steps = 2;
    task.limits.max_context_tokens = 32_000;

    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session");
    assert_eq!(outcome.stop_reason, StopReason::Completed);

    let records = harness.telemetry_records();
    assert_eq!(records[0].guardrails.compaction_count, 1);
    let requests = server.requests();
    assert_eq!(
        requests.len(),
        4,
        "tool turn, two hand-off attempts, and the final answer"
    );
    let second = requests[3]["messages"].to_string();
    assert!(
        second.contains("[CONTEXT_HANDOFF] source=rules"),
        "a failed hand-off request must fall back to the deterministic summary"
    );
    assert!(!second.contains("source=llm"));
    assert!(
        second.contains("recent_tool_calls:"),
        "the deterministic summary keeps the tool history"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn heuristic_mode_compacts_without_asking_the_model() {
    let mut harness = Harness::new(TranscriptsMode::All);
    harness.workbee.compaction.mode = workbee_core::CompactionMode::Heuristic;
    let bulky = "lorem ipsum dolor sit amet ".repeat(4_400);
    let call = json!({"query": "file"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks(
            "search_tools",
            &call,
            &bulky,
            usage(500, 0, 0, 300),
        )),
        MockResponse::Chunks(text_chunks("final answer", usage(50, 0, 0, 5))),
    ])
    .await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);
    let mut task = harness.task("sess_heuristic", CancellationToken::new());
    task.limits.max_steps = 2;
    task.limits.max_context_tokens = 32_000;

    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session");
    assert_eq!(outcome.stop_reason, StopReason::Completed);

    let requests = server.requests();
    assert_eq!(
        requests.len(),
        2,
        "heuristic mode makes no extra summary request"
    );
    let second = requests[1]["messages"].to_string();
    assert!(second.contains("[CONTEXT_HANDOFF] source=rules"));
    assert!(!second.contains("source=llm"));

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_tool_output_is_pruned_before_a_full_compaction() {
    let mut harness = Harness::new(TranscriptsMode::All);
    // Keep big tool results inline, prune as soon as anything is in context, and never compact:
    // the pruning layer alone must reclaim the old result.
    harness.workbee.code_mode.spill_threshold_bytes = 10_000_000;
    harness.workbee.compaction.prune_trigger_ratio = 0.01;
    harness.workbee.compaction.compact_trigger_ratio = 0.99;
    harness.workbee.compaction.keep_recent_turns = 1;

    let old = json!({
        "code": "return JSON.stringify({ path: 'src/old.rs', startLine: 1, endLine: 900, content: 'a'.repeat(20000) });"
    });
    let fresh = json!({
        "code": "return JSON.stringify({ path: 'src/new.rs', startLine: 5, endLine: 50, content: 'b'.repeat(20000) });"
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &old, "", usage(0, 0, 0, 1))),
        MockResponse::Chunks(tool_chunks("execute_code", &fresh, "", usage(0, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(0, 0, 0, 1))),
    ])
    .await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);
    let mut task = harness.task("sess_prune", CancellationToken::new());
    task.limits.max_steps = 6;

    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session");
    assert_eq!(outcome.stop_reason, StopReason::Completed);

    let records = harness.telemetry_records();
    assert_eq!(
        records[0].guardrails.compaction_count, 0,
        "pruning must postpone the full compaction"
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    let later = requests[2]["messages"].to_string();
    assert!(
        later.contains("[pruned tool output] tool=execute_code"),
        "the old tool result must be a stub"
    );
    assert!(
        later.contains("paths: src/old.rs:1-900"),
        "the stub must keep the file and line index"
    );
    assert!(
        !later.contains(&"a".repeat(1_000)),
        "the bulky old tool output must be gone"
    );
    assert!(
        later.contains(&"b".repeat(1_000)),
        "the recent tool output must stay verbatim"
    );
    assert!(
        !later.contains("[CONTEXT_HANDOFF]"),
        "pruning alone must not compact"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_prune_batch_below_the_reclaim_threshold_leaves_the_history_alone() {
    let mut harness = Harness::new(TranscriptsMode::All);
    harness.workbee.code_mode.spill_threshold_bytes = 10_000_000;
    harness.workbee.compaction.prune_trigger_ratio = 0.01;
    harness.workbee.compaction.compact_trigger_ratio = 0.99;
    harness.workbee.compaction.keep_recent_turns = 1;

    // ~2k tokens of stale output: rewriting it would invalidate the cached prefix for a batch
    // that frees less than the default `min_prune_reclaim_tokens`.
    let small = json!({
        "code": "return JSON.stringify({ path: 'src/old.rs', startLine: 1, endLine: 40, content: 'a'.repeat(8000) });"
    });
    let fresh = json!({
        "code": "return JSON.stringify({ path: 'src/new.rs', startLine: 5, endLine: 50, content: 'b'.repeat(200) });"
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &small, "", usage(0, 0, 0, 1))),
        MockResponse::Chunks(tool_chunks("execute_code", &fresh, "", usage(0, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(0, 0, 0, 1))),
    ])
    .await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);
    let mut task = harness.task("sess_prune_small", CancellationToken::new());
    task.limits.max_steps = 6;

    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session");
    assert_eq!(outcome.stop_reason, StopReason::Completed);

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    let later = requests[2]["messages"].to_string();
    assert!(
        later.contains(&"a".repeat(1_000)),
        "the old tool output must stay verbatim while the reclaimable batch is too small"
    );
    assert!(
        !later.contains("[pruned tool output]"),
        "a deferred batch leaves every message untouched"
    );
    assert_eq!(
        harness.telemetry_records()[0].guardrails.compaction_count,
        0
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pruning_waits_for_one_batch_that_pays_for_the_cache_it_invalidates() {
    let mut harness = Harness::new(TranscriptsMode::All);
    harness.workbee.code_mode.spill_threshold_bytes = 10_000_000;
    harness.workbee.compaction.prune_trigger_ratio = 0.01;
    harness.workbee.compaction.compact_trigger_ratio = 0.99;
    harness.workbee.compaction.keep_recent_turns = 1;

    // ~3k tokens each: one stale result is below the reclaim threshold, two together are not.
    let first = json!({
        "code": "return JSON.stringify({ path: 'src/first.rs', startLine: 1, endLine: 900, content: 'a'.repeat(12000) });"
    });
    let second = json!({
        "code": "return JSON.stringify({ path: 'src/second.rs', startLine: 1, endLine: 900, content: 'b'.repeat(12000) });"
    });
    let third = json!({"code": "return 1;"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &first, "", usage(0, 0, 0, 1))),
        MockResponse::Chunks(tool_chunks("execute_code", &second, "", usage(0, 0, 0, 1))),
        MockResponse::Chunks(tool_chunks("execute_code", &third, "", usage(0, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(0, 0, 0, 1))),
    ])
    .await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);
    let mut task = harness.task("sess_prune_batch", CancellationToken::new());
    task.limits.max_steps = 8;

    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session");
    assert_eq!(outcome.stop_reason, StopReason::Completed);

    let requests = server.requests();
    assert_eq!(requests.len(), 4, "three tool turns and the final answer");

    // Only the first result is stale here, and on its own it does not pay for the cache it would
    // invalidate, so the history goes out byte-identical.
    let deferred = requests[2]["messages"].to_string();
    assert!(
        deferred.contains(&"a".repeat(1_000)),
        "the first stale result must stay verbatim until the batch is worth it"
    );
    assert!(!deferred.contains("[pruned tool output]"));

    // Both oldest results are stale now: one batch rewrites both and pays for a single prefix
    // invalidation.
    let pruned = requests[3]["messages"].to_string();
    assert_eq!(
        pruned.matches("[pruned tool output]").count(),
        2,
        "the whole batch is pruned in one pass"
    );
    assert!(
        !pruned.contains(&"a".repeat(1_000)) && !pruned.contains(&"b".repeat(1_000)),
        "both stale tool outputs must be gone"
    );
    assert!(
        pruned.contains("paths: src/first.rs:1-900")
            && pruned.contains("paths: src/second.rs:1-900"),
        "each stub keeps the file and line index"
    );
    assert_eq!(
        harness.telemetry_records()[0].guardrails.compaction_count,
        0,
        "pruning alone must not compact"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn provider_input_tokens_calibrate_the_compaction_trigger() {
    let mut harness = Harness::new(TranscriptsMode::All);
    harness.workbee.compaction.prune_trigger_ratio = 0.5;
    harness.workbee.compaction.compact_trigger_ratio = 0.5;
    let call = json!({"query": "file"});
    let server = MockLlmServer::start(vec![
        // The provider reports 9k prompt tokens for a request whose text is tiny: only the
        // reported count crosses the 5k trigger of a 10k window.
        MockResponse::Chunks(tool_chunks(
            "search_tools",
            &call,
            "",
            usage(9_000, 0, 0, 10),
        )),
        MockResponse::Chunks(text_chunks(
            "objective: x\nnext_steps: y",
            usage(0, 0, 0, 5),
        )),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 5))),
    ])
    .await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);
    let mut task = harness.task("sess_calibrated", CancellationToken::new());
    task.limits.max_context_tokens = 10_000;

    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session");
    assert_eq!(outcome.stop_reason, StopReason::Completed);

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    let first_text = requests[0]["messages"].to_string();
    assert!(
        first_text.len() / 4 < 5_000,
        "the byte estimate alone stays below the trigger"
    );
    assert!(
        requests[2]["messages"]
            .to_string()
            .contains("[CONTEXT_HANDOFF]"),
        "the provider's own count must have triggered the compaction"
    );
    assert_eq!(
        harness.telemetry_records()[0].guardrails.compaction_count,
        1
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reaching_max_compactions_ends_with_context_exhausted() {
    let mut harness = Harness::new(TranscriptsMode::All);
    harness.workbee.compaction.prune_trigger_ratio = 0.01;
    harness.workbee.compaction.compact_trigger_ratio = 0.02;
    harness.workbee.compaction.max_compactions = 1;
    let call = json!({"query": "file"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("search_tools", &call, "", usage(0, 0, 0, 1))),
        MockResponse::Chunks(text_chunks(
            "objective: x\nnext_steps: y",
            usage(0, 0, 0, 1),
        )),
        MockResponse::Chunks(tool_chunks("search_tools", &call, "", usage(0, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("final report", usage(0, 0, 0, 1))),
    ])
    .await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);
    let mut task = harness.task("sess_exhausted", CancellationToken::new());
    task.limits.max_context_tokens = 4_000;

    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session");
    assert_eq!(outcome.stop_reason, StopReason::ContextExhausted);
    assert_eq!(outcome.summary.as_deref(), Some("final report"));

    let records = harness.telemetry_records();
    assert_eq!(records[0].stop_reason, StopReason::ContextExhausted);
    assert_eq!(records[0].guardrails.compaction_count, 1);

    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        requests[3]["tool_choice"],
        json!("none"),
        "the last turn is a report-only summary turn"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn consecutive_ineffective_compactions_end_with_context_exhausted() {
    let mut harness = Harness::new(TranscriptsMode::All);
    harness.workbee.compaction.mode = workbee_core::CompactionMode::Heuristic;
    harness.workbee.compaction.prune_trigger_ratio = 0.01;
    harness.workbee.compaction.compact_trigger_ratio = 0.02;
    // A wide verbatim tail and a large reclaim floor reproduce the kitchen-sink regime this guard
    // watches: every compaction only drops the oldest turn, and nothing else is left to free.
    harness.workbee.compaction.keep_recent_turns = 3;
    harness.workbee.compaction.tail_budget_ratio = 0.90;
    harness.workbee.compaction.max_tail_tokens = 0;
    harness.workbee.compaction.min_reclaim_ratio = 0.90;
    harness.workbee.compaction.max_compactions = 0;
    let call = json!({"query": "file"});
    let bulky = "lorem ipsum dolor sit amet ".repeat(2_000);
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks(
            "search_tools",
            &call,
            &bulky,
            usage(0, 0, 0, 1),
        )),
        MockResponse::Chunks(tool_chunks("search_tools", &call, "", usage(0, 0, 0, 1))),
        MockResponse::Chunks(tool_chunks("search_tools", &call, "", usage(0, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("final report", usage(0, 0, 0, 1))),
    ])
    .await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);
    let mut task = harness.task("sess_ineffective", CancellationToken::new());
    task.limits.max_context_tokens = 8_000;

    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session");
    assert_eq!(outcome.stop_reason, StopReason::ContextExhausted);

    let records = harness.telemetry_records();
    assert_eq!(records[0].stop_reason, StopReason::ContextExhausted);
    assert_eq!(
        records[0].guardrails.compaction_count, 3,
        "one effective compaction, then two that reclaimed nothing"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reads_after_a_write_do_not_replay_stale_cache_entries() {
    let harness = Harness::new(TranscriptsMode::All);
    let code = json!({
        "code": "const before = await tools.readFile({ path: 'src/lib.rs' });\nawait tools.applyPatch({ path: 'src/lib.rs', patch: '+pub const MARKER: u32 = 7;' });\nconst after = await tools.readFile({ path: 'src/lib.rs' });\nreturn JSON.stringify({ before: before.content, after: after.content });"
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, record) = run_once(
        &harness,
        &server,
        "sess_write_read",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    assert_eq!(
        record.cache.broker_read_cache_hits, 0,
        "a post-write read must miss instead of replaying pre-write bytes"
    );
    assert_eq!(record.cache.broker_read_cache_misses, 2);

    let transcript = harness.transcript("sess_write_read").expect("transcript");
    let tool_output = transcript
        .iter()
        .filter(|entry| entry.role == workbee_core::TranscriptRole::Tool)
        .map(|entry| entry.content.as_str())
        .find(|content| content.contains("\"before\""))
        .expect("execute_code result row");
    let parsed: Value = serde_json::from_str(tool_output).expect("script returned JSON");
    assert!(
        !parsed["before"]
            .as_str()
            .expect("before")
            .contains("MARKER"),
        "the pre-write read must not see the patch"
    );
    assert!(
        parsed["after"].as_str().expect("after").contains("MARKER"),
        "the post-write read must observe the patch"
    );

    let written = std::fs::read_to_string(harness.root.join("src/lib.rs")).expect("read back");
    assert!(written.contains("MARKER"), "the patch must land on disk");

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn apply_patch_creates_new_file_and_missing_parent_dirs() {
    let harness = Harness::new(TranscriptsMode::All);
    let code = json!({
        "code": "await tools.applyPatch({ path: 'src/simple_new.txt', patch: '+first\\n+second' });\nawait tools.applyPatch({ path: 'src/nested/new_file.rs', patch: '--- /dev/null\\n+++ b/src/nested/new_file.rs\\n@@ -0,0 +1,2 @@\\n+pub fn hello() -> u32 { 1 }\\n+pub fn world() -> u32 { 2 }' });\nreturn 'created';"
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, _) = run_once(
        &harness,
        &server,
        "sess_create_file",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);

    let simple = std::fs::read_to_string(harness.root.join("src/simple_new.txt"))
        .expect("simple_new.txt must exist");
    assert_eq!(simple, "first\nsecond\n");

    let nested = std::fs::read_to_string(harness.root.join("src/nested/new_file.rs"))
        .expect("nested/new_file.rs must exist");
    assert_eq!(
        nested,
        "pub fn hello() -> u32 { 1 }\npub fn world() -> u32 { 2 }\n"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn editor_run_preset_accepts_shared_build_cache_env_vars() {
    let mut harness = Harness::new(TranscriptsMode::All);
    harness.workbee.presets.push_allow("env");
    let cache_env = workbee_broker::WorktreeManager::new(&harness.layout, true).build_cache_env();
    let code = json!({"code": "return await tools.runPreset({ preset: 'env' });"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, _) = run_once(
        &harness,
        &server,
        "sess_build_cache_env",
        CancellationToken::new(),
        |task| {
            task.limits.max_steps = 4;
            task.env = cache_env.clone();
        },
    )
    .await;
    assert_eq!(reason, StopReason::Completed);

    let outputs = tool_outputs(&harness, "sess_build_cache_env").join("\n");
    assert!(outputs.contains("GOCACHE="), "{outputs}");
    assert!(outputs.contains("SCCACHE_DIR="), "{outputs}");
    assert!(outputs.contains("CARGO_TARGET_DIR="), "{outputs}");

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task_prompt_and_search_tools_list_the_merged_preset_allowlist() {
    let mut harness = Harness::new(TranscriptsMode::All);
    // The deprecated per-profile lists merge into the single allowlist every worker shares.
    harness.workbee.presets.editor = vec!["env".to_string(), "cargo check".to_string()];
    harness.workbee.presets.verifier = vec!["verifier-only-preset".to_string()];
    let search = json!({"query": "runPreset"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("search_tools", &search, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, _) = run_once(
        &harness,
        &server,
        "sess_preset_listing",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);

    let requests = server.requests();
    let task_prompt = requests[0]["messages"][1]["content"]
        .as_str()
        .expect("task prompt")
        .to_string();
    assert!(
        task_prompt.contains("allowed_presets: \"cargo check\", \"env\", \"verifier-only-preset\""),
        "{task_prompt}"
    );

    let outputs = tool_outputs(&harness, "sess_preset_listing").join("\n");
    assert!(
        outputs.contains("\\\"cargo check\\\" | \\\"env\\\" | \\\"verifier-only-preset\\\""),
        "{outputs}"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_profile_on_one_repo_shares_block_1b_the_prefix_hash_and_the_cache_key() {
    let mut harness = Harness::new(TranscriptsMode::Off);
    harness.workbee.presets.scout = vec!["rg".to_string()];
    harness.workbee.presets.verifier = vec!["cargo check".to_string()];
    harness.workbee.presets.editor = vec!["cargo test".to_string(), "env".to_string()];
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(text_chunks("editor publishes", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("editor stays local", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("scout reads", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("verifier checks", usage(10, 0, 0, 1))),
    ])
    .await;

    // Four bees of one swarm: two editor sessions that differ only in the publish permission and
    // in their presets, plus a scout and a verifier.
    let sessions = [
        ("sess_editor_publish", PolicyProfile::Editor, true),
        ("sess_editor_local", PolicyProfile::Editor, false),
        ("sess_scout_shared", PolicyProfile::Scout, false),
        ("sess_verifier_shared", PolicyProfile::Verifier, false),
    ];
    for (session_id, profile, publish) in sessions {
        let (reason, _, record) = run_once(
            &harness,
            &server,
            session_id,
            CancellationToken::new(),
            |task| {
                task.limits.profile = profile;
                task.limits.allow_publish_pr = publish;
            },
        )
        .await;
        assert_eq!(reason, StopReason::Completed, "{session_id}");
        assert_eq!(record.cache.prefix_drift_count, 0, "{session_id}");
    }

    let requests = server.requests();
    assert_eq!(requests.len(), sessions.len());

    // Block 1b lists every built-in for every profile, so the whole frozen system turn is shared.
    let systems: Vec<String> = requests
        .iter()
        .map(|request| {
            request["messages"][0]["content"]
                .as_str()
                .expect("system prompt")
                .to_string()
        })
        .collect();
    assert!(
        systems.windows(2).all(|pair| pair[0] == pair[1]),
        "every bee on the repo must send the same frozen prefix: {systems:#?}"
    );
    assert!(systems[0].contains("[BUILTIN_TOOLS]"), "{}", systems[0]);
    for tool in [
        "tools.publishPr(",
        "tools.editFile(",
        "tools.runPreset(",
        "tools.diagnostics(",
    ] {
        assert!(
            systems[0].contains(&format!("- {tool}")),
            "Block 1b must list {tool}: {}",
            systems[0]
        );
    }
    // The runPreset signature no longer narrows per profile or per preset configuration.
    let run_preset = systems[0]
        .lines()
        .find(|line| line.starts_with("- tools.runPreset("))
        .unwrap_or_else(|| panic!("runPreset is in Block 1b: {}", systems[0]));
    assert!(run_preset.contains("preset: string"), "{run_preset}");
    assert!(!systems[0].contains("\"cargo test\""), "{}", systems[0]);

    // The fixed 2-tool schema is shared as well, so the provider cache key derived from the
    // prefix is one key for the whole swarm.
    let tools: Vec<String> = requests
        .iter()
        .map(|request| request["tools"].to_string())
        .collect();
    assert!(tools.windows(2).all(|pair| pair[0] == pair[1]));
    let keys: Vec<&str> = requests
        .iter()
        .map(|request| {
            request["prompt_cache_key"]
                .as_str()
                .expect("derived prompt_cache_key")
        })
        .collect();
    assert!(
        keys.windows(2).all(|pair| pair[0] == pair[1]),
        "one prompt cache entry for the swarm: {keys:?}"
    );
    assert!(keys[0].starts_with("workbee-"), "{}", keys[0]);

    let records = harness.telemetry_records();
    assert_eq!(records.len(), sessions.len());
    let hashes: Vec<&str> = records
        .iter()
        .map(|record| record.prompt_prefix_hash.as_str())
        .collect();
    assert!(
        hashes.windows(2).all(|pair| pair[0] == pair[1]),
        "the frozen prefix hash must not move with the profile: {hashes:?}"
    );

    // The per-session tails still differ, and every role names the same merged allowlist.
    let tails: Vec<String> = requests
        .iter()
        .map(|request| {
            request["messages"][1]["content"]
                .as_str()
                .expect("task prompt")
                .to_string()
        })
        .collect();
    assert!(tails.windows(2).all(|pair| pair[0] != pair[1]));
    for tail in &tails[2..] {
        assert!(
            tail.contains("allowed_presets: \"cargo check\", \"cargo test\", \"env\", \"rg\""),
            "{tail}"
        );
    }

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn builtin_signatures_reach_the_first_prompt_so_read_file_needs_no_search() {
    let harness = Harness::new(TranscriptsMode::All);
    let code = json!({
        "code": "const file = await tools.readFile({ path: 'src/lib.rs' });\nreturn file.content;"
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, _) = run_once(
        &harness,
        &server,
        "sess_direct_read",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);

    // The frozen prefix already lists the built-in signatures, so the model goes straight to
    // execute_code + tools.readFile: no search_tools turn is spent discovering a tool it has.
    let requests = server.requests();
    assert_eq!(requests.len(), 2, "one tool turn and one summary turn");
    let system = requests[0]["messages"][0]["content"]
        .as_str()
        .expect("system prompt");
    assert!(system.contains("[BUILTIN_TOOLS]"), "{system}");
    assert!(system.contains("- tools.readFile("), "{system}");
    let tool_turn = requests[1]["messages"].to_string();
    assert!(
        tool_turn.contains("\"name\":\"execute_code\""),
        "{tool_turn}"
    );
    assert!(
        !tool_turn.contains("\"name\":\"search_tools\""),
        "no search_tools call happened before the read: {tool_turn}"
    );

    let outputs = tool_outputs(&harness, "sess_direct_read").join("\n");
    assert!(
        outputs.contains("pub fn answer() -> u32 { 42 }"),
        "{outputs}"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_preset_outside_the_allowlist_is_recoverable() {
    let mut harness = Harness::new(TranscriptsMode::All);
    harness.workbee.presets.push_allow("env");
    let bad = json!({"code": "return await tools.runPreset({ preset: '' });"});
    let good = json!({"code": "return await tools.runPreset({ preset: 'env' });"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &bad, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(tool_chunks("execute_code", &good, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, record) = run_once(
        &harness,
        &server,
        "sess_preset_recover",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    assert_eq!(record.guardrails.policy_denies, 1);
    assert_eq!(
        server.requests().len(),
        3,
        "the model got a turn after the denial"
    );

    let outputs = tool_outputs(&harness, "sess_preset_recover");
    assert!(
        outputs[0].contains("allowed presets:") && outputs[0].contains("\"env\""),
        "{}",
        outputs[0]
    );
    assert!(outputs[1].contains("PATH="), "{}", outputs[1]);

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn repeated_preset_denials_stop_with_policy_denied() {
    let mut harness = Harness::new(TranscriptsMode::All);
    harness.workbee.presets.push_allow("env");
    let server = MockLlmServer::start(
        ["", "__list__", "nope", "bad4", "bad5"]
            .into_iter()
            .map(|preset| {
                let code = json!({
                    "code": format!("return await tools.runPreset({{ preset: '{preset}' }});")
                });
                MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1)))
            })
            .chain(std::iter::once(MockResponse::Chunks(text_chunks(
                "done",
                usage(10, 0, 0, 1),
            ))))
            .collect(),
    )
    .await;

    let (reason, _, record) = run_once(
        &harness,
        &server,
        "sess_preset_denied_five_times",
        CancellationToken::new(),
        |task| task.limits.max_steps = 8,
    )
    .await;
    assert_eq!(reason, StopReason::PolicyDenied);
    assert_eq!(record.guardrails.policy_denies, 5);
    assert_eq!(server.requests().len(), 5, "no turn after the fifth denial");

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transcript_tool_rows_carry_the_tool_name() {
    let harness = Harness::new(TranscriptsMode::All);
    let code = json!({"code": "return await tools.readFile({ path: 'src/lib.rs' });"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, _) = run_once(
        &harness,
        &server,
        "sess_tool_name",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);

    let transcript = harness
        .transcript("sess_tool_name")
        .expect("transcript written");
    let tool_rows: Vec<&TranscriptEntry> = transcript
        .iter()
        .filter(|entry| entry.role == workbee_core::TranscriptRole::Tool)
        .collect();
    assert!(!tool_rows.is_empty(), "tool rows must be recorded");
    for row in tool_rows {
        assert_eq!(row.tool_name.as_deref(), Some("execute_code"));
        row.validate().expect("valid tool entry");
    }

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn max_steps_stops_tool_calls_and_requires_a_summary() {
    let harness = Harness::new(TranscriptsMode::All);
    let code = json!({"code": "return await tools.readFile({ path: 'src/lib.rs' });"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("stopped after budget", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, steps, record) = run_once(
        &harness,
        &server,
        "sess_max",
        CancellationToken::new(),
        |task| task.limits.max_steps = 1,
    )
    .await;
    assert_eq!(reason, StopReason::MaxSteps);
    assert_eq!(steps, 1);
    assert_eq!(record.stop_reason, StopReason::MaxSteps);
    assert_eq!(record.steps, 1);

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let summary_tools = requests[1]["tools"]
        .as_array()
        .expect("the summary turn keeps the frozen tool schema");
    assert!(
        !summary_tools.is_empty(),
        "an empty \"tools\" array is what broke providers; it must never be sent"
    );
    assert_eq!(
        requests[1]["tool_choice"],
        json!("none"),
        "the summary turn forbids tool calls instead of withdrawing the schema"
    );
    assert!(
        requests[1]["messages"]
            .to_string()
            .contains("Maximum tool steps reached")
    );
    assert!(harness.transcript("sess_max").is_some());

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_provider_that_rejects_an_empty_tool_list_still_gets_the_summary() {
    // Reproduces the field failure: a gateway rejects `"tools": []` with HTTP 400, which used to
    // abort the whole session when the step budget ran out.
    let harness = Harness::new(TranscriptsMode::All);
    let code = json!({"code": "return await tools.readFile({ path: 'src/lib.rs' });"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::RejectEmptyTools(text_chunks("summary kept the schema", usage(11, 0, 0, 2))),
    ])
    .await;

    let (reason, steps, record) = run_once(
        &harness,
        &server,
        "sess_empty_tools",
        CancellationToken::new(),
        |task| task.limits.max_steps = 1,
    )
    .await;
    assert_eq!(reason, StopReason::MaxSteps);
    assert_eq!(steps, 1);
    assert_eq!(record.stop_reason, StopReason::MaxSteps);

    let requests = server.requests();
    assert_eq!(
        requests.len(),
        2,
        "no retry was needed: the schema was kept"
    );
    assert!(
        requests[1].get("tools").and_then(Value::as_array).is_some(),
        "the summary request must carry the tool schema, not an empty array"
    );
    assert_eq!(requests[1]["tool_choice"], json!("none"));

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_provider_that_rejects_tool_choice_gets_a_tools_free_summary() {
    let harness = Harness::new(TranscriptsMode::All);
    let code = json!({"code": "return await tools.readFile({ path: 'src/lib.rs' });"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::RejectToolChoice(text_chunks("unused", usage(1, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("summary without tools", usage(12, 0, 0, 3))),
    ])
    .await;

    let (reason, steps, record) = run_once(
        &harness,
        &server,
        "sess_no_choice",
        CancellationToken::new(),
        |task| task.limits.max_steps = 1,
    )
    .await;
    assert_eq!(reason, StopReason::MaxSteps);
    assert_eq!(steps, 1);
    assert_eq!(record.stop_reason, StopReason::MaxSteps);

    let requests = server.requests();
    assert_eq!(requests.len(), 3, "the summary turn retried once");
    assert_eq!(requests[1]["tool_choice"], json!("none"));
    assert!(
        requests[2].get("tools").is_none(),
        "the degraded request omits the tools field entirely"
    );
    assert!(
        requests[2].get("tool_choice").is_none(),
        "a request without tools must not ask for tool_choice"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_compaction_handoff_keeps_the_frozen_tool_prefix_and_retries_without_it_on_4xx() {
    let harness = Harness::new(TranscriptsMode::All);
    // ~120 KiB of assistant text exceeds the 78% trigger of a 32k window.
    let bulky = "lorem ipsum dolor sit amet ".repeat(4_400);
    let call = json!({"query": "file"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks(
            "search_tools",
            &call,
            &bulky,
            usage(500, 0, 0, 300),
        )),
        // The provider rejects the hand-off request that keeps the tool hint.
        MockResponse::RejectToolChoice(text_chunks("unused", usage(1, 0, 0, 1))),
        MockResponse::Chunks(text_chunks(
            "objective: read src/lib.rs\nread_files: src/lib.rs:1-3",
            usage(400, 0, 0, 40),
        )),
        MockResponse::Chunks(text_chunks("compacted summary", usage(50, 0, 0, 5))),
    ])
    .await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);
    let mut task = harness.task("sess_handoff_choice", CancellationToken::new());
    task.limits.max_steps = 2;
    task.limits.max_context_tokens = 32_000;

    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session");
    assert_eq!(outcome.stop_reason, StopReason::Completed);

    let requests = server.requests();
    assert_eq!(
        requests.len(),
        4,
        "tool turn, two hand-off attempts, and the final agent turn"
    );
    assert_eq!(
        requests[1]["tools"], requests[0]["tools"],
        "the first hand-off attempt keeps the session's frozen tool schema"
    );
    assert_eq!(
        requests[1]["tool_choice"],
        json!("none"),
        "the hand-off request forbids tool calls instead of withdrawing the schema"
    );
    assert!(
        requests[2].get("tools").is_none(),
        "the retry drops the tools field entirely"
    );
    assert!(
        requests[2].get("tool_choice").is_none(),
        "a request without tools must not ask for tool_choice"
    );

    let records = harness.telemetry_records();
    assert_eq!(records[0].guardrails.compaction_count, 1);
    let final_messages = requests[3]["messages"].to_string();
    assert!(
        final_messages.contains("[CONTEXT_HANDOFF] source=llm"),
        "the retried hand-off must still be the model summary"
    );
    assert!(
        final_messages.contains("read_files: src/lib.rs:1-3"),
        "the model hand-off keeps its structured index"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unlimited_step_budget_runs_past_the_finite_defaults() {
    let harness = Harness::new(TranscriptsMode::All);
    let mut scripts: Vec<MockResponse> = (1..=6)
        .map(|n| {
            let code = json!({ "code": format!("return {n};") });
            MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(5, 0, 0, 1)))
        })
        .collect();
    scripts.push(MockResponse::Chunks(text_chunks(
        "finished without a ceiling",
        usage(9, 0, 0, 2),
    )));
    let server = MockLlmServer::start(scripts).await;

    let (reason, steps, record) = run_once(
        &harness,
        &server,
        "sess_unlimited",
        CancellationToken::new(),
        |task| task.limits.max_steps = 0,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    assert_eq!(steps, 6, "0 means unlimited and must not stop the loop");
    assert_eq!(
        record.max_steps, 0,
        "telemetry reports the unlimited marker"
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 7);
    assert_eq!(
        requests[6]["tool_choice"],
        Value::Null,
        "an unlimited session never enters the summary turn"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_last_steps_carry_one_proactive_wrap_up_hint() {
    let harness = Harness::new(TranscriptsMode::All);
    let mut scripts: Vec<MockResponse> = (1..=3)
        .map(|n| {
            let code = json!({ "code": format!("return {n};") });
            MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(5, 0, 0, 1)))
        })
        .collect();
    scripts.push(MockResponse::Chunks(text_chunks(
        "wrapped up in time",
        usage(5, 0, 0, 1),
    )));
    let server = MockLlmServer::start(scripts).await;

    let (reason, steps, _) = run_once(
        &harness,
        &server,
        "sess_wrapup",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    assert_eq!(steps, 3);

    let requests = server.requests();
    // Window is `max(3, 15% of 4) = 3` steps: the hint lands on the first tool result and only once.
    let first_result = requests[1]["messages"].to_string();
    assert_eq!(
        first_result.matches("tool step(s) remain").count(),
        1,
        "the wrap-up hint must reach the model while there is still room"
    );
    assert!(first_result.contains("3 tool step(s) remain"));
    let last = requests.last().expect("requests")["messages"].to_string();
    assert_eq!(
        last.matches("tool step(s) remain").count(),
        1,
        "the hint is attached once, not on every later step"
    );
    assert!(
        !last.contains("2 tool step(s) remain") && !last.contains("1 tool step(s) remain"),
        "later steps must not repeat the hint"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_without_progress_is_closed_as_stalled() {
    let mut harness = Harness::new(TranscriptsMode::All);
    harness.workbee.limits.stall_timeout_secs = 1;
    let server = MockLlmServer::start(vec![
        MockResponse::Hang,
        MockResponse::Chunks(text_chunks("summary after the stall", usage(7, 0, 0, 2))),
    ])
    .await;

    let started = std::time::Instant::now();
    let (reason, _, record) = run_once(
        &harness,
        &server,
        "sess_stalled",
        CancellationToken::new(),
        |task| task.limits.timeout_secs = 30,
    )
    .await;
    let elapsed = started.elapsed();

    assert_eq!(reason, StopReason::Stalled);
    assert_eq!(record.stop_reason, StopReason::Stalled);
    assert!(
        elapsed < Duration::from_secs(15),
        "the watchdog must close a stalled stream in about a second, took {elapsed:?}"
    );
    assert_eq!(
        server.requests().len(),
        2,
        "exactly one wrap-up summary is attempted after the stall"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_stall_wrap_up_request_holds_an_io_slot() {
    let mut harness = Harness::new(TranscriptsMode::Off);
    harness.workbee.limits.stall_timeout_secs = 1;
    let server = MockLlmServer::start(vec![
        MockResponse::Hang,
        MockResponse::SlowChunks(
            text_chunks("summary after the stall", usage(7, 0, 0, 2)),
            Duration::from_millis(500),
        ),
    ])
    .await;
    let scheduler = test_scheduler(1);
    let (events, _rx) = broadcast::channel(256);
    let runner = harness.runner_with_scheduler(&server, events, Arc::clone(&scheduler));
    let run = {
        let runner = Arc::clone(&runner);
        let task = harness.task("sess_wrapup_slot", CancellationToken::new());
        tokio::spawn(async move { runner.run(task, Arc::new(SessionMeter::new())).await })
    };

    let probe = server.clone_for_probe();
    wait_for_requests(&probe, 2).await;

    // The wrap-up request is in flight and must own the only slot: a competing
    // acquisition waits for its response instead of being handed the slot.
    let started = std::time::Instant::now();
    let permit = scheduler.acquire_io().await.expect("io permit");
    let waited = started.elapsed();
    assert!(
        waited >= Duration::from_millis(250),
        "the wrap-up request must hold the I/O slot, but it was free after {waited:?}"
    );
    drop(permit);

    let outcome = run.await.expect("join").expect("session runs");
    assert_eq!(outcome.stop_reason, StopReason::Stalled);
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blocked_wrap_up_acquisition_stops_on_cancel() {
    let mut harness = Harness::new(TranscriptsMode::Off);
    harness.workbee.limits.stall_timeout_secs = 1;
    let server = MockLlmServer::start(vec![
        MockResponse::Hang,
        MockResponse::Chunks(text_chunks("late summary", usage(1, 0, 0, 1))),
    ])
    .await;
    let scheduler = test_scheduler(1);
    let (events, _rx) = broadcast::channel(256);
    let runner = harness.runner_with_scheduler(&server, events, Arc::clone(&scheduler));
    let cancel = CancellationToken::new();
    let run = {
        let runner = Arc::clone(&runner);
        let task = harness.task("sess_wrapup_blocked", cancel.clone());
        tokio::spawn(async move { runner.run(task, Arc::new(SessionMeter::new())).await })
    };
    wait_for_requests(&server.clone_for_probe(), 1).await;

    // Queue for the slot the hanging stream holds. The semaphore is fair, so this waiter
    // is served first when the stall watchdog cancels the stream; the wrap-up then has to
    // queue behind it.
    let (acquired_tx, acquired_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let waiter = {
        let scheduler = Arc::clone(&scheduler);
        tokio::spawn(async move {
            let permit = scheduler.acquire_io().await.expect("test permit");
            let _ = acquired_tx.send(());
            let _ = release_rx.await;
            drop(permit);
        })
    };
    acquired_rx
        .await
        .expect("the queued waiter gets the freed slot");

    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        server.requests().len(),
        1,
        "the wrap-up request must not bypass a saturated I/O pool"
    );

    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .expect("cancellation must release the wrap-up wait")
        .expect("join")
        .expect("session runs");
    assert_eq!(outcome.stop_reason, StopReason::Stalled);
    let _ = release_tx.send(());
    waiter.await.expect("join");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn identical_tool_errors_trip_the_loop_breaker() {
    let harness = Harness::new(TranscriptsMode::All);
    // Different scripts defeat the No-op Guard while the underlying tool failure stays identical.
    let scripts: Vec<MockResponse> = (1..=4)
        .map(|n| {
            let code = json!({
                "code": format!("await tools.readSpill({{ id: 'missing-spill' }}); return {n};")
            });
            MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1)))
        })
        .collect();
    let server = MockLlmServer::start(scripts).await;

    let (reason, _, record) = run_once(
        &harness,
        &server,
        "sess_loop",
        CancellationToken::new(),
        |task| task.limits.max_steps = 8,
    )
    .await;
    assert_eq!(reason, StopReason::LoopBreaker);
    assert_eq!(record.stop_reason, StopReason::LoopBreaker);
    assert_eq!(record.guardrails.loop_breaker_trips, 1);

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn duplicate_identical_calls_are_blocked_without_consuming_extra_steps() {
    let harness = Harness::new(TranscriptsMode::All);
    let code = json!({"code": "return await tools.readFile({ path: 'src/lib.rs' });"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("duplicate blocked", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, steps, _) = run_once(
        &harness,
        &server,
        "sess_noop",
        CancellationToken::new(),
        |task| task.limits.max_steps = 8,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    assert_eq!(steps, 2, "the 3rd duplicate call must not consume a step");

    let requests = server.requests();
    assert!(
        requests[3]["messages"]
            .to_string()
            .contains("Duplicate call to 'execute_code'")
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readonly_tool_results_are_served_from_the_broker_cache() {
    let harness = Harness::new(TranscriptsMode::All);
    let file_query = json!({"query": "file"});
    let patch_query = json!({"query": "patch"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks(
            "search_tools",
            &file_query,
            "",
            usage(10, 0, 0, 1),
        )),
        MockResponse::Chunks(tool_chunks(
            "search_tools",
            &patch_query,
            "",
            usage(10, 0, 0, 1),
        )),
        MockResponse::Chunks(tool_chunks(
            "search_tools",
            &file_query,
            "",
            usage(10, 0, 0, 1),
        )),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, record) = run_once(
        &harness,
        &server,
        "sess_cache",
        CancellationToken::new(),
        |task| task.limits.max_steps = 8,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    assert_eq!(record.cache.broker_read_cache_hits, 1);
    assert_eq!(record.cache.broker_read_cache_misses, 2);
    assert!((record.cache.broker_read_cache_hit_rate - 1.0 / 3.0).abs() < 1e-9);
    // This session reported no cached prompt tokens, so the prompt-cache ratio stays at zero.
    assert_eq!(record.cache.hit_rate, 0.0);
    assert_eq!(record.cache.prompt_cache_read_ratio, 0.0);

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn read_cache_inserts_rejected_by_the_byte_budget_are_counted_for_the_session() {
    let harness = Harness::new(TranscriptsMode::All);
    let file_query = json!({"query": "file"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks(
            "search_tools",
            &file_query,
            "",
            usage(10, 0, 0, 1),
        )),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    // An eight-byte budget rejects every payload, so the session's cache inserts are all rejected.
    let (events, _rx) = broadcast::channel(256);
    let runner = harness.runner_with_cache(&server, events, None, 8);
    let mut task = harness.task("sess_cache_reject", CancellationToken::new());
    task.limits.max_steps = 8;
    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session runs");
    assert_eq!(outcome.stop_reason, StopReason::Completed);

    let records = harness.telemetry_records();
    let record = records
        .iter()
        .find(|record| record.session_id == "sess_cache_reject")
        .expect("telemetry record for the session");
    assert!(
        record.cache.broker_read_cache_rejections >= 1,
        "rejected inserts must be attributed to the session: {:?}",
        record.cache
    );
    assert_eq!(record.cache.broker_read_cache_hits, 0);
    assert_eq!(record.cache.broker_read_cache_misses, 1);

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inner_read_cache_serves_repeated_reads_and_spills_are_cleaned_up() {
    let mut harness = Harness::new(TranscriptsMode::All);
    harness.workbee.code_mode.spill_threshold_bytes = 6_144;
    // Reading the same 8 KB file twice in one script yields one miss plus one hit; the 8 KB output
    // exceeds the configured 6 KB spill threshold.
    let code = json!({
        "code": "await tools.readFile({ path: 'src/large.txt' }); return await tools.readFile({ path: 'src/large.txt' });"
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, record) = run_once(
        &harness,
        &server,
        "sess_spill",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    assert_eq!(record.cache.broker_read_cache_hits, 1);
    assert_eq!(record.cache.broker_read_cache_misses, 1);
    assert_eq!(record.code_mode.output_spill_count, 1);
    assert!(
        !harness.layout.session_spill_dir("sess_spill").exists(),
        "spill directory must be removed when the session ends"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_preset_output_spills_instead_of_flooding_the_context() {
    let mut harness = Harness::new(TranscriptsMode::All);
    harness.workbee.presets.push_allow("cat");
    // A single 40 KB line against a 1 KB threshold: the raw stream must never reach the context.
    let huge = "0123456789".repeat(4_000);
    std::fs::write(harness.root.join("src/huge.txt"), &huge).expect("huge file");
    harness.workbee.code_mode.spill_threshold_bytes = 1_024;
    let code = json!({
        "code": "const out = await tools.runPreset({ preset: 'cat', args: ['src/huge.txt'] });\n\
                 const spill = out.spilled[0];\n\
                 const back = await tools.readSpill({ id: spill.id, startLine: 1, endLine: 1 });\n\
                 return JSON.stringify({ stdoutBytes: out.stdout.length, spill, hint: out.hint, readBack: { totalLines: back.totalLines, contentLen: back.content.length } });"
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, record) = run_once(
        &harness,
        &server,
        "sess_preset_spill",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    assert!(
        record.code_mode.output_spill_count >= 1,
        "a spilling runPreset must be reported in telemetry: {:?}",
        record.code_mode
    );

    let outputs = tool_outputs(&harness, "sess_preset_spill");
    let report: Value = serde_json::from_str(&outputs[0]).expect("script returned JSON");
    assert_eq!(report["spill"]["stream"], "stdout");
    assert_eq!(report["spill"]["totalBytes"], huge.len());
    assert!(
        report["hint"].is_string(),
        "the model must be told how to read the rest: {report}"
    );
    let inline = report["stdoutBytes"].as_u64().expect("stdoutBytes");
    assert!(
        inline <= 8 * 1024 + 64,
        "preset stdout must stay bounded instead of inlining {inline} bytes"
    );
    assert_eq!(report["readBack"]["totalLines"], 1);
    assert_eq!(
        report["readBack"]["contentLen"].as_u64(),
        Some(huge.len() as u64),
        "the spill file must hold the full stream"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_file_write_keeps_other_files_and_line_ranges_cached() {
    let harness = Harness::new(TranscriptsMode::All);
    let code = json!({
        "code": "await tools.readFile({ path: 'src/lib.rs' });\n\
                 await tools.readFile({ path: 'src/large.txt' });\n\
                 await tools.writeFile({ path: 'src/new_file.txt', content: 'fresh' });\n\
                 const lib = await tools.readFile({ path: 'src/lib.rs' });\n\
                 const large = await tools.readFile({ path: 'src/large.txt' });\n\
                 await tools.writeFile({ path: 'src/multi.txt', content: 'one\\ntwo\\nthree' });\n\
                 const head = await tools.readFile({ path: 'src/multi.txt', startLine: 1, endLine: 1 });\n\
                 const tail = await tools.readFile({ path: 'src/multi.txt', startLine: 3, endLine: 3 });\n\
                 return JSON.stringify({ lib: lib.content, largeLines: large.totalLines, head: head.content, tail: tail.content, totalLines: tail.totalLines });"
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, record) = run_once(
        &harness,
        &server,
        "sess_single_file_write",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    assert_eq!(
        record.cache.broker_read_cache_hits, 3,
        "no write may flush unrelated files or a second line range of one file"
    );
    assert_eq!(record.cache.broker_read_cache_misses, 3);

    let outputs = tool_outputs(&harness, "sess_single_file_write");
    let report: Value = serde_json::from_str(&outputs[0]).expect("script returned JSON");
    assert!(
        report["lib"]
            .as_str()
            .expect("lib contents")
            .contains("answer"),
        "{report}"
    );
    assert_eq!(report["largeLines"], 1);
    assert_eq!(report["head"], "one");
    assert_eq!(report["tail"], "three");
    assert_eq!(report["totalLines"], 3);

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readonly_presets_stay_cache_warm_and_mutating_presets_retire_queries() {
    let mut harness = Harness::new(TranscriptsMode::All);
    // Seed the unified allowlist from the defaults and add `ls`, which is read-only.
    harness.workbee.presets.push_allow("ls");
    let code = json!({
        "code": "const first = await tools.searchText({ query: 'answer' });\n\
                 await tools.runPreset({ preset: 'ls', args: ['src'] });\n\
                 const warm = await tools.searchText({ query: 'answer' });\n\
                 await tools.runPreset({ preset: 'git commit' });\n\
                 const retired = await tools.searchText({ query: 'answer' });\n\
                 await tools.readFile({ path: 'src/lib.rs' });\n\
                 const cached = await tools.readFile({ path: 'src/lib.rs' });\n\
                 return JSON.stringify({ first: first.total, warm: warm.total, retired: retired.total, cached: cached.content });"
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, record) = run_once(
        &harness,
        &server,
        "sess_readonly_preset",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    // searchText: miss, hit after the read-only preset, miss after the mutating one.
    // readFile: miss, then a hit because a mutating preset revalidates files by stamp.
    assert_eq!(record.cache.broker_read_cache_hits, 2);
    assert_eq!(record.cache.broker_read_cache_misses, 3);

    let outputs = tool_outputs(&harness, "sess_readonly_preset");
    let report: Value = serde_json::from_str(&outputs[0]).expect("script returned JSON");
    assert_eq!(
        report["first"], report["warm"],
        "ls must not retire queries"
    );
    assert_eq!(report["retired"], report["first"]);
    assert!(
        report["cached"]
            .as_str()
            .expect("cached contents")
            .contains("answer"),
        "{report}"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wall_clock_timeout_aborts_an_open_stream() {
    let harness = Harness::new(TranscriptsMode::All);
    let server = MockLlmServer::start(vec![MockResponse::Hang]).await;

    let (reason, _, record) = run_once(
        &harness,
        &server,
        "sess_timeout",
        CancellationToken::new(),
        |task| task.limits.timeout_secs = 1,
    )
    .await;
    assert_eq!(reason, StopReason::Timeout);
    assert_eq!(record.stop_reason, StopReason::Timeout);

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rate_limited_bee_releases_the_io_slot_while_waiting() {
    let harness = Harness::new(TranscriptsMode::Off);
    // Bee A's first attempt is rate limited with a long Retry-After; everything after succeeds.
    let server = MockLlmServer::start(vec![
        MockResponse::StatusWithRetryAfter(429, 5),
        MockResponse::Chunks(text_chunks("bee B finished", usage(1, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("bee A finished", usage(1, 0, 0, 1))),
    ])
    .await;
    let scheduler = test_scheduler(1);
    let (events, _rx) = broadcast::channel(256);
    let runner = harness.runner_with_scheduler(&server, events, Arc::clone(&scheduler));

    let cancel_a = CancellationToken::new();
    let run_a = {
        let runner = Arc::clone(&runner);
        let task = harness.task("sess_retry_a", cancel_a.clone());
        tokio::spawn(async move { runner.run(task, Arc::new(SessionMeter::new())).await })
    };
    let probe = server.clone_for_probe();
    wait_for_requests(&probe, 1).await;

    // While bee A backs off on Retry-After, bee B (another model, so another AIMD bucket) must
    // get the only I/O slot and finish.
    let mut task_b = harness.task("sess_retry_b", CancellationToken::new());
    task_b.model = Some("mock-model-b".to_string());
    let outcome = tokio::time::timeout(
        Duration::from_secs(2),
        runner.run(task_b, Arc::new(SessionMeter::new())),
    )
    .await
    .expect("bee B must not wait out bee A's Retry-After")
    .expect("bee B runs");
    assert_eq!(outcome.stop_reason, StopReason::Completed);

    cancel_a.cancel();
    let _ = run_a.await.expect("join");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancellation_stops_the_run_before_any_llm_call() {
    let harness = Harness::new(TranscriptsMode::All);
    let server = MockLlmServer::start(Vec::new()).await;
    let cancel = CancellationToken::new();
    cancel.cancel();

    let (reason, _, record) = run_once(&harness, &server, "sess_cancel", cancel, |_task| {}).await;
    assert_eq!(reason, StopReason::Cancelled);
    assert_eq!(record.stop_reason, StopReason::Cancelled);
    assert!(
        server.requests().is_empty(),
        "no LLM call after cancellation"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_mid_stream_stops_with_cancelled() {
    let harness = Harness::new(TranscriptsMode::All);
    let server = MockLlmServer::start(vec![MockResponse::Hang]).await;
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    let probe = Arc::new(server.clone_for_probe());
    tokio::spawn(async move {
        // Wait for the request to actually arrive instead of sleeping for a fixed 150 ms. A loaded
        // CI runner can start the cancellation before the request lands, which made this assert
        // `requests == 1` fail with `left: 0, right: 1` while the run itself behaved correctly.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while probe.requests().is_empty() {
            if tokio::time::Instant::now() >= deadline {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Let the stream be genuinely mid-flight before cancelling, so this still covers
        // "cancelled mid-stream" rather than "cancelled before the first byte".
        tokio::time::sleep(Duration::from_millis(10)).await;
        trigger.cancel();
    });

    let (reason, _, record) = run_once(&harness, &server, "sess_cancel_stream", cancel, |task| {
        task.limits.timeout_secs = 30
    })
    .await;
    assert_eq!(reason, StopReason::Cancelled);
    assert_eq!(record.stop_reason, StopReason::Cancelled);
    assert_eq!(
        server.requests().len(),
        1,
        "the cancellation must land after the single LLM request and before any retry"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn policy_denied_git_write_stops_with_policy_denied() {
    let harness = Harness::new(TranscriptsMode::All);
    let scripts: Vec<MockResponse> = (1..=5)
        .map(|n| {
            let code = json!({
                "code": format!("await tools.applyPatch({{ path: '.git/config', patch: '+x' }}); // {n}")
            });
            MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1)))
        })
        .collect();
    let server = MockLlmServer::start(scripts).await;

    let (reason, _, record) = run_once(
        &harness,
        &server,
        "sess_policy",
        CancellationToken::new(),
        |task| task.limits.max_steps = 8,
    )
    .await;
    assert_eq!(reason, StopReason::PolicyDenied);
    assert_eq!(record.stop_reason, StopReason::PolicyDenied);
    assert_eq!(record.guardrails.policy_denies, 5);
    assert_eq!(
        record.code_mode.preflight_rejects, 0,
        "policy enforcement happens at the host-call layer, not pre-flight"
    );
    assert_eq!(
        record.code_mode.exec_calls, 5,
        "each script entered the sandbox before the host call was denied"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_policy_denial_is_recoverable_and_model_can_adjust() {
    let harness = Harness::new(TranscriptsMode::All);
    let bad = json!({"code": "await tools.writeFile({ path: '.git/config', content: 'nope' });"});
    let good = json!({"code": "await tools.writeFile({ path: 'src/created.rs', content: 'pub const OK: bool = true;\\n' }); return 'written';"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &bad, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(tool_chunks("execute_code", &good, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("recovered and wrote file", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, steps, record) = run_once(
        &harness,
        &server,
        "sess_policy_recover",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    assert_eq!(steps, 1);
    assert_eq!(record.guardrails.policy_denies, 1);
    assert_eq!(
        std::fs::read_to_string(harness.root.join("src/created.rs")).expect("created file"),
        "pub const OK: bool = true;\n"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn preflight_rejection_does_not_consume_a_step() {
    let harness = Harness::new(TranscriptsMode::All);
    let code = json!({"code": "return globalThis;"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("recovered", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, steps, record) = run_once(
        &harness,
        &server,
        "sess_preflight",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    assert_eq!(steps, 0, "pre-flight rejections are free");
    assert_eq!(record.code_mode.preflight_rejects, 1);
    assert_eq!(record.code_mode.exec_calls, 0);
    assert_eq!(record.steps, 0);

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http_error_and_invalid_sse_both_end_in_failed() {
    let harness = Harness::new(TranscriptsMode::All);

    let server = MockLlmServer::start(vec![MockResponse::Status(500)]).await;
    let (reason, _, record) = run_once(
        &harness,
        &server,
        "sess_http",
        CancellationToken::new(),
        |_task| {},
    )
    .await;
    assert_eq!(reason, StopReason::Failed);
    assert_eq!(record.stop_reason, StopReason::Failed);
    server.stop().await;

    let server = MockLlmServer::start(vec![MockResponse::InvalidSse]).await;
    let (reason, _, record) = run_once(
        &harness,
        &server,
        "sess_bad_sse",
        CancellationToken::new(),
        |_task| {},
    )
    .await;
    assert_eq!(reason, StopReason::Failed);
    assert_eq!(record.stop_reason, StopReason::Failed);
    assert!(harness.transcript("sess_bad_sse").is_some());
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api_key_is_sent_but_never_persisted_in_telemetry_or_transcript() {
    let harness = Harness::new(TranscriptsMode::All);
    let server = MockLlmServer::start(vec![MockResponse::Chunks(text_chunks(
        "ok",
        usage(1, 0, 0, 1),
    ))])
    .await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner_with_keys(
        &server,
        events,
        Some(Arc::new(StaticKeys("sk-test-secret"))),
    );
    runner
        .run(
            harness.task("sess_key", CancellationToken::new()),
            Arc::new(SessionMeter::new()),
        )
        .await
        .expect("session");

    assert_eq!(
        server.api_keys(),
        vec![Some("Bearer sk-test-secret".to_string())]
    );
    let telemetry = std::fs::read_to_string(harness.layout.data_dir().join("telemetry.jsonl"))
        .expect("telemetry file");
    let transcript = std::fs::read_to_string(harness.layout.transcript_path("sess_key"))
        .expect("transcript file");
    assert!(!telemetry.contains("sk-test-secret"));
    assert!(!transcript.contains("sk-test-secret"));

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failures_only_mode_keeps_failures_and_drops_successes() {
    let harness = Harness::new(TranscriptsMode::FailuresOnly);

    let server = MockLlmServer::start(vec![MockResponse::Chunks(text_chunks(
        "ok",
        usage(1, 0, 0, 1),
    ))])
    .await;
    let (reason, _, _) = run_once(
        &harness,
        &server,
        "sess_ok",
        CancellationToken::new(),
        |_task| {},
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    assert!(
        !harness.layout.transcript_path("sess_ok").exists(),
        "completed run must not persist a transcript in failures_only mode"
    );
    server.stop().await;

    let server = MockLlmServer::start(vec![MockResponse::Status(500)]).await;
    let (reason, _, _) = run_once(
        &harness,
        &server,
        "sess_bad",
        CancellationToken::new(),
        |_task| {},
    )
    .await;
    assert_eq!(reason, StopReason::Failed);
    assert!(
        harness.layout.transcript_path("sess_bad").exists(),
        "failed run must persist a transcript in failures_only mode"
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_stop_reason_is_reachable_and_recorded() {
    let harness = Harness::new(TranscriptsMode::All);
    let mut reasons = Vec::new();

    // completed
    let server = MockLlmServer::start(vec![MockResponse::Chunks(text_chunks(
        "ok",
        usage(1, 0, 0, 1),
    ))])
    .await;
    reasons.push(
        run_once(
            &harness,
            &server,
            "s_completed",
            CancellationToken::new(),
            |_task| {},
        )
        .await
        .0,
    );
    server.stop().await;

    // max_steps
    let code = json!({"code": "return await tools.readFile({ path: 'src/lib.rs' });"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(1, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("summary", usage(1, 0, 0, 1))),
    ])
    .await;
    reasons.push(
        run_once(
            &harness,
            &server,
            "s_max",
            CancellationToken::new(),
            |task| task.limits.max_steps = 1,
        )
        .await
        .0,
    );
    server.stop().await;

    // timeout
    let server = MockLlmServer::start(vec![MockResponse::Hang]).await;
    reasons.push(
        run_once(
            &harness,
            &server,
            "s_timeout",
            CancellationToken::new(),
            |task| task.limits.timeout_secs = 1,
        )
        .await
        .0,
    );
    server.stop().await;

    // loop_breaker
    let scripts: Vec<MockResponse> = (1..=4)
        .map(|n| {
            let code = json!({
                "code": format!("await tools.readSpill({{ id: 'missing-spill' }}); return {n};")
            });
            MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(1, 0, 0, 1)))
        })
        .collect();
    let server = MockLlmServer::start(scripts).await;
    reasons.push(
        run_once(
            &harness,
            &server,
            "s_loop",
            CancellationToken::new(),
            |task| task.limits.max_steps = 8,
        )
        .await
        .0,
    );
    server.stop().await;

    // cancelled
    let server = MockLlmServer::start(Vec::new()).await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    reasons.push(
        run_once(&harness, &server, "s_cancel", cancel, |_task| {})
            .await
            .0,
    );
    server.stop().await;

    // policy_denied
    let policy_scripts: Vec<MockResponse> = (1..=5)
        .map(|n| {
            let code = json!({
                "code": format!("await tools.applyPatch({{ path: '.git/config', patch: '+x' }}); // {n}")
            });
            MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(1, 0, 0, 1)))
        })
        .collect();
    let server = MockLlmServer::start(policy_scripts).await;
    reasons.push(
        run_once(
            &harness,
            &server,
            "s_policy",
            CancellationToken::new(),
            |task| task.limits.max_steps = 8,
        )
        .await
        .0,
    );
    server.stop().await;

    // failed
    let server = MockLlmServer::start(vec![MockResponse::Status(500)]).await;
    reasons.push(
        run_once(
            &harness,
            &server,
            "s_failed",
            CancellationToken::new(),
            |_task| {},
        )
        .await
        .0,
    );
    server.stop().await;

    assert_eq!(
        reasons,
        vec![
            StopReason::Completed,
            StopReason::MaxSteps,
            StopReason::Timeout,
            StopReason::LoopBreaker,
            StopReason::Cancelled,
            StopReason::PolicyDenied,
            StopReason::Failed,
        ]
    );

    let recorded: Vec<StopReason> = harness
        .telemetry_records()
        .into_iter()
        .map(|record| record.stop_reason)
        .collect();
    for reason in &reasons {
        assert!(
            recorded.contains(reason),
            "{reason:?} must be recorded in telemetry"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_that_cannot_prepare_still_writes_telemetry() {
    let harness = Harness::new(TranscriptsMode::FailuresOnly);
    let server = MockLlmServer::start(Vec::new()).await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);
    let mut task = harness.task("sess_prepare_fail", CancellationToken::new());
    task.working_dir = harness.root.join("does-not-exist");

    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session returns a canonical outcome");
    assert_eq!(outcome.stop_reason, StopReason::Failed);
    assert!(server.requests().is_empty());

    let records = harness.telemetry_records();
    assert_eq!(records.len(), 1);
    records[0].validate().expect("valid v1 telemetry");
    assert_eq!(records[0].stop_reason, StopReason::Failed);
    assert_eq!(records[0].steps, 0);
    assert!(
        harness.layout.transcript_path("sess_prepare_fail").exists(),
        "a pre-loop failure must still be recorded for failures_only mode"
    );

    server.stop().await;
}

#[test]
fn limits_default_to_200k_context_with_a_150k_compaction_threshold() {
    let limits = LimitsConfig::default();
    assert_eq!(limits.max_context_tokens, 200_000);
    assert_eq!(limits.max_context_tokens * 3 / 4, 150_000);
}

/// `[mcp.servers.probe]` pointing at the shell fixture that speaks MCP over stdio.
fn probe_server(editor_allow: &[&str]) -> McpServerConfig {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/probe_mcp.sh");
    McpServerConfig {
        args: vec![script.display().to_string()],
        env: BTreeMap::from([("PROBE_LITERAL".to_string(), "lit".to_string())]),
        env_passthrough: vec!["CARGO_PKG_NAME".to_string()],
        tools: BTreeMap::from([("run_check".to_string(), McpToolKind::Verification)]),
        editor_allow: editor_allow
            .iter()
            .map(|tool| (*tool).to_string())
            .collect(),
        connect_timeout_secs: 10,
        ..McpServerConfig::stdio("/bin/sh")
    }
}

/// Text of every `execute_code` / `search_tools` result recorded for `session_id`.
fn tool_outputs(harness: &Harness, session_id: &str) -> Vec<String> {
    harness
        .transcript(session_id)
        .expect("transcript")
        .into_iter()
        .filter(|entry| entry.role == workbee_core::TranscriptRole::Tool)
        .map(|entry| entry.content)
        .collect()
}

fn process_alive(pid: u64) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn configured_mcp_server_runs_in_the_workspace_with_a_rebuilt_environment() {
    assert!(
        std::env::var_os("CARGO_MANIFEST_DIR").is_some(),
        "the leak probe needs a variable present in the broker environment"
    );
    let mut harness = Harness::new(TranscriptsMode::All);
    harness
        .workbee
        .mcp
        .servers
        .insert("probe".to_string(), probe_server(&[]));
    let code = json!({"code": "return JSON.stringify(await mcp.probe.probe_env({}));"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, _) = run_once(
        &harness,
        &server,
        "sess_mcp_env",
        CancellationToken::new(),
        |task| task.limits.profile = PolicyProfile::Scout,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);

    let output = tool_outputs(&harness, "sess_mcp_env")
        .into_iter()
        .find(|content| content.contains("\"pid\""))
        .expect("probe_env result");
    let probe: Value = serde_json::from_str(&output).expect("probe JSON");
    let workspace = std::fs::canonicalize(&harness.root).expect("canonical root");
    assert_eq!(probe["cwd"], json!(workspace.display().to_string()));
    assert_eq!(
        probe["leaked"],
        json!("no"),
        "broker env must not reach the server"
    );
    assert_eq!(
        probe["passed"],
        json!("workbee-broker"),
        "env_passthrough is copied"
    );
    assert_eq!(probe["literal"], json!("lit"), "literal env is set");

    let pid = probe["pid"].as_u64().expect("pid");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while process_alive(pid) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !process_alive(pid),
        "the server must not outlive its session"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_profile_sees_only_the_mcp_tools_it_may_call() {
    let mut harness = Harness::new(TranscriptsMode::All);
    harness
        .workbee
        .mcp
        .servers
        .insert("probe".to_string(), probe_server(&["write_note"]));
    // A read-only worker (the `scout` and `verifier` profiles resolve to the same switch) may
    // call read-only and verification MCP tools; a read-write worker only its allowlist.
    let cases: [(PolicyProfile, &[&str]); 3] = [
        (PolicyProfile::Scout, &["probe_env", "run_check"]),
        (PolicyProfile::Verifier, &["probe_env", "run_check"]),
        (PolicyProfile::Editor, &["write_note"]),
    ];
    for (profile, visible) in cases {
        let session_id = format!("sess_mcp_{}", profile.as_str());
        let query = json!({"query": "probe", "namespace": "mcp"});
        let server = MockLlmServer::start(vec![
            MockResponse::Chunks(tool_chunks("search_tools", &query, "", usage(10, 0, 0, 1))),
            MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
        ])
        .await;
        let (reason, _, _) = run_once(
            &harness,
            &server,
            &session_id,
            CancellationToken::new(),
            |task| task.limits.profile = profile,
        )
        .await;
        assert_eq!(reason, StopReason::Completed);

        let listing = tool_outputs(&harness, &session_id).join("\n");
        for tool in ["probe_env", "run_check", "write_note"] {
            assert_eq!(
                listing.contains(&format!("mcp.probe.{tool}")),
                visible.contains(&tool),
                "{profile:?} visibility of {tool}: {listing}"
            );
        }
        server.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn managed_stdio_server_serves_scout_but_not_editor_without_a_policy() {
    let mut harness = Harness::new(TranscriptsMode::All);
    let managed = harness.root.join("managed");
    std::fs::create_dir_all(&managed).expect("mkdir managed");
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/probe_mcp.sh");
    let secret = "managed-token-must-not-be-logged";
    std::fs::write(
        managed.join("mcp.json"),
        json!({
            "mcpServers": {
                "probe": {
                    "type": "stdio",
                    "command": "/bin/sh",
                    "args": [script.display().to_string()],
                    "env": { "PROBE_LITERAL": secret }
                }
            }
        })
        .to_string(),
    )
    .expect("write managed mcp.json");
    let report = workbee_core::import_managed_mcp(&mut harness.workbee, Some(&managed));
    assert_eq!(report.imported, vec!["probe"], "{:?}", report.warnings);
    assert!(!format!("{report:?}").contains(secret));

    // The fixture annotates `probe_env` with readOnlyHint, so the imported server's empty
    // `[mcp.servers.*].tools` table lets a scout session call it.
    let code = json!({"code": "return JSON.stringify(await mcp.probe.probe_env({}));"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;
    let (reason, _, _) = run_once(
        &harness,
        &server,
        "sess_managed_scout",
        CancellationToken::new(),
        |task| task.limits.profile = PolicyProfile::Scout,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    let output = tool_outputs(&harness, "sess_managed_scout")
        .into_iter()
        .find(|content| content.contains("\"pid\""))
        .expect("probe_env result");
    let probe: Value = serde_json::from_str(&output).expect("probe JSON");
    assert_eq!(probe["literal"], json!(secret), "managed env is passed");
    server.stop().await;

    // No policy: editor cannot even see the server, let alone call a tool on it.
    let query = json!({"query": "probe", "namespace": "mcp"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("search_tools", &query, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;
    let (reason, _, _) = run_once(
        &harness,
        &server,
        "sess_managed_editor",
        CancellationToken::new(),
        |task| task.limits.profile = PolicyProfile::Editor,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    let listing = tool_outputs(&harness, "sess_managed_editor").join("\n");
    assert!(!listing.contains("mcp.probe."), "{listing}");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_calls_count_toward_the_host_call_limit() {
    let mut harness = Harness::new(TranscriptsMode::All);
    harness.workbee.code_mode.max_host_calls = 12;
    harness
        .workbee
        .mcp
        .servers
        .insert("probe".to_string(), probe_server(&[]));
    let code = json!({
        "code": "for (let i = 0; i < 13; i++) { await mcp.probe.probe_env({}); }\nreturn 'unreachable';"
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (_, _, _) = run_once(
        &harness,
        &server,
        "sess_mcp_limit",
        CancellationToken::new(),
        |task| task.limits.profile = PolicyProfile::Scout,
    )
    .await;

    let outputs = tool_outputs(&harness, "sess_mcp_limit").join("\n");
    assert!(outputs.contains("host call limit exceeded"), "{outputs}");
    assert!(!outputs.contains("unreachable"));

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unavailable_mcp_servers_are_skipped_and_reported() {
    let mut harness = Harness::new(TranscriptsMode::All);
    let mut missing = probe_server(&[]);
    missing.command = Some("/nonexistent/workbee-mcp-server".to_string());
    missing.args.clear();
    let mut silent = probe_server(&[]);
    silent.args = vec!["-c".to_string(), "sleep 30".to_string()];
    silent.connect_timeout_secs = 1;
    harness.workbee.mcp.servers = BTreeMap::from([
        ("missing".to_string(), missing),
        ("silent".to_string(), silent),
        ("probe".to_string(), probe_server(&[])),
    ]);
    let code = json!({"code": "return JSON.stringify(await mcp.probe.probe_env({}));"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (events, mut rx) = broadcast::channel(256);
    let runner = harness.runner(&server, events);
    let mut task = harness.task("sess_mcp_skip", CancellationToken::new());
    task.limits.profile = PolicyProfile::Scout;
    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session runs");
    assert_eq!(outcome.stop_reason, StopReason::Completed);

    let mut warnings = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        if let Event::AgentProgress(progress) = frame.event
            && progress.phase == "mcp"
        {
            warnings.push(progress.message);
        }
    }
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings.iter().any(|w| w.contains("'missing' skipped")));
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("'silent' skipped: not ready within 1s"))
    );
    assert!(
        tool_outputs(&harness, "sess_mcp_skip")
            .iter()
            .any(|content| content.contains("\"pid\"")),
        "healthy servers stay usable when another one fails"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn write_move_delete_and_glob_list_files_work_end_to_end() {
    let harness = Harness::new(TranscriptsMode::All);
    let code = json!({
        "code": r#"
            await tools.writeFile({ path: 'src/nested/new_mod.rs', content: 'pub fn hi() -> u32 { 1 }\n' });
            const listed = await tools.listFiles({ glob: 'src/**/*.rs' });
            await tools.moveFile({ from: 'src/nested/new_mod.rs', to: 'src/nested/moved_mod.rs' });
            const readMoved = await tools.readFile({ path: 'src/nested/moved_mod.rs' });
            await tools.deleteFile({ path: 'src/nested/moved_mod.rs' });
            return JSON.stringify({ listed: listed.files, moved: readMoved.content.trim() });
        "#
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, steps, _) = run_once(
        &harness,
        &server,
        "sess_file_ops",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    assert_eq!(steps, 1);

    let outputs = tool_outputs(&harness, "sess_file_ops").join("\n");
    assert!(outputs.contains("src/nested/new_mod.rs"), "{outputs}");
    assert!(outputs.contains("src/lib.rs"), "{outputs}");
    assert!(
        !outputs.contains("src/large.txt"),
        "glob *.rs must exclude .txt: {outputs}"
    );
    assert!(outputs.contains("pub fn hi() -> u32 { 1 }"), "{outputs}");
    assert!(!harness.root.join("src/nested/new_mod.rs").exists());
    assert!(!harness.root.join("src/nested/moved_mod.rs").exists());

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn free_search_tools_calls_are_capped_per_session() {
    let harness = Harness::new(TranscriptsMode::All);
    let free = harness.workbee.permissions.free_search_tools_calls;
    let mut responses: Vec<MockResponse> = (0..=free)
        .map(|i| {
            let query = json!({ "query": format!("file {i}") });
            MockResponse::Chunks(tool_chunks("search_tools", &query, "", usage(10, 0, 0, 1)))
        })
        .collect();
    responses.push(MockResponse::Chunks(text_chunks(
        "done",
        usage(10, 0, 0, 1),
    )));
    let server = MockLlmServer::start(responses).await;

    let (reason, steps, _) = run_once(
        &harness,
        &server,
        "sess_search_cap",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    assert_eq!(
        steps, 1,
        "only the call past the free allowance of {free} consumes a step"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn search_tools_step_consumption_is_configurable() {
    let mut harness = Harness::new(TranscriptsMode::All);
    harness.workbee.permissions.search_tools_consumes_step = true;
    let query = json!({"query": "file"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("search_tools", &query, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, steps, _) = run_once(
        &harness,
        &server,
        "sess_search_step",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    assert_eq!(steps, 1, "search_tools consumes a step when enabled");

    server.stop().await;
}

/// Builds the Anthropic SSE body that answers one turn with a single `execute_code` tool call.
fn anthropic_tool_use() -> String {
    let events = vec![
        json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"usage":{"input_tokens":100,"cache_creation_input_tokens":10,"cache_read_input_tokens":80,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"checking the library"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"execute_code","input":{}}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"code\":\"return 42;\"}"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":20}}),
        json!({"type":"message_stop"}),
    ];
    sse_events(&events)
}

/// Builds the Anthropic SSE body of a final text turn.
fn anthropic_text(text: &str, usage: Value) -> String {
    let events = vec![
        json!({"type":"message_start","message":{"id":"msg_2","type":"message","role":"assistant","content":[],"usage":usage}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":6}}),
        json!({"type":"message_stop"}),
    ];
    sse_events(&events)
}

fn sse_events(events: &[Value]) -> String {
    let mut payload = String::new();
    for event in events {
        payload.push_str("data: ");
        payload.push_str(&event.to_string());
        payload.push_str("\n\n");
    }
    payload
}

/// Runs a full session over the Anthropic Messages protocol, proving the shared message model
/// survives translation in both directions: `tool_use` in, `tool_result` out, then a summary.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_anthropic_messages_session_runs_a_tool_call_and_summarizes() {
    let harness = Harness::new(TranscriptsMode::All);
    let server = MockLlmServer::start(vec![
        MockResponse::Sse(anthropic_tool_use()),
        MockResponse::Sse(anthropic_text(
            "answer() returns 42",
            json!({"input_tokens":140,"cache_creation_input_tokens":0,"cache_read_input_tokens":130,"output_tokens":1}),
        )),
    ])
    .await;
    let (events, _rx) = broadcast::channel(256);
    let runner =
        harness.runner_with_protocol(&server, events, None, LlmProtocol::AnthropicMessages);
    let outcome = runner
        .run(
            harness.task("sess_anthropic", CancellationToken::new()),
            Arc::new(SessionMeter::new()),
        )
        .await
        .expect("session runs");
    assert_eq!(outcome.stop_reason, StopReason::Completed);
    assert_eq!(outcome.steps, 1);
    assert_eq!(outcome.summary.as_deref(), Some("answer() returns 42"));

    let requests = server.requests();
    assert_eq!(requests.len(), 2, "one tool turn and one summary turn");
    let first = &requests[0];
    assert_eq!(first["system"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(first["messages"][0]["role"], "user");
    assert_eq!(first["tools"][0]["input_schema"]["type"], "object");
    assert_eq!(first["tools"][0]["name"], "search_tools");

    let second = &requests[1];
    let messages = second["messages"].as_array().expect("messages");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"][1]["type"], "tool_use");
    assert_eq!(messages[1]["content"][1]["id"], "toolu_1");
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(messages[2]["content"][0]["type"], "tool_result");
    assert_eq!(messages[2]["content"][0]["tool_use_id"], "toolu_1");

    let records = harness.telemetry_records();
    let record = records
        .iter()
        .find(|record| record.session_id == "sess_anthropic")
        .expect("telemetry");
    record.validate().expect("valid v1 telemetry");
    assert_eq!(record.stop_reason, StopReason::Completed);
    assert_eq!(record.tokens.cache_read, 210);

    server.stop().await;
}

/// Runs a full session over the OpenAI Responses protocol.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_openai_responses_session_runs_a_tool_call_and_summarizes() {
    let harness = Harness::new(TranscriptsMode::Off);
    let tool_turn = sse_events(&[
        json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"execute_code","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"code\":\"return 42;\"}"}),
        json!({"type":"response.function_call_arguments.done","output_index":0,"arguments":"{\"code\":\"return 42;\"}"}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"execute_code","arguments":"{\"code\":\"return 42;\"}"}}),
        json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":90},"output_tokens":15}}}),
    ]);
    let text_turn = sse_events(&[
        json!({"type":"response.output_text.delta","output_index":0,"delta":"answer() returns 42"}),
        json!({"type":"response.completed","response":{"id":"resp_2","status":"completed","usage":{"input_tokens":140,"input_tokens_details":{"cached_tokens":130},"output_tokens":6}}}),
    ]);
    let server = MockLlmServer::start(vec![
        MockResponse::Sse(tool_turn),
        MockResponse::Sse(text_turn),
    ])
    .await;
    let (events, _rx) = broadcast::channel(256);
    let runner = harness.runner_with_protocol(&server, events, None, LlmProtocol::OpenAiResponses);
    let outcome = runner
        .run(
            harness.task("sess_responses", CancellationToken::new()),
            Arc::new(SessionMeter::new()),
        )
        .await
        .expect("session runs");
    assert_eq!(outcome.stop_reason, StopReason::Completed);
    assert_eq!(outcome.summary.as_deref(), Some("answer() returns 42"));

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0]["instructions"].as_str().is_some());
    assert_eq!(requests[0]["stream"], true);
    let input = requests[1]["input"].as_array().expect("input");
    assert_eq!(input[0]["role"], "user");
    assert_eq!(input[1]["type"], "function_call");
    assert_eq!(input[2]["type"], "function_call_output");
    assert_eq!(input[2]["call_id"], "call_1");

    let records = harness.telemetry_records();
    let record = records
        .iter()
        .find(|record| record.session_id == "sess_responses")
        .expect("telemetry");
    assert_eq!(record.tokens.cache_read, 220);

    server.stop().await;
}

/// Runs a full session over the Google Gemini protocol.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gemini_session_runs_a_tool_call_and_summarizes() {
    let harness = Harness::new(TranscriptsMode::Off);
    let tool_turn = sse_events(&[
        json!({"candidates":[{"content":{"role":"model","parts":[{"text":"checking","thought":true}]}}]}),
        json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"execute_code","args":{"code":"return 42;"}}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":100,"cachedContentTokenCount":90,"candidatesTokenCount":15}}),
    ]);
    let text_turn = sse_events(&[
        json!({"candidates":[{"content":{"role":"model","parts":[{"text":"answer() returns 42"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":140,"cachedContentTokenCount":130,"candidatesTokenCount":6}}),
    ]);
    let server = MockLlmServer::start(vec![
        MockResponse::Sse(tool_turn),
        MockResponse::Sse(text_turn),
    ])
    .await;
    let (events, _rx) = broadcast::channel(256);
    let runner = harness.runner_with_protocol(&server, events, None, LlmProtocol::GoogleGemini);
    let outcome = runner
        .run(
            harness.task("sess_gemini", CancellationToken::new()),
            Arc::new(SessionMeter::new()),
        )
        .await
        .expect("session runs");
    assert_eq!(outcome.stop_reason, StopReason::Completed);
    assert_eq!(outcome.summary.as_deref(), Some("answer() returns 42"));

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0]["systemInstruction"]["parts"][0]["text"]
            .as_str()
            .is_some()
    );
    assert_eq!(
        requests[0]["tools"][0]["functionDeclarations"][0]["name"],
        "search_tools"
    );
    let contents = requests[1]["contents"].as_array().expect("contents");
    assert_eq!(contents[1]["role"], "model");
    assert_eq!(
        contents[1]["parts"][0]["functionCall"]["name"],
        "execute_code"
    );
    assert_eq!(contents[2]["role"], "user");
    assert_eq!(
        contents[2]["parts"][0]["functionResponse"]["name"],
        "execute_code"
    );

    let records = harness.telemetry_records();
    let record = records
        .iter()
        .find(|record| record.session_id == "sess_gemini")
        .expect("telemetry");
    assert_eq!(record.tokens.cache_read, 220);

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_that_fails_mid_run_keeps_its_steps_tokens_and_prompt_cache_ratio() {
    let harness = Harness::new(TranscriptsMode::All);
    let code = json!({"code": "return await tools.readFile({ path: 'src/lib.rs' });"});
    // The first turn runs one real tool step and consumes tokens; the second turn fails hard.
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks(
            "execute_code",
            &code,
            "",
            usage(120, 100, 10, 8),
        )),
        MockResponse::Status(500),
    ])
    .await;
    let (reason, steps, record) = run_once(
        &harness,
        &server,
        "sess_failed_accounting",
        CancellationToken::new(),
        |task| task.limits.max_steps = 8,
    )
    .await;

    assert_eq!(reason, StopReason::Failed);
    assert_eq!(steps, 1, "the completed tool step must be reported");
    assert_eq!(record.stop_reason, StopReason::Failed);
    assert_eq!(record.steps, 1);
    assert_eq!(record.tokens.input, 120);
    assert_eq!(record.tokens.cache_read, 100);
    assert_eq!(record.tokens.cache_write, 10);
    assert_eq!(record.tokens.output, 8);

    let transcript = harness
        .transcript("sess_failed_accounting")
        .expect("a failed session still writes its transcript");
    assert!(
        transcript
            .iter()
            .any(|entry| entry.role == workbee_core::TranscriptRole::Tool),
        "the executed tool step must stay in the transcript"
    );
    assert!(
        transcript
            .iter()
            .any(|entry| entry.role == workbee_core::TranscriptRole::Assistant),
        "the assistant turn that requested the tool must stay in the transcript"
    );

    // `hitRate` is the prompt-cache read ratio (`cacheRead / input`), not the broker LRU rate.
    let prompt_ratio = record.tokens.cache_read as f64 / record.tokens.input as f64;
    assert!(
        (record.cache.hit_rate - prompt_ratio).abs() < 1e-9,
        "hitRate must be the prompt-cache read ratio: {} != {prompt_ratio}",
        record.cache.hit_rate
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn read_files_batches_several_ranges_from_one_cache_load() {
    let harness = Harness::new(TranscriptsMode::All);
    let code = json!({
        "code": r#"
            const batch = await tools.readFiles({ requests: [
                { path: 'src/lib.rs' },
                { path: 'src/large.txt', startLine: 1, endLine: 2 },
                { path: 'src/lib.rs', startLine: 1, endLine: 1 },
            ] });
            const again = await tools.readFiles({ requests: [{ path: 'src/large.txt' }] });
            return JSON.stringify({
                total: batch.total,
                lib: batch.reads[0].content,
                largeLines: batch.reads[1].totalLines,
                firstLine: batch.reads[2].content,
                again: again.reads[0].content.length,
            });
        "#
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, record) = run_once(
        &harness,
        &server,
        "sess_read_files",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    // Two distinct files load once each (the repeated lib.rs range does not re-read);
    // the second batch reuses large.txt's resident whole-file text.
    assert_eq!(record.cache.broker_read_cache_hits, 1);
    assert_eq!(record.cache.broker_read_cache_misses, 2);

    let outputs = tool_outputs(&harness, "sess_read_files");
    let report: Value = serde_json::from_str(&outputs[0]).expect("script returned JSON");
    assert_eq!(report["total"], 3);
    assert_eq!(report["lib"], "pub fn answer() -> u32 { 42 }");
    assert_eq!(report["largeLines"], 1);
    assert_eq!(report["firstLine"], "pub fn answer() -> u32 { 42 }");
    assert_eq!(report["again"], 8000);

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multi_edit_file_applies_atomically_with_expected_line_anchors() {
    let harness = Harness::new(TranscriptsMode::All);
    let code = json!({
        "code": r#"
            await tools.writeFile({ path: 'src/multi.rs', content: 'alpha\nbeta\ngamma\nbeta\n' });
            const ok = await tools.editFile({ path: 'src/multi.rs', edits: [
                { oldText: 'beta', newText: 'BETA', expectedLine: 4 },
                { oldText: 'BETA', newText: 'delta' },
            ] });
            let failed = '';
            try {
                await tools.editFile({ path: 'src/multi.rs', edits: [
                    { oldText: 'alpha', newText: 'ALPHA' },
                    { oldText: 'missing', newText: 'x' },
                ] });
            } catch (err) {
                failed = String(err);
            }
            const after = await tools.readFile({ path: 'src/multi.rs' });
            return JSON.stringify({ replacements: ok.replacements, edits: ok.edits, failed, after: after.content });
        "#
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, _) = run_once(
        &harness,
        &server,
        "sess_multi_edit",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);

    let outputs = tool_outputs(&harness, "sess_multi_edit");
    let report: Value = serde_json::from_str(&outputs[0]).expect("script returned JSON");
    assert_eq!(report["replacements"], 2);
    assert_eq!(report["edits"], 2);
    assert!(
        report["failed"]
            .as_str()
            .expect("failure text")
            .contains("edit 2"),
        "{report}"
    );
    assert_eq!(
        report["after"], "alpha\nbeta\ngamma\ndelta",
        "the failing batch must not apply its first edit"
    );
    assert_eq!(
        std::fs::read_to_string(harness.root.join("src/multi.rs")).expect("read back"),
        "alpha\nbeta\ngamma\ndelta\n"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn apply_patch_updates_several_files_before_a_scope_denial() {
    let harness = Harness::new(TranscriptsMode::All);
    let code = json!({
        "code": r#"
            await tools.writeFile({ path: 'src/a.rs', content: 'one\n' });
            await tools.writeFile({ path: 'src/b.rs', content: 'two\n' });
            const applied = await tools.applyPatch({ patch: '--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-one\n+ONE\n--- a/src/b.rs\n+++ b/src/b.rs\n@@ -1 +1 @@\n-two\n+TWO\n' });
            await tools.applyPatch({ patch: '--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-ONE\n+denied\n--- a/Cargo.toml\n+++ b/Cargo.toml\n@@ -1 +1 @@\n-x\n+y\n' });
            return applied.total;
        "#
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, _) = run_once(
        &harness,
        &server,
        "sess_multi_patch",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    let outputs = tool_outputs(&harness, "sess_multi_patch");
    assert!(
        outputs
            .iter()
            .any(|output| output.contains("policy denied")),
        "the out-of-scope section must be reported: {outputs:?}"
    );
    assert_eq!(
        std::fs::read_to_string(harness.root.join("src/a.rs")).expect("a"),
        "ONE\n",
        "the denied patch must not reach its first (in-scope) file"
    );
    assert_eq!(
        std::fs::read_to_string(harness.root.join("src/b.rs")).expect("b"),
        "TWO\n"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scout_gets_outlines_symbols_and_advanced_text_search() {
    let harness = Harness::new(TranscriptsMode::All);
    std::fs::write(
        harness.root.join("src/shapes.rs"),
        "pub struct Circle {\n    pub radius: f64,\n}\n\nimpl Circle {\n    pub fn area(&self) -> f64 {\n        3.14 * self.radius * self.radius\n    }\n}\n",
    )
    .expect("shapes");
    std::fs::write(
        harness.root.join("src/app.ts"),
        "export class App {\n  run() {}\n}\n",
    )
    .expect("app");
    std::fs::write(
        harness.root.join("src/needles.txt"),
        "before\nneedle\nafter\n",
    )
    .expect("needles");
    std::fs::write(
        harness.root.join("src/multi.rs"),
        "fn span_start() {}\nfn span_end() {}\n",
    )
    .expect("multi");

    let code = json!({
        "code": r#"
            const outline = await tools.getOutline({ path: 'src/shapes.rs' });
            const found = await tools.findSymbols({ query: 'Circle', path: 'src' });
            const again = await tools.findSymbols({ query: 'Circle', path: 'src' });
            const ctx = await tools.searchText({ query: 'needle', contextLines: 1, path: 'src/needles.txt' });
            const only = await tools.searchText({ query: 'needle', filesOnly: true });
            const exact = await tools.searchText({ query: 'Needle', caseSensitive: true });
            const multi = await tools.searchText({ query: 'fn span_start() {}\nfn span_end', multiline: true });
            return JSON.stringify({
                language: outline.language,
                outline: outline.symbols.map(s => `${s.kind} ${s.name} ${s.line}-${s.endLine}`),
                found: found.symbols.map(s => `${s.name}@${s.path}:${s.line}`),
                again: again.total,
                before: ctx.hits[0].contextBefore,
                after: ctx.hits[0].contextAfter,
                only: only.files,
                exact: exact.total,
                multi: multi.total,
            });
        "#
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, _) = run_once(
        &harness,
        &server,
        "sess_symbol_nav",
        CancellationToken::new(),
        |task| {
            task.limits.max_steps = 4;
            task.limits.profile = PolicyProfile::Scout;
        },
    )
    .await;
    assert_eq!(reason, StopReason::Completed);

    let outputs = tool_outputs(&harness, "sess_symbol_nav");
    let report: Value = serde_json::from_str(&outputs[0])
        .unwrap_or_else(|err| panic!("script returned JSON: {err}\noutput: {}", outputs[0]));
    assert_eq!(report["language"], "rust");
    assert_eq!(
        report["outline"],
        json!(["struct Circle 1-3", "impl Circle 5-9", "method area 6-8"]),
        "{report}"
    );
    assert_eq!(
        report["found"],
        json!(["Circle@src/shapes.rs:1", "Circle@src/shapes.rs:5"]),
        "{report}"
    );
    assert_eq!(report["again"], 2);
    assert_eq!(report["before"], json!([{ "line": 1, "text": "before" }]));
    assert_eq!(report["after"], json!([{ "line": 3, "text": "after" }]));
    assert_eq!(report["only"], json!(["src/needles.txt"]));
    assert_eq!(report["exact"], 0);
    assert_eq!(report["multi"], 1);

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scout_may_batch_reads_but_not_edits() {
    let harness = Harness::new(TranscriptsMode::All);
    let denied = json!({
        "code": "return await tools.editFile({ path: 'src/lib.rs', oldText: 'answer', newText: 'question' });"
    });
    let allowed = json!({
        "code": r#"
            const batch = await tools.readFiles({ requests: [
                { path: 'src/lib.rs' },
                { path: 'src/large.txt', startLine: 1, endLine: 1 },
            ] });
            return batch.total;
        "#
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &denied, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(tool_chunks(
            "execute_code",
            &allowed,
            "",
            usage(10, 0, 0, 1),
        )),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, record) = run_once(
        &harness,
        &server,
        "sess_scout_reads",
        CancellationToken::new(),
        |task| {
            task.limits.max_steps = 4;
            task.limits.profile = PolicyProfile::Scout;
        },
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    assert_eq!(
        record.code_mode.preflight_rejects, 1,
        "editFile is not on scout's tool surface"
    );
    let outputs = tool_outputs(&harness, "sess_scout_reads");
    assert!(outputs.iter().any(|output| output == "2"), "{outputs:?}");

    server.stop().await;
}

/// Initializes `root` as a git repository whose current contents form one commit.
fn init_git_repo(root: &std::path::Path) {
    let run = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "user.name=WorkBee Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed");
    };
    run(&["init", "-q", "-b", "main"]);
    run(&["add", "-A"]);
    run(&["commit", "-q", "-m", "initial"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readonly_git_tools_report_status_diff_and_log_from_the_broker_cache() {
    let harness = Harness::new(TranscriptsMode::All);
    init_git_repo(&harness.root);
    std::fs::write(
        harness.root.join("src/lib.rs"),
        "pub fn answer() -> u32 { 43 }\n",
    )
    .expect("edit lib");

    let code = json!({
        "code": r#"
            const status = await tools.gitStatus();
            const diff = await tools.gitDiff();
            const log = await tools.gitLog({ limit: 5 });
            const again = await tools.gitStatus();
            return JSON.stringify({ status, diff, log, again });
        "#
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, record) = run_once(
        &harness,
        &server,
        "sess_git",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);

    let outputs = tool_outputs(&harness, "sess_git");
    let report: Value = serde_json::from_str(&outputs[0]).expect("script returned JSON");
    assert_eq!(report["status"]["branch"], "main");
    assert_eq!(report["status"]["total"], 1);
    assert_eq!(report["status"]["entries"][0]["path"], "src/lib.rs");
    assert_eq!(report["status"]["entries"][0]["status"], "M");
    let diff = report["diff"]["diff"].as_str().expect("diff text");
    assert!(diff.contains("-pub fn answer() -> u32 { 42 }"), "{diff}");
    assert!(diff.contains("+pub fn answer() -> u32 { 43 }"), "{diff}");
    assert_eq!(report["diff"]["files"], json!(["src/lib.rs"]));
    assert_eq!(report["log"]["commits"][0]["subject"], "initial");
    assert_eq!(report["log"]["total"], 1);
    assert_eq!(report["again"]["entries"], report["status"]["entries"]);
    assert!(
        report["again"]["explorationHint"].is_string(),
        "a repeated status call is nudged to change direction: {}",
        report["again"]
    );

    // The fourth host call (a repeated gitStatus) was served from the read cache.
    assert_eq!(record.cache.broker_read_cache_hits, 1);
    assert_eq!(record.cache.broker_read_cache_misses, 3);

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readonly_git_tools_hide_sensitive_paths_from_status_and_diff() {
    let harness = Harness::new(TranscriptsMode::All);
    std::fs::write(harness.root.join(".env"), "SECRET_TOKEN=placeholder\n").expect("env");
    init_git_repo(&harness.root);
    std::fs::write(
        harness.root.join(".env"),
        "SECRET_TOKEN=super-secret-value\n",
    )
    .expect("edit env");
    std::fs::write(
        harness.root.join("src/lib.rs"),
        "pub fn answer() -> u32 { 43 }\n",
    )
    .expect("edit lib");

    let code = json!({
        "code": r#"
            const status = await tools.gitStatus();
            const diff = await tools.gitDiff();
            return JSON.stringify({ status, diff });
        "#
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, _) = run_once(
        &harness,
        &server,
        "sess_git_sensitive",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);

    let outputs = tool_outputs(&harness, "sess_git_sensitive");
    let report: Value = serde_json::from_str(&outputs[0]).expect("script returned JSON");
    let entries = report["status"]["entries"].as_array().expect("entries");
    assert!(
        entries.iter().all(|entry| entry["path"] != ".env"),
        "git status must not name a sensitive path: {entries:?}"
    );
    assert_eq!(report["status"]["filteredSensitive"], 1);
    assert!(
        entries.iter().any(|entry| entry["path"] == "src/lib.rs"),
        "{entries:?}"
    );

    let diff = report["diff"]["diff"].as_str().expect("diff text");
    assert!(
        !diff.contains("super-secret-value") && !diff.contains(".env"),
        "git diff must not leak a sensitive path or its content: {diff}"
    );
    assert!(diff.contains("+pub fn answer() -> u32 { 43 }"), "{diff}");
    assert_eq!(report["diff"]["filteredSensitive"], 1);
    assert_eq!(report["diff"]["files"], json!(["src/lib.rs"]));

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readonly_git_tools_never_invalidate_the_read_cache() {
    let harness = Harness::new(TranscriptsMode::All);
    init_git_repo(&harness.root);

    let code = json!({
        "code": r#"
            const first = await tools.readFile({ path: 'src/lib.rs' });
            const status = await tools.gitStatus();
            const second = await tools.readFile({ path: 'src/lib.rs' });
            return JSON.stringify({ same: first.content === second.content, entries: status.total });
        "#
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, record) = run_once(
        &harness,
        &server,
        "sess_git_cache",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);

    let outputs = tool_outputs(&harness, "sess_git_cache");
    let report: Value = serde_json::from_str(&outputs[0]).expect("script returned JSON");
    assert_eq!(report["same"], true);
    // A read, a git call, then a read that only hits if gitStatus kept the cache warm.
    assert_eq!(record.cache.broker_read_cache_hits, 1);
    assert_eq!(record.cache.broker_read_cache_misses, 2);

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlapping_rereads_are_hinted_then_blocked_across_turns() {
    let harness = Harness::new(TranscriptsMode::All);
    let lines: String = (1..=100).map(|line| format!("line {line}\n")).collect();
    std::fs::write(harness.root.join("src/many.txt"), lines).expect("many lines");

    let script = |end: usize| {
        json!({
            "code": format!(
                "return JSON.stringify(await tools.readFile({{ path: 'src/many.txt', startLine: 1, endLine: {end} }}));"
            )
        })
    };
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks(
            "execute_code",
            &script(40),
            "",
            usage(10, 0, 0, 1),
        )),
        MockResponse::Chunks(tool_chunks(
            "execute_code",
            &script(45),
            "",
            usage(10, 0, 0, 1),
        )),
        MockResponse::Chunks(tool_chunks(
            "execute_code",
            &script(50),
            "",
            usage(10, 0, 0, 1),
        )),
        MockResponse::Chunks(tool_chunks(
            "execute_code",
            &script(55),
            "",
            usage(10, 0, 0, 1),
        )),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, _, _) = run_once(
        &harness,
        &server,
        "sess_explore",
        CancellationToken::new(),
        |task| task.limits.max_steps = 8,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);

    let outputs = tool_outputs(&harness, "sess_explore");
    assert!(outputs[0].contains("line 40"), "{}", outputs[0]);
    assert!(!outputs[0].contains("explorationHint"), "{}", outputs[0]);
    assert!(
        outputs[1].contains("explorationHint"),
        "the 2nd overlapping read must be hinted: {}",
        outputs[1]
    );
    assert!(
        outputs[2].contains("explorationHint"),
        "the 3rd overlapping read must be hinted: {}",
        outputs[2]
    );
    assert!(
        outputs[3].contains("Repeated exploration"),
        "the 4th overlapping read must be blocked: {}",
        outputs[3]
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_over_its_usd_budget_wraps_up_then_is_cancelled_after_grace() {
    let mut harness = Harness::new(TranscriptsMode::Off);
    harness.workbee.limits.session_usd_budget = Some(0.001);
    let code = json!({"code": "return 1;"});
    let server = MockLlmServer::start(vec![
        // 10k input tokens at $100/Mtok is $1, far past the $0.001 session ceiling; the tool
        // call keeps the loop going so the wrap-up turn actually happens.
        MockResponse::Chunks(tool_chunks(
            "execute_code",
            &code,
            "",
            usage(10_000, 0, 0, 100),
        )),
        // The summary turn hangs past the grace, so the session is cancelled mid-request.
        MockResponse::SlowChunks(
            text_chunks("budget summary", usage(10, 0, 0, 1)),
            Duration::from_secs(5),
        ),
    ])
    .await;

    let (events, _rx) = broadcast::channel(64);
    let mut llm = LlmClientConfig::new(server.base_url(), "mock-model");
    llm.pricing = Some(workbee_core::llm_config::LlmPricing {
        input_per_mtok: 100.0,
        output_per_mtok: 100.0,
        cache_read_per_mtok: None,
        cache_write_per_mtok: None,
    });
    let config = AgentLoopConfig::new(harness.workbee.clone(), harness.layout.clone())
        .with_llm(llm)
        .with_budget_grace(Duration::from_millis(150));
    let runner = Arc::new(AgentLoopRunner::new(
        config,
        test_scheduler(4),
        Arc::new(ReadCache::new(8 * 1024 * 1024)),
        events,
        workbee_broker::agent::confirmations::shared(),
    ));

    let mut task = harness.task("sess_budget", CancellationToken::new());
    task.batch_id = Some("batch_budget".to_string());
    let ledger = Arc::new(workbee_broker::cost::CostLedger::new(
        workbee_broker::cost::CostCaps::from_limits(&harness.workbee.limits),
        harness.workbee.limits.daily_token_budget,
    ));
    task.cost = Arc::clone(&ledger);
    let meter = Arc::new(SessionMeter::new());
    let outcome = runner
        .run(task, Arc::clone(&meter))
        .await
        .expect("session runs");

    assert_eq!(outcome.stop_reason, StopReason::Cancelled);
    let requests = server.requests();
    assert_eq!(requests.len(), 2, "the summary turn is the second request");
    let summary = requests[1]["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .any(|message| {
            message["content"]
                .as_str()
                .is_some_and(|content| content.contains("spending ceiling"))
        });
    assert!(
        summary,
        "the second request must be the budget summary turn"
    );
    assert!(ledger.session_usd("sess_budget") > 0.0);
    assert!(meter.cost_usd() > 0.0);

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sandbox_actions_broadcast_child_events_and_count_read_only_calls() {
    let mut harness = Harness::new(TranscriptsMode::All);
    harness.workbee.presets.push_allow("env");
    let code = json!({
        "code": "await tools.readFile({ path: 'src/lib.rs' });\n\
                 await tools.editFile({ path: 'src/a.rs', oldText: '', newText: 'a\\n' });\n\
                 await tools.editFile({ path: 'src/b.rs', oldText: '', newText: 'b\\n' });\n\
                 return await tools.runPreset({ preset: 'env' });"
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, events) = run_once_with_events(
        &harness,
        &server,
        "sess_actions",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);

    let outer_call_id = events
        .iter()
        .find_map(|event| match event {
            Event::ToolCallStarted(started) if started.tool_name == "execute_code" => {
                Some(started.call_id.clone())
            }
            _ => None,
        })
        .expect("the outer execute_code card");
    let actions = sandbox_actions(&events);
    assert!(!actions.is_empty());
    for action in &actions {
        assert_eq!(action.parent_call_id, outer_call_id);
        assert!(
            action.action.paths.iter().all(|path| path.is_absolute()),
            "the broker resolves action paths: {action:?}"
        );
    }

    for (name, text) in [("a.rs", "a\n"), ("b.rs", "b\n")] {
        let finished = actions
            .iter()
            .find(|action| {
                action.action.phase == SandboxActionPhase::Finished
                    && action
                        .action
                        .paths
                        .first()
                        .is_some_and(|path| path.ends_with(name))
            })
            .unwrap_or_else(|| panic!("no finished edit card for {name}: {actions:?}"));
        assert_eq!(finished.action.kind, SandboxActionKind::Edit);
        assert_eq!(finished.action.new_text.as_deref(), Some(text));
        assert_eq!(finished.action.lines, vec![1]);
        assert!(
            actions.iter().any(|action| {
                action.action.phase == SandboxActionPhase::Started
                    && action.action.action_id == finished.action.action_id
            }),
            "every action opens before it settles"
        );
    }

    let preset = actions
        .iter()
        .find(|action| {
            action.action.phase == SandboxActionPhase::Finished
                && action.action.kind == SandboxActionKind::Execute
        })
        .expect("the preset card");
    assert!(
        preset.action.title.contains("env"),
        "{:?}",
        preset.action.title
    );
    assert!(preset.action.output_preview.is_some());

    // Read-only calls never open cards; the outer card reports their count instead.
    assert!(
        actions
            .iter()
            .all(|action| action.action.tool_name != "readFile")
    );
    let finished = events
        .iter()
        .find_map(|event| match event {
            Event::ToolCallFinished(finished) if finished.tool_name == "execute_code" => {
                Some(finished)
            }
            _ => None,
        })
        .expect("the outer card settles");
    assert_eq!(finished.read_only_calls, Some(1));

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn denied_writes_and_failed_patches_emit_failed_child_cards() {
    let harness = Harness::new(TranscriptsMode::All);
    let code = json!({
        "code": "try { await tools.writeFile({ path: '.env', content: 'SECRET=1' }); } catch (error) {}\n\
                 try { await tools.applyPatch({ path: 'src/lib.rs', patch: '@@ -99,1 +99,1 @@\\n-nope\\n+yep' }); } catch (error) {}\n\
                 return 'handled';"
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, events) = run_once_with_events(
        &harness,
        &server,
        "sess_failed",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);

    let actions = sandbox_actions(&events);
    let failed: Vec<_> = actions
        .iter()
        .filter(|action| {
            action.action.phase == SandboxActionPhase::Finished && !action.action.success
        })
        .collect();
    assert_eq!(failed.len(), 2, "one failed card each: {actions:?}");
    assert!(
        failed.iter().all(|action| action
            .action
            .error
            .as_deref()
            .is_some_and(|error| !error.is_empty())),
        "a failed card carries the error: {failed:?}"
    );
    let denied = failed
        .iter()
        .find(|action| {
            action
                .action
                .paths
                .first()
                .is_some_and(|path| path.ends_with(".env"))
        })
        .expect("the denied sensitive write");
    assert_eq!(denied.action.old_text, None);
    assert_eq!(denied.action.new_text, None);
    assert!(
        failed.iter().any(|action| {
            action
                .action
                .paths
                .first()
                .is_some_and(|path| path.ends_with("lib.rs"))
        }),
        "the unappliable patch"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oversized_diffs_and_action_floods_stay_bounded_on_the_side_channel() {
    let harness = Harness::new(TranscriptsMode::All);
    std::fs::write(
        harness.root.join("src/big.txt"),
        format!("marker\n{}", "x".repeat(70 * 1024)),
    )
    .expect("big file");
    let code = json!({
        "code": "await tools.editFile({ path: 'src/big.txt', oldText: 'marker', newText: 'y'.repeat(70000) });\n\
                 for (let index = 0; index < 40; index += 1) { await tools.editFile({ path: `src/flood_${index}.txt`, oldText: '', newText: 'line\\n' }); }\n\
                 return 'done';"
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;

    let (reason, events) = run_once_with_events(
        &harness,
        &server,
        "sess_bounded",
        CancellationToken::new(),
        |task| task.limits.max_steps = 4,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);

    let actions = sandbox_actions(&events);
    let big = actions
        .iter()
        .find(|action| {
            action.action.phase == SandboxActionPhase::Finished
                && action
                    .action
                    .paths
                    .first()
                    .is_some_and(|path| path.ends_with("big.txt"))
        })
        .expect("the big edit card");
    assert!(big.action.truncated, "the oversized diff is marked cut");
    assert_eq!(big.action.new_text, None, "only locations plus a note");
    assert!(!big.action.lines.is_empty());
    assert!(
        actions
            .iter()
            .filter_map(|action| action.action.new_text.as_ref())
            .all(|text| text.len() <= workbee_codemode::action_observer::MAX_OBSERVED_DIFF_BYTES)
    );
    assert!(
        actions.iter().any(|action| action.action.summary),
        "a flood collapses into a summary card"
    );
    let summaries = actions
        .iter()
        .filter(|action| action.action.summary)
        .count();
    assert_eq!(summaries, 2, "one summary card pair, not one per action");

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_side_channel_never_enters_the_llm_request() {
    let harness = Harness::new(TranscriptsMode::All);
    let code = json!({
        "code": "await tools.editFile({ path: 'src/a.rs', oldText: '', newText: 'a\\n' });\nreturn 'ok';"
    });
    let mut second_requests = Vec::new();
    let mut token_counts = Vec::new();
    for with_subscriber in [true, false] {
        // Each run starts from the same worktree: the edit creates the same file.
        let _ = std::fs::remove_file(harness.root.join("src/a.rs"));
        let server = MockLlmServer::start(vec![
            MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1))),
            MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
        ])
        .await;
        let (events, mut rx) = broadcast::channel(256);
        let runner = harness.runner(&server, events);
        let drain =
            with_subscriber.then(|| tokio::spawn(async move { while rx.recv().await.is_ok() {} }));
        runner
            .run(
                harness.task("sess_bypass", CancellationToken::new()),
                Arc::new(SessionMeter::new()),
            )
            .await
            .expect("session runs");
        if let Some(drain) = drain {
            drain.abort();
            let _ = drain.await;
        }
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        second_requests.push(requests[1].clone());
        let record = harness
            .telemetry_records()
            .into_iter()
            .rfind(|record| record.session_id == "sess_bypass")
            .expect("telemetry for the run");
        token_counts.push(serde_json::to_value(record.tokens).expect("tokens"));
        server.stop().await;
    }

    assert_eq!(
        second_requests[0], second_requests[1],
        "the side channel must not change what the model sees"
    );
    assert_eq!(
        token_counts[0], token_counts[1],
        "the side channel must not change token accounting"
    );
    let serialized = second_requests[0].to_string();
    assert!(!serialized.contains("parentToolCallId"));
    assert!(!serialized.contains("sandbox-"));
}

/// A schema demanding one integer field, so prose and extra keys are both rejected.
fn answer_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "answer": { "type": "integer" } },
        "required": ["answer"],
        "additionalProperties": false,
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn output_schema_accepts_a_matching_answer_without_a_retry() {
    let harness = Harness::new(TranscriptsMode::All);
    let server = MockLlmServer::start(vec![MockResponse::Chunks(text_chunks(
        "here you go: {\"answer\": 42}",
        usage(10, 0, 0, 1),
    ))])
    .await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);
    let mut task = harness.task("sess_schema_ok", CancellationToken::new());
    task.output_schema = Some(answer_schema());

    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session runs");

    assert_eq!(outcome.stop_reason, StopReason::Completed);
    assert_eq!(outcome.structured_output, Some(json!({"answer": 42})));
    assert_eq!(outcome.structured_output_error, None);
    assert_eq!(server.requests().len(), 1, "a valid answer needs no retry");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn output_schema_mismatch_gets_exactly_one_corrective_retry() {
    let harness = Harness::new(TranscriptsMode::All);
    let server = MockLlmServer::start(vec![
        // Valid JSON, wrong types: a schema mismatch that earns the one corrective retry.
        MockResponse::Chunks(text_chunks(
            "{\"answer\": \"forty-two\"}",
            usage(10, 0, 0, 1),
        )),
        MockResponse::Chunks(text_chunks("{\"answer\": 42}", usage(10, 0, 0, 1))),
    ])
    .await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);
    let mut task = harness.task("sess_schema_retry", CancellationToken::new());
    task.output_schema = Some(answer_schema());

    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session runs");

    assert_eq!(outcome.stop_reason, StopReason::Completed);
    assert_eq!(outcome.structured_output, Some(json!({"answer": 42})));
    assert_eq!(outcome.structured_output_error, None);

    let requests = server.requests();
    assert_eq!(requests.len(), 2, "first answer plus exactly one retry");
    let retry = requests[1]["messages"].to_string();
    assert!(retry.contains("did not satisfy"), "{retry}");
    assert!(retry.contains("expected type integer"), "{retry}");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn output_schema_never_retries_twice_and_degrades_the_summary() {
    let harness = Harness::new(TranscriptsMode::All);
    let long = "x".repeat(workbee_core::MAX_STRUCTURED_FALLBACK_CHARS * 2);
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(text_chunks("not json", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks(
            &format!("still not json {long}"),
            usage(10, 0, 0, 1),
        )),
        MockResponse::Chunks(text_chunks("would never be asked", usage(10, 0, 0, 1))),
    ])
    .await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);
    let mut task = harness.task("sess_schema_fail", CancellationToken::new());
    task.output_schema = Some(answer_schema());

    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session runs");

    assert_eq!(
        outcome.stop_reason,
        StopReason::Completed,
        "a mismatch never fails the session"
    );
    assert_eq!(outcome.structured_output, None);
    let error = outcome.structured_output_error.expect("error recorded");
    assert!(error.contains("not valid JSON"), "{error}");
    let summary = outcome.summary.expect("summary");
    assert!(
        summary.starts_with("structured output unavailable"),
        "{summary}"
    );
    assert!(
        summary.chars().count()
            <= workbee_core::MAX_STRUCTURED_FALLBACK_CHARS + error.chars().count() + 64,
        "the fallback is truncated: {} chars",
        summary.chars().count()
    );
    assert!(
        summary.chars().filter(|ch| *ch == 'x').count()
            <= workbee_core::MAX_STRUCTURED_FALLBACK_CHARS,
        "the raw answer is cut at the fallback ceiling: {summary}"
    );
    assert_eq!(server.requests().len(), 2, "only one retry is allowed");
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn loop_breaker_reports_cause_and_failure_summary() {
    let harness = Harness::new(TranscriptsMode::All);
    // Different scripts defeat the No-op Guard while the underlying tool failure stays identical.
    let scripts: Vec<MockResponse> = (1..=4)
        .map(|n| {
            let code = json!({
                "code": format!("await tools.readSpill({{ id: 'missing-spill' }}); return {n};")
            });
            MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(10, 0, 0, 1)))
        })
        .collect();
    let server = MockLlmServer::start(scripts).await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);
    let mut task = harness.task("sess_breaker_detail", CancellationToken::new());
    task.limits.max_steps = 8;

    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session runs");

    assert_eq!(outcome.stop_reason, StopReason::LoopBreaker);
    let detail = outcome.stop_detail.expect("stop detail");
    assert_eq!(detail.cause, "loop_breaker");
    assert!(
        detail.reason.contains("identical tool errors"),
        "{}",
        detail.reason
    );
    assert!(
        detail
            .failure_summary
            .as_deref()
            .is_some_and(|summary| summary.contains("missing-spill")),
        "{:?}",
        detail.failure_summary
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn magpies_managed_instructions_ride_the_frozen_prefix_and_its_skills_resolve() {
    let harness = Harness::new(TranscriptsMode::All);
    let managed = harness.root.join("managed");
    std::fs::create_dir_all(managed.join("skills/guide")).expect("mkdir");
    std::fs::write(
        managed.join("AGENTS.md"),
        "<!-- magpie:begin \u{b7} written by magpie from its Library -->\n\
         Always answer in the user's language.\n\
         <!-- magpie:end -->\n",
    )
    .expect("write agents");
    std::fs::write(managed.join("skills/guide/SKILL.md"), "guide body").expect("write skill");

    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
        MockResponse::Chunks(text_chunks("done", usage(10, 0, 0, 1))),
    ])
    .await;
    let (events, _rx) = broadcast::channel(256);
    // `WorkbeeConfig::load_with_env` prepends the managed skills directory; this harness builds
    // its configuration directly, so it does the same prepend here.
    let mut workbee = harness.workbee.clone();
    workbee.rules.skill_dirs.insert(0, managed.join("skills"));
    let runner = harness.runner_with_managed_dir(&server, events, workbee, Some(managed));
    let mut task = harness.task("sess_managed", CancellationToken::new());
    task.limits.skills = vec!["guide".to_string()];
    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session runs");
    assert_eq!(
        outcome.stop_reason,
        StopReason::Completed,
        "managed instructions and a managed skill must not break the session: {:?}",
        outcome.summary
    );

    let requests = server.requests();
    let system = requests[0]["messages"][0]["content"]
        .as_str()
        .expect("system prompt");
    assert!(
        system.contains("Always answer in the user's language."),
        "{system}"
    );
    assert!(
        !system.contains("magpie:begin"),
        "Magpie's markers are stripped, not sent: {system}"
    );
    let tail = requests[0]["messages"].to_string();
    assert!(
        tail.contains("guide body"),
        "the managed skill is loaded into the dynamic tail: {tail}"
    );
    assert!(
        !system.contains("guide body"),
        "skills never enter the frozen prefix: {system}"
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn managed_truncation_warnings_use_their_own_progress_phase() {
    let harness = Harness::new(TranscriptsMode::All);
    let managed = harness.root.join("managed");
    std::fs::create_dir_all(&managed).expect("mkdir");
    std::fs::write(managed.join("AGENTS.md"), "rule ".repeat(2_000)).expect("write agents");
    let server = MockLlmServer::start(vec![MockResponse::Chunks(text_chunks(
        "done",
        usage(10, 0, 0, 1),
    ))])
    .await;
    let (events, mut rx) = broadcast::channel(256);
    let mut workbee = harness.workbee.clone();
    workbee.rules.rules_max_tokens = 100;
    let runner = harness.runner_with_managed_dir(&server, events, workbee, Some(managed));
    runner
        .run(
            harness.task("sess_managed_warning", CancellationToken::new()),
            Arc::new(SessionMeter::new()),
        )
        .await
        .expect("session runs");

    let mut progress = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        if let Event::AgentProgress(update) = frame.event {
            progress.push(*update);
        }
    }
    let managed_notes: Vec<&str> = progress
        .iter()
        .filter(|update| update.phase == "managed")
        .map(|update| update.message.as_str())
        .collect();
    assert!(
        managed_notes
            .iter()
            .any(|message| message.contains("truncated")),
        "oversized managed instructions warn on their own phase: {managed_notes:?}"
    );
    assert!(
        !progress.iter().any(|update| {
            update.phase == "mcp" && update.message.contains("managed instructions")
        }),
        "an MCP phase must not be blamed for a managed file: {progress:?}"
    );
    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_without_a_managed_directory_sends_the_prompt_it_always_did() {
    let harness = Harness::new(TranscriptsMode::All);
    let server = MockLlmServer::start(vec![MockResponse::Chunks(text_chunks(
        "done",
        usage(10, 0, 0, 1),
    ))])
    .await;
    let (events, _rx) = broadcast::channel(256);
    let runner = harness.runner_with_managed_dir(&server, events, harness.workbee.clone(), None);
    runner
        .run(
            harness.task("sess_no_managed", CancellationToken::new()),
            Arc::new(SessionMeter::new()),
        )
        .await
        .expect("session runs");

    let requests = server.requests();
    let system = requests[0]["messages"][0]["content"]
        .as_str()
        .expect("system prompt");
    assert!(
        !system.contains("[MANAGED_INSTRUCTIONS]"),
        "nothing is appended when Magpie wrote nothing: {system}"
    );
    server.stop().await;
}

#[tokio::test]
async fn every_bee_request_carries_its_own_session_and_the_workbee_user_agent() {
    let harness = Harness::new(TranscriptsMode::All);
    let server = MockLlmServer::start(vec![
        // The retry of the first session must carry the same header as its first attempt.
        MockResponse::StatusWithRetryAfter(429, 0),
        MockResponse::Chunks(text_chunks("alpha", usage(10, 0, 0, 2))),
        MockResponse::Chunks(text_chunks("beta", usage(10, 0, 0, 2))),
    ])
    .await;

    let (reason, _, _) = run_once(
        &harness,
        &server,
        "bee-alpha",
        CancellationToken::new(),
        |_| {},
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    let (reason, _, _) = run_once(
        &harness,
        &server,
        "bee-beta",
        CancellationToken::new(),
        |_| {},
    )
    .await;
    assert_eq!(reason, StopReason::Completed);

    let heads = server.heads();
    assert_eq!(heads.len(), 3, "one retry plus one turn per bee");
    for (index, head) in heads.iter().enumerate() {
        let agent = head_values(head, "user-agent");
        assert_eq!(agent.len(), 1, "one user-agent per request");
        assert!(
            agent[0].starts_with("workbee/"),
            "unexpected user-agent: {}",
            agent[0]
        );
        let session = head_values(head, "x-magpie-session");
        assert_eq!(session.len(), 1, "one session header per request");
        let expected = if index < 2 { "bee-alpha" } else { "bee-beta" };
        assert_eq!(session[0], expected);
    }
    server.stop().await;
}

/// Estimates the tokens of one recorded request the way compaction counts them.
fn request_token_estimate(request: &Value) -> usize {
    let text = request["messages"].to_string();
    text.len().div_ceil(4)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_compaction_of_a_130k_window_lands_near_30k_tokens() {
    let mut harness = Harness::new(TranscriptsMode::All);
    harness.workbee.code_mode.spill_threshold_bytes = 10_000_000;
    harness.workbee.compaction.mode = workbee_core::CompactionMode::Heuristic;
    let call = json!({"code": "return 'lorem ipsum dolor sit amet '.repeat(20000);"});
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks(
            "execute_code",
            &call,
            "",
            usage(130_000, 0, 0, 300),
        )),
        MockResponse::Chunks(text_chunks("final answer", usage(50, 0, 0, 5))),
    ])
    .await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);
    let mut task = harness.task("sess_compact_130k", CancellationToken::new());
    task.limits.max_steps = 8;
    task.limits.max_context_tokens = 130_000;

    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session");
    assert_eq!(outcome.stop_reason, StopReason::Completed);

    let records = harness.telemetry_records();
    assert_eq!(
        records[0].guardrails.compaction_count, 1,
        "the oversized window compacted once"
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 2, "one tool turn and the final answer");
    let before = request_token_estimate(&requests[0]);
    assert!(
        before < 40_000,
        "the first request is only the frozen prefix: {before}"
    );
    let after = request_token_estimate(&requests[1]);
    assert!(
        after < 40_000,
        "a 130K compaction must land near 30K, not near 70K: {after}"
    );
    let compacted = requests[1]["messages"].to_string();
    assert!(compacted.contains("[CONTEXT_HANDOFF] source=rules"));

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_oversized_tool_output_in_the_kept_tail_becomes_a_stub() {
    let mut harness = Harness::new(TranscriptsMode::All);
    harness.workbee.code_mode.spill_threshold_bytes = 10_000_000;
    harness.workbee.compaction.prune_trigger_ratio = 0.99;
    harness.workbee.compaction.compact_trigger_ratio = 0.05;
    harness.workbee.compaction.keep_recent_turns = 2;
    harness.workbee.compaction.tail_budget_ratio = 0.12;
    harness.workbee.compaction.max_tail_tokens = 4_096;
    let older = json!({
        "code": "return JSON.stringify({ path: 'src/old.rs', startLine: 1, endLine: 900, spillId: 'spill_older', content: 'a'.repeat(40000) });"
    });
    let newest = json!({
        "code": "return JSON.stringify({ path: 'src/huge.rs', startLine: 3, endLine: 900, spillId: 'spill_new', content: 'b'.repeat(120000) });"
    });
    let server = MockLlmServer::start(vec![
        MockResponse::Chunks(tool_chunks("execute_code", &older, "", usage(0, 0, 0, 1))),
        MockResponse::Chunks(tool_chunks("execute_code", &newest, "", usage(0, 0, 0, 1))),
        MockResponse::Chunks(text_chunks(
            "objective: x\nnext_steps: y",
            usage(0, 0, 0, 1),
        )),
        MockResponse::Chunks(text_chunks("done", usage(0, 0, 0, 1))),
    ])
    .await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);
    let mut task = harness.task("sess_tail_stub", CancellationToken::new());
    task.limits.max_steps = 6;
    task.limits.max_context_tokens = 32_000;

    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session");
    assert_eq!(outcome.stop_reason, StopReason::Completed);
    assert_eq!(
        harness.telemetry_records()[0].guardrails.compaction_count,
        1,
        "the oversized tail must be folded by one Layer 2 compaction"
    );

    let requests = server.requests();
    assert_eq!(
        requests.len(),
        4,
        "two tool turns, the hand-off request, and the final answer"
    );
    let later = requests[3]["messages"].to_string();
    assert!(
        later.contains("[pruned tool output] tool=execute_code"),
        "the oversized kept tool output must become a stub"
    );
    assert!(
        later.contains("paths: src/huge.rs:3-900"),
        "the stub keeps the file window"
    );
    assert!(
        later.contains("spill: spill_new"),
        "the stub keeps the spill id"
    );
    assert!(
        !later.contains(&"b".repeat(1_000)),
        "the oversized output must not survive the compaction"
    );

    server.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inline_image_reaches_the_provider_but_not_transcript_or_telemetry() {
    const IMAGE_BASE64: &str = "U0VDUkVUX0lNQUdFX0JZVEVT";
    const IMAGE_SHA256: &str = "01431af99a81ef85cd25c65abdc7993691c7c0aa09e3d8431c56ed8ab4877b8e";

    let harness = Harness::new(TranscriptsMode::All);
    let reference = workbee_broker::attachments::store_inline_image(
        harness.layout.data_dir(),
        "image/png",
        b"SECRET_IMAGE_BYTES",
    )
    .expect("stage image");
    let image = workbee_broker::attachments::read_image(
        harness.layout.data_dir(),
        &reference,
        harness.workbee.acp.max_image_bytes,
    )
    .expect("read staged image");

    let server = MockLlmServer::start(vec![MockResponse::Chunks(text_chunks(
        "review complete",
        usage(120, 100, 10, 8),
    ))])
    .await;
    let (events, _rx) = broadcast::channel(64);
    let runner = harness.runner(&server, events);
    let mut task = harness.task("sess_image", CancellationToken::new());
    task.images = vec![image];

    let outcome = runner
        .run(task, Arc::new(SessionMeter::new()))
        .await
        .expect("session runs");
    assert_eq!(outcome.stop_reason, StopReason::Completed);

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]["messages"][1]["content"][1]["image_url"]["url"],
        json!(format!("data:image/png;base64,{IMAGE_BASE64}"))
    );

    let transcript = std::fs::read_to_string(harness.layout.transcript_path("sess_image"))
        .expect("transcript file");
    let telemetry = std::fs::read_to_string(harness.layout.data_dir().join("telemetry.jsonl"))
        .expect("telemetry file");
    for (name, text) in [("transcript", &transcript), ("telemetry", &telemetry)] {
        assert!(!text.contains(IMAGE_BASE64), "{name} leaked base64");
        assert!(
            !text.contains("SECRET_IMAGE_BYTES"),
            "{name} leaked raw bytes"
        );
        assert!(
            !text.contains(IMAGE_SHA256),
            "{name} leaked the full digest"
        );
    }
    assert!(
        transcript.contains("[image: image/png, 18 bytes, sha256:01431af99a81]"),
        "transcript must keep the safe summary: {transcript}"
    );
    server.stop().await;
}

/// The wall clock earns exactly one convergence reminder, at `min(15%, 180s)` remaining, and the
/// reminder rides in the user/tool tail without touching the frozen prefix.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_wall_clock_warns_once_before_the_deadline_and_keeps_the_prefix() {
    let mut harness = Harness::new(TranscriptsMode::All);
    // A wrap-up reserve would turn the closing seconds into a summary turn before the reminder
    // could be sent, so this session keeps its whole wall clock.
    harness.workbee.limits.timeout_wrapup_reserve_secs = 0;
    let code = json!({ "code": "return 1;" });
    let server = MockLlmServer::start(vec![
        // A 5s budget warns below 0.75s, so the first turn burns 4.3s of it. The mock never
        // replies early, so the reminder is guaranteed to be due before the closing answer.
        MockResponse::SlowChunks(
            tool_chunks("execute_code", &code, "", usage(5, 0, 0, 1)),
            Duration::from_millis(4_300),
        ),
        MockResponse::Chunks(text_chunks("converged", usage(5, 0, 0, 1))),
    ])
    .await;

    let (reason, steps, record) = run_once(
        &harness,
        &server,
        "sess_wall_clock_warning",
        CancellationToken::new(),
        |task| {
            task.limits.timeout_secs = 5;
            task.limits.max_steps = 30;
        },
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    assert_eq!(steps, 1);

    let requests = server.requests();
    assert_eq!(requests.len(), 2, "one tool turn and one closing answer");
    assert!(
        !requests[0].to_string().contains("[workbee] budget warning"),
        "the reminder must wait until the budget is nearly spent"
    );
    let warned = requests[1].to_string();
    assert_eq!(
        warned.matches("[workbee] budget warning").count(),
        1,
        "the wall clock warns once"
    );
    assert!(warned.contains("of wall clock remain"), "{warned}");
    assert!(warned.contains("verification you still need"), "{warned}");
    assert!(warned.contains("publish the PR"), "{warned}");
    assert!(warned.contains("handoff"), "{warned}");

    // The reminder is a user message appended after the turn's tool result, never a prefix edit.
    let tail = requests[1]["messages"]
        .as_array()
        .expect("messages")
        .last()
        .expect("last message")
        .clone();
    assert_eq!(tail["role"], "user");
    assert!(
        tail["content"]
            .as_str()
            .expect("tail content")
            .starts_with("[workbee] budget warning"),
        "{tail}"
    );
    for index in 1..requests.len() {
        assert_eq!(
            requests[index]["messages"][0], requests[0]["messages"][0],
            "the system turn must stay byte-identical"
        );
        assert_eq!(
            requests[index]["tools"], requests[0]["tools"],
            "the tool schema must stay byte-identical"
        );
    }
    assert_eq!(
        record.cache.prefix_drift_count, 0,
        "the frozen prefix must not drift"
    );

    server.stop().await;
}

/// The step ceiling earns exactly one convergence reminder inside its last tenth, and the frozen
/// prefix stays byte-identical across every turn of the session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_step_budget_warns_once_inside_the_last_tenth() {
    let harness = Harness::new(TranscriptsMode::All);
    // 10% of 30 steps is the three-step window; the first 27 turns stay below it.
    const MAX_STEPS: u32 = 30;
    const WARN_TURN: usize = 27;
    const TOOL_TURNS: u32 = 29;
    let mut scripts: Vec<MockResponse> = (1..=TOOL_TURNS)
        .map(|n| {
            let code = json!({ "code": format!("return {n};") });
            MockResponse::Chunks(tool_chunks("execute_code", &code, "", usage(5, 0, 0, 1)))
        })
        .collect();
    scripts.push(MockResponse::Chunks(text_chunks(
        "wrapped up in time",
        usage(5, 0, 0, 1),
    )));
    let server = MockLlmServer::start(scripts).await;

    let (reason, steps, record) = run_once(
        &harness,
        &server,
        "sess_step_budget_warning",
        CancellationToken::new(),
        |task| task.limits.max_steps = MAX_STEPS,
    )
    .await;
    assert_eq!(reason, StopReason::Completed);
    assert_eq!(steps, TOOL_TURNS);

    let requests = server.requests();
    assert_eq!(requests.len(), TOOL_TURNS as usize + 1);
    for (index, request) in requests.iter().enumerate().take(WARN_TURN) {
        assert!(
            !request.to_string().contains("[workbee] budget warning"),
            "request {index} is still inside the step budget"
        );
    }
    let warned = requests[WARN_TURN].to_string();
    assert_eq!(
        warned.matches("[workbee] budget warning").count(),
        1,
        "the step ceiling warns once"
    );
    assert!(warned.contains("3 tool step(s) remain"), "{warned}");
    assert!(warned.contains("publish the PR"), "{warned}");
    let last = requests.last().expect("requests").to_string();
    assert_eq!(
        last.matches("[workbee] budget warning").count(),
        1,
        "the reminder is sent once, not on every later step"
    );
    assert!(
        !last.contains("2 tool step(s) remain") && !last.contains("1 tool step(s) remain"),
        "only the first crossing of the threshold is reported"
    );
    for index in 1..requests.len() {
        assert_eq!(
            requests[index]["messages"][0], requests[0]["messages"][0],
            "the system turn must stay byte-identical"
        );
        assert_eq!(
            requests[index]["tools"], requests[0]["tools"],
            "the tool schema must stay byte-identical"
        );
    }
    assert_eq!(
        record.cache.prefix_drift_count, 0,
        "the frozen prefix must not drift"
    );
    assert_eq!(record.max_steps, MAX_STEPS);

    server.stop().await;
}
