//! Transport tests for every supported protocol against a scripted loopback HTTP server.
//!
//! Each protocol test asserts the three things a wrong transport would get wrong: the request
//! path and authentication header, the request body shape the provider documents, and the
//! assembly of the provider's own streaming events.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::*;
use workbee_core::llm_config::LlmPricing;
use workbee_core::telemetry::CacheMetrics;

/// One HTTP request as the scripted server received it.
#[derive(Debug, Clone)]
struct Captured {
    head: String,
    body: Value,
}

impl Captured {
    /// Request target, including any query string.
    fn target(&self) -> &str {
        self.head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or_default()
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().find_map(|line| {
            let (header, value) = line.split_once(':')?;
            header
                .eq_ignore_ascii_case(name)
                .then(|| value.trim())
                .filter(|value| !value.is_empty())
        })
    }

    /// Every value received for `name`, so a duplicated header cannot hide behind `header`.
    fn headers(&self, name: &str) -> Vec<&str> {
        self.head
            .lines()
            .filter_map(|line| {
                let (header, value) = line.split_once(':')?;
                header.eq_ignore_ascii_case(name).then(|| value.trim())
            })
            .collect()
    }
}

/// Minimal HTTP/1.1 server answering each connection with the next canned response.
async fn scripted_server(responses: Vec<String>) -> (String, Arc<Mutex<Vec<Captured>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let captured: Arc<Mutex<Vec<Captured>>> = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&captured);
    tokio::spawn(async move {
        for response in responses {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 64 * 1024];
            let mut seen = Vec::new();
            let mut head_end = None;
            let mut content_length = 0usize;
            loop {
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                seen.extend_from_slice(&buf[..n]);
                if head_end.is_none()
                    && let Some(position) = seen.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    head_end = Some(position);
                    let text = String::from_utf8_lossy(&seen[..position]).to_string();
                    content_length = text
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                }
                if let Some(end) = head_end
                    && seen.len() >= end + 4 + content_length
                {
                    break;
                }
            }
            if let Some(end) = head_end {
                let head = String::from_utf8_lossy(&seen[..end]).to_string();
                let body = seen[end + 4..].to_vec();
                log.lock().expect("captured").push(Captured {
                    head,
                    body: serde_json::from_slice(&body).unwrap_or(Value::Null),
                });
            }
            if response == "HANG" {
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });
    (format!("http://{addr}"), captured)
}

/// Builds a streaming HTTP response from raw SSE lines.
fn sse(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn json_response(body: &Value) -> String {
    let body = body.to_string();
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn status_only(code: u16, extra: &str) -> String {
    format!("HTTP/1.1 {code} X\r\ncontent-length: 0\r\nconnection: close\r\n{extra}\r\n")
}

fn event(payload: Value) -> String {
    format!("data: {payload}\n\n")
}

#[derive(Debug)]
struct StaticKey(Option<&'static str>);

impl ApiKeyProvider for StaticKey {
    fn api_key(&self) -> ApiKeyFuture<'_> {
        Box::pin(async move { self.0.map(str::to_string) })
    }
}

fn client(base: &str, protocol: LlmProtocol, retries: u32) -> LlmClient {
    client_with_key(base, protocol, retries, Some("test-key"))
}

/// A key assembled only in the test, so no fixture holds a literal token.
fn gateway_key() -> String {
    ["gw", "-test-", "0123456789", "abcdef"].concat()
}

fn client_with_key(
    base: &str,
    protocol: LlmProtocol,
    retries: u32,
    key: Option<&'static str>,
) -> LlmClient {
    let config = LlmClientConfig::new(base, "mock")
        .with_protocol(protocol)
        .with_retries(retries, Duration::from_millis(10))
        .with_stream_idle_timeout(Duration::from_millis(500));
    LlmClient::with_api_key_provider(config, Arc::new(StaticKey(key))).expect("client")
}

fn user(text: &str) -> Vec<ChatMessage> {
    vec![ChatMessage::User {
        content: text.to_string(),
        images: Vec::new(),
    }]
}

fn tool_schema() -> Vec<Value> {
    vec![json!({
        "name": "execute_code",
        "description": "Run JavaScript",
        "parameters": {
            "type": "object",
            "additionalProperties": false,
            "properties": { "code": { "type": "string" } },
            "required": ["code"],
        },
    })]
}

#[test]
fn config_endpoint_normalizes_trailing_slash_and_rejects_non_http_urls() {
    let config = LlmClientConfig::new("http://127.0.0.1:1234/v1/", "mock")
        .with_api_key_env("WORKBEE_TEST_LLM_KEY");
    assert_eq!(
        config.models_endpoint().expect("models"),
        "http://127.0.0.1:1234/v1/models"
    );
    assert_eq!(
        config.endpoint().expect("endpoint"),
        "http://127.0.0.1:1234/v1/chat/completions"
    );
    let bad = LlmClientConfig::new("ftp://example.test", "mock");
    assert!(matches!(bad.endpoint(), Err(LlmError::InvalidConfig(_))));
}

#[test]
fn each_protocol_builds_its_documented_path() {
    let responses = LlmClientConfig::new("https://api.openai.com/v1", "gpt-5")
        .with_protocol(LlmProtocol::OpenAiResponses);
    assert_eq!(
        responses.endpoint().expect("responses"),
        "https://api.openai.com/v1/responses"
    );

    let bare = LlmClientConfig::new("https://api.anthropic.com", "claude-sonnet-4")
        .with_protocol(LlmProtocol::AnthropicMessages);
    assert_eq!(
        bare.endpoint().expect("anthropic"),
        "https://api.anthropic.com/v1/messages"
    );
    assert_eq!(
        bare.models_endpoint().expect("anthropic models"),
        "https://api.anthropic.com/v1/models"
    );
    let versioned = LlmClientConfig::new("https://api.anthropic.com/v1/", "claude-sonnet-4")
        .with_protocol(LlmProtocol::AnthropicMessages);
    assert_eq!(
        versioned.endpoint().expect("no duplicated version"),
        "https://api.anthropic.com/v1/messages"
    );

    let gemini = LlmClientConfig::new(
        "https://generativelanguage.googleapis.com/v1beta",
        "models/gemini-2.5-pro",
    )
    .with_protocol(LlmProtocol::GoogleGemini);
    assert_eq!(
        gemini.endpoint().expect("gemini"),
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
    );
}

#[test]
fn chat_sse_lines_assemble_split_tool_calls_and_provider_usage_aliases() {
    let mut state = Assembler::default();
    let lines = [
        r#"{"choices":[{"index":0,"delta":{"content":"working"},"finish_reason":null}]}"#,
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"execute_","arguments":"{\"code\":"}}]},"finish_reason":null}]}"#,
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"code","arguments":"\"return 1;\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"input_tokens":100,"cache_read_input_tokens":80,"cache_creation_input_tokens":10,"output_tokens":12}}"#,
    ];
    for line in lines {
        assert_eq!(
            openai_chat::apply_event(line, &mut state).expect("parse line"),
            EventOutcome::Continue
        );
    }
    let completion = state.finish();
    assert_eq!(completion.content, "working");
    assert_eq!(completion.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(
        completion.usage,
        LlmUsage {
            // The Anthropic-style counters report 100 uncached tokens beside 80 cache reads and
            // 10 cache writes, so the total prompt is 190.
            input: 190,
            cache_read: 80,
            cache_write: 10,
            output: 12,
        }
    );
    assert_eq!(completion.tool_calls.len(), 1);
    let call = &completion.tool_calls[0];
    assert_eq!(call.id, "call_1");
    assert_eq!(call.function.name, "execute_code");
    assert_eq!(call.function.arguments, r#"{"code":"return 1;"}"#);
}

#[test]
fn chat_accepts_overlapping_usage_aliases_and_token_details() {
    let mut state = Assembler::default();
    let line = r#"{"choices":[],"usage":{"prompt_tokens":120,"input_tokens":100,"cache_read_input_tokens":80,"cacheRead":80,"cache_creation_input_tokens":10,"cacheWrite":10,"completion_tokens":15,"output_tokens":15}}"#;
    openai_chat::apply_event(line, &mut state).expect("parse overlapping aliases");
    let completion = state.finish();
    assert_eq!(completion.usage.input, 100);
    assert_eq!(completion.usage.cache_read, 80);
    assert_eq!(completion.usage.cache_write, 10);
    assert_eq!(completion.usage.output, 15);

    let mut details_state = Assembler::default();
    let details_line = r#"{"choices":[],"usage":{"prompt_tokens":200,"completion_tokens":30,"prompt_tokens_details":{"cached_tokens":50,"cache_creation_tokens":25},"completion_tokens_details":{"output":30}}}"#;
    openai_chat::apply_event(details_line, &mut details_state).expect("parse details");
    let details = details_state.finish();
    assert_eq!(details.usage.input, 200);
    assert_eq!(details.usage.cache_read, 50);
    assert_eq!(details.usage.cache_write, 25);
    assert_eq!(details.usage.output, 30);
}

/// Anthropic counts only the prompt tokens sent uncached in `input_tokens` and reports the cache
/// traffic beside it, while every consumer of `LlmUsage.input` - the prompt-cache hit rate, the
/// cost estimate and the context calibration - reads that field as the total prompt count.
#[test]
fn anthropic_usage_input_counts_the_whole_prompt() {
    let mut state = Assembler::default();
    let start = json!({
        "type": "message_start",
        "message": {
            "id": "msg_1",
            "usage": {
                "input_tokens": 200,
                "cache_read_input_tokens": 8000,
                "cache_creation_input_tokens": 1000,
                "output_tokens": 1
            }
        }
    });
    anthropic_messages::apply_event(&start.to_string(), &mut state).expect("message_start");
    let delta = json!({
        "type": "message_delta",
        "delta": { "stop_reason": "end_turn" },
        "usage": { "output_tokens": 40 }
    });
    anthropic_messages::apply_event(&delta.to_string(), &mut state).expect("message_delta");
    let completion = state.finish();
    assert_eq!(
        completion.usage,
        LlmUsage {
            input: 9200,
            cache_read: 8000,
            cache_write: 1000,
            output: 40,
        }
    );

    // The hit rate is the cached share of the prompt the provider actually read.
    let metrics = CacheMetrics::new(
        completion.usage.input,
        completion.usage.cache_read,
        0,
        0,
        0,
        0,
    );
    assert!(
        (0.0..=1.0).contains(&metrics.prompt_cache_read_ratio),
        "ratio {} escaped the 0..=1 range",
        metrics.prompt_cache_read_ratio
    );
    assert!((metrics.prompt_cache_read_ratio - 8000.0 / 9200.0).abs() < 1e-9);

    // Billing separates the 200 uncached tokens, the 8000 cache reads and the 1000 cache writes.
    let pricing = LlmPricing {
        input_per_mtok: 3.0,
        output_per_mtok: 15.0,
        cache_read_per_mtok: Some(0.3),
        cache_write_per_mtok: Some(3.75),
    };
    let usd = pricing.estimate_usd(
        completion.usage.input,
        completion.usage.cache_read,
        completion.usage.cache_write,
        completion.usage.output,
    );
    let expected = (200.0 * 3.0 + 8000.0 * 0.3 + 1000.0 * 3.75 + 40.0 * 15.0) / 1_000_000.0;
    assert!((usd - expected).abs() < 1e-12, "{usd} != {expected}");
}

#[test]
fn chat_usage_normalizes_anthropic_counters_without_double_counting_openai_totals() {
    // A gateway forwarding Anthropic's raw counters reports the uncached remainder in
    // `input_tokens` next to separate cache counters.
    let mut anthropic_style = Assembler::default();
    openai_chat::apply_event(
        r#"{"choices":[],"usage":{"input_tokens":200,"cache_read_input_tokens":8000,"cache_creation_input_tokens":1000,"output_tokens":40}}"#,
        &mut anthropic_style,
    )
    .expect("anthropic-style usage");
    assert_eq!(
        anthropic_style.finish().usage,
        LlmUsage {
            input: 9200,
            cache_read: 8000,
            cache_write: 1000,
            output: 40,
        }
    );

    // A reported total smaller than the cache counters it ships with can only be the uncached
    // remainder, so it is normalized the same way instead of billing the prompt as nothing.
    let mut contradictory = Assembler::default();
    openai_chat::apply_event(
        r#"{"choices":[],"usage":{"prompt_tokens":1200,"cache_read_input_tokens":8000,"output_tokens":5}}"#,
        &mut contradictory,
    )
    .expect("contradictory usage");
    assert_eq!(
        contradictory.finish().usage,
        LlmUsage {
            input: 9200,
            cache_read: 8000,
            cache_write: 0,
            output: 5,
        }
    );

    // OpenAI's `prompt_tokens` already contains `cached_tokens`, so the detail is never added
    // onto the total a second time.
    let mut openai = Assembler::default();
    openai_chat::apply_event(
        r#"{"choices":[],"usage":{"prompt_tokens":200,"completion_tokens":15,"prompt_tokens_details":{"cached_tokens":50,"cache_creation_tokens":25}}}"#,
        &mut openai,
    )
    .expect("openai usage");
    assert_eq!(
        openai.finish().usage,
        LlmUsage {
            input: 200,
            cache_read: 50,
            cache_write: 25,
            output: 15,
        }
    );
}

#[tokio::test]
async fn chat_requests_keep_the_legacy_body_shape_and_add_opt_in_cache_fields() {
    let (base, captured) = scripted_server(vec![sse(&format!(
        "{}data: [DONE]\n\n",
        event(json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2}}))
    ))])
    .await;
    let mut config = LlmClientConfig::new(format!("{base}/v1"), "legacy-model")
        .with_retries(0, Duration::from_millis(10));
    config.max_tokens = Some(64);
    let client = LlmClient::with_api_key_provider(config, Arc::new(StaticKey(Some("sk-chat"))))
        .expect("client");
    let completion = client
        .stream_chat_with(
            &user("hi"),
            &tool_schema(),
            None,
            &CancellationToken::new(),
            None,
            RequestOptions::default(),
        )
        .await
        .expect("completes");
    assert_eq!(completion.content, "ok");

    let requests = captured.lock().expect("captured").clone();
    let request = requests.first().expect("one request");
    assert_eq!(request.target(), "/v1/chat/completions");
    assert_eq!(request.header("authorization"), Some("Bearer sk-chat"));
    assert_eq!(request.body["model"], "legacy-model");
    assert_eq!(request.body["stream"], true);
    assert_eq!(request.body["max_tokens"], 64);
    // The legacy shape is preserved: flat tools with a top-level `type`.
    assert_eq!(request.body["tools"][0]["type"], "function");
    assert_eq!(request.body["tools"][0]["name"], "execute_code");
    assert!(request.body.get("tool_choice").is_none());
    assert!(request.body.get("prompt_cache_key").is_none());
}

#[tokio::test]
async fn chat_sends_prompt_cache_and_reasoning_fields_when_configured() {
    let (base, captured) = scripted_server(vec![sse(&format!(
        "{}data: [DONE]\n\n",
        event(json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]}))
    ))])
    .await;
    let mut config = LlmClientConfig::new(format!("{base}/v1"), "gpt-5")
        .with_retries(0, Duration::from_millis(10));
    config.reasoning_effort = Some("high".to_string());
    config.prompt_cache_key = Some("workbee-prefix".to_string());
    config.prompt_cache_retention = Some("24h".to_string());
    LlmClient::with_api_key_provider(config, Arc::new(StaticKey(Some("k"))))
        .expect("client")
        .stream_chat_with(
            &user("hi"),
            &tool_schema(),
            Some(ToolChoice::None),
            &CancellationToken::new(),
            None,
            RequestOptions::default(),
        )
        .await
        .expect("completes");

    let requests = captured.lock().expect("captured").clone();
    let body = &requests[0].body;
    assert_eq!(body["reasoning_effort"], "high");
    assert_eq!(body["prompt_cache_key"], "workbee-prefix");
    assert_eq!(body["prompt_cache_retention"], "24h");
    assert_eq!(body["tool_choice"], "none");
    assert_eq!(body["stream_options"]["include_usage"], true);
}

#[tokio::test]
async fn responses_requests_carry_instructions_function_items_and_cache_hints() {
    let body = [
        json!({"type":"response.output_text.delta","output_index":0,"delta":"reading "}),
        json!({"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"think first"}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"id":"fc_1","type":"function_call","call_id":"call_9","name":"execute_code","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"code\":"}),
        json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"\"return 2;\"}"}),
        json!({"type":"response.function_call_arguments.done","output_index":1,"arguments":"{\"code\":\"return 2;\"}"}),
        json!({"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":120,"input_tokens_details":{"cached_tokens":96},"output_tokens":18,"output_tokens_details":{"reasoning_tokens":4}}}}),
    ]
    .into_iter()
    .map(event)
    .collect::<String>();
    let (base, captured) = scripted_server(vec![sse(&body)]).await;
    let mut config = LlmClientConfig::new(format!("{base}/v1"), "gpt-5")
        .with_protocol(LlmProtocol::OpenAiResponses)
        .with_retries(0, Duration::from_millis(10));
    config.reasoning_effort = Some("medium".to_string());
    config.prompt_cache_key = Some("workbee-prefix".to_string());
    config.prompt_cache_retention = Some("in_memory".to_string());
    config.max_tokens = Some(2048);
    let completion = LlmClient::with_api_key_provider(config, Arc::new(StaticKey(Some("sk-resp"))))
        .expect("client")
        .stream_chat_with(
            &[
                ChatMessage::System {
                    content: "frozen prefix".to_string(),
                },
                ChatMessage::User {
                    content: "read the file".to_string(),
                    images: Vec::new(),
                },
                ChatMessage::Assistant {
                    content: Some("on it".to_string()),
                    tool_calls: vec![ToolCall {
                        id: "call_0".to_string(),
                        kind: "function".to_string(),
                        function: ToolFunction {
                            name: "readFile".to_string(),
                            arguments: "{\"path\":\"a\"}".to_string(),
                        },
                    }],
                },
                ChatMessage::Tool {
                    tool_call_id: "call_0".to_string(),
                    content: "fn main() {}".to_string(),
                },
            ],
            &tool_schema(),
            Some(ToolChoice::None),
            &CancellationToken::new(),
            None,
            RequestOptions::default(),
        )
        .await
        .expect("completes");

    assert_eq!(completion.content, "reading ");
    assert_eq!(completion.reasoning, "think first");
    assert_eq!(
        completion.usage,
        LlmUsage {
            input: 120,
            cache_read: 96,
            cache_write: 0,
            output: 18,
        }
    );
    assert_eq!(completion.tool_calls.len(), 1);
    assert_eq!(completion.tool_calls[0].id, "call_9");
    assert_eq!(completion.tool_calls[0].function.name, "execute_code");
    assert_eq!(
        completion.tool_calls[0].function.arguments,
        "{\"code\":\"return 2;\"}"
    );

    let requests = captured.lock().expect("captured").clone();
    let request = requests.first().expect("one request");
    assert_eq!(request.target(), "/v1/responses");
    assert_eq!(request.header("authorization"), Some("Bearer sk-resp"));
    assert_eq!(request.body["instructions"], "frozen prefix");
    assert_eq!(request.body["stream"], true);
    assert_eq!(request.body["max_output_tokens"], 2048);
    assert_eq!(request.body["reasoning"]["effort"], "medium");
    assert_eq!(request.body["prompt_cache_key"], "workbee-prefix");
    assert_eq!(request.body["prompt_cache_retention"], "in_memory");
    assert_eq!(request.body["tool_choice"], "none");
    assert_eq!(request.body["tools"][0]["type"], "function");
    assert_eq!(request.body["tools"][0]["name"], "execute_code");
    let input = request.body["input"].as_array().expect("input array");
    assert_eq!(input[0]["role"], "user");
    assert_eq!(input[1]["role"], "assistant");
    assert_eq!(input[2]["type"], "function_call");
    assert_eq!(input[2]["call_id"], "call_0");
    assert_eq!(input[3]["type"], "function_call_output");
    assert_eq!(input[3]["call_id"], "call_0");
}

#[tokio::test]
async fn responses_failures_surface_as_provider_errors() {
    let body = event(
        json!({"type":"response.failed","response":{"status":"failed","error":{"code":"server_error","message":"upstream exploded"}}}),
    );
    let (base, _captured) = scripted_server(vec![sse(&body)]).await;
    let config = LlmClientConfig::new(format!("{base}/v1"), "gpt-5")
        .with_protocol(LlmProtocol::OpenAiResponses)
        .with_retries(0, Duration::from_millis(10));
    let err = LlmClient::with_api_key_provider(config, Arc::new(StaticKey(Some("k"))))
        .expect("client")
        .stream_chat(&user("hi"), &[], &CancellationToken::new())
        .await
        .expect_err("failed response");
    assert!(
        matches!(err, LlmError::Provider(ref message) if message.contains("upstream exploded")),
        "{err:?}"
    );
}

#[tokio::test]
async fn anthropic_requests_use_x_api_key_cache_breakpoints_and_tool_results() {
    let body = [
        json!({"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":400,"cache_creation_input_tokens":120,"cache_read_input_tokens":280,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"consider the tree"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"reading it"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_1","name":"execute_code","input":{}}}),
        json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"code\":"}}),
        json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"return 3;\"}"}}),
        json!({"type":"content_block_stop","index":2}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":64}}),
        json!({"type":"message_stop"}),
    ]
    .into_iter()
    .map(event)
    .collect::<String>();
    let (base, captured) = scripted_server(vec![sse(&body)]).await;
    let mut config = LlmClientConfig::new(base.clone(), "claude-sonnet-4")
        .with_protocol(LlmProtocol::AnthropicMessages)
        .with_retries(0, Duration::from_millis(10));
    config.thinking_budget_tokens = Some(2048);
    config.max_tokens = Some(8192);
    config.anthropic_beta = Some("prompt-caching-2024-07-31".to_string());
    let completion = LlmClient::with_api_key_provider(config, Arc::new(StaticKey(Some("sk-ant"))))
        .expect("client")
        .stream_chat_with(
            &[
                ChatMessage::System {
                    content: "frozen prefix".to_string(),
                },
                ChatMessage::User {
                    content: "read the file".to_string(),
                    images: Vec::new(),
                },
                ChatMessage::Assistant {
                    content: Some("on it".to_string()),
                    tool_calls: vec![ToolCall {
                        id: "toolu_0".to_string(),
                        kind: "function".to_string(),
                        function: ToolFunction {
                            name: "readFile".to_string(),
                            arguments: "{\"path\":\"a\"}".to_string(),
                        },
                    }],
                },
                ChatMessage::Tool {
                    tool_call_id: "toolu_0".to_string(),
                    content: "fn main() {}".to_string(),
                },
                ChatMessage::User {
                    content: "now summarize".to_string(),
                    images: Vec::new(),
                },
            ],
            &tool_schema(),
            Some(ToolChoice::None),
            &CancellationToken::new(),
            None,
            RequestOptions::default(),
        )
        .await
        .expect("completes");

    assert_eq!(completion.content, "reading it");
    assert_eq!(completion.reasoning, "consider the tree");
    assert_eq!(completion.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(
        completion.usage,
        LlmUsage {
            // 400 uncached prompt tokens plus the 280 cache reads and 120 cache writes the
            // message reported beside them.
            input: 800,
            cache_read: 280,
            cache_write: 120,
            output: 64,
        }
    );
    assert_eq!(completion.tool_calls.len(), 1);
    assert_eq!(completion.tool_calls[0].id, "toolu_1");
    assert_eq!(completion.tool_calls[0].function.name, "execute_code");
    assert_eq!(
        completion.tool_calls[0].function.arguments,
        "{\"code\":\"return 3;\"}"
    );

    let requests = captured.lock().expect("captured").clone();
    let request = requests.first().expect("one request");
    assert_eq!(request.target(), "/v1/messages");
    assert_eq!(request.header("x-api-key"), Some("sk-ant"));
    assert_eq!(request.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(
        request.header("anthropic-beta"),
        Some("prompt-caching-2024-07-31")
    );
    assert!(request.header("authorization").is_none());
    assert_eq!(request.body["model"], "claude-sonnet-4");
    assert_eq!(request.body["max_tokens"], 8192);
    assert_eq!(request.body["stream"], true);
    assert_eq!(request.body["thinking"]["type"], "enabled");
    assert_eq!(request.body["thinking"]["budget_tokens"], 2048);
    assert_eq!(request.body["tool_choice"]["type"], "none");
    assert_eq!(request.body["system"][0]["type"], "text");
    assert_eq!(
        request.body["system"][0]["cache_control"]["type"],
        "ephemeral"
    );
    assert_eq!(request.body["tools"][0]["input_schema"]["type"], "object");
    // Anthropic takes strict JSON Schema, so the shared schema is passed through untouched.
    assert_eq!(
        request.body["tools"][0]["input_schema"]["additionalProperties"],
        false
    );
    assert_eq!(
        request.body["tools"][0]["cache_control"]["type"],
        "ephemeral"
    );
    let messages = request.body["messages"].as_array().expect("messages");
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"][1]["type"], "tool_use");
    // The tool result opens the following user turn, before the wrap-up text.
    assert_eq!(messages[2]["content"][0]["type"], "tool_result");
    assert_eq!(messages[2]["content"][0]["tool_use_id"], "toolu_0");
    assert_eq!(messages[2]["content"][1]["type"], "text");
    // The turn before the newest one carries the rolling cache breakpoint.
    assert_eq!(
        messages[1]["content"][1]["cache_control"]["type"],
        "ephemeral"
    );
}

#[tokio::test]
async fn gemini_requests_use_api_key_system_instruction_and_function_declarations() {
    let body = [
        json!({"candidates":[{"content":{"role":"model","parts":[{"text":"thinking hard","thought":true}]}}]}),
        json!({"candidates":[{"content":{"role":"model","parts":[{"text":"reading it"}]}}]}),
        json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"execute_code","args":{"code":"return 4;"}}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":300,"cachedContentTokenCount":256,"candidatesTokenCount":20,"thoughtsTokenCount":10}}),
    ]
    .into_iter()
    .map(event)
    .collect::<String>();
    let (base, captured) = scripted_server(vec![sse(&body)]).await;
    let mut config = LlmClientConfig::new(format!("{base}/v1beta"), "models/gemini-2.5-pro")
        .with_protocol(LlmProtocol::GoogleGemini)
        .with_retries(0, Duration::from_millis(10));
    config.thinking_budget_tokens = Some(1024);
    config.max_tokens = Some(4096);
    let completion =
        LlmClient::with_api_key_provider(config, Arc::new(StaticKey(Some("goog-key"))))
            .expect("client")
            .stream_chat_with(
                &[
                    ChatMessage::System {
                        content: "frozen prefix".to_string(),
                    },
                    ChatMessage::User {
                        content: "read the file".to_string(),
                        images: Vec::new(),
                    },
                    ChatMessage::Assistant {
                        content: Some("on it".to_string()),
                        tool_calls: vec![ToolCall {
                            id: "call_0".to_string(),
                            kind: "function".to_string(),
                            function: ToolFunction {
                                name: "readFile".to_string(),
                                arguments: "{\"path\":\"a\"}".to_string(),
                            },
                        }],
                    },
                    ChatMessage::Tool {
                        tool_call_id: "call_0".to_string(),
                        content: "fn main() {}".to_string(),
                    },
                ],
                &tool_schema(),
                Some(ToolChoice::None),
                &CancellationToken::new(),
                None,
                RequestOptions::default(),
            )
            .await
            .expect("completes");

    assert_eq!(completion.content, "reading it");
    assert_eq!(completion.reasoning, "thinking hard");
    assert_eq!(completion.finish_reason.as_deref(), Some("stop"));
    assert_eq!(
        completion.usage,
        LlmUsage {
            input: 300,
            cache_read: 256,
            cache_write: 0,
            output: 30,
        }
    );
    assert_eq!(completion.tool_calls.len(), 1);
    assert_eq!(completion.tool_calls[0].function.name, "execute_code");
    assert_eq!(
        completion.tool_calls[0].function.arguments,
        "{\"code\":\"return 4;\"}"
    );

    let requests = captured.lock().expect("captured").clone();
    let request = requests.first().expect("one request");
    assert_eq!(
        request.target(),
        "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
    );
    assert_eq!(request.header("x-goog-api-key"), Some("goog-key"));
    assert!(request.header("authorization").is_none());
    assert_eq!(
        request.body["systemInstruction"]["parts"][0]["text"],
        "frozen prefix"
    );
    assert_eq!(
        request.body["tools"][0]["functionDeclarations"][0]["name"],
        "execute_code"
    );
    // Gemini rejects `additionalProperties`, so the declaration carries only the documented subset.
    assert!(
        request.body["tools"][0]["functionDeclarations"][0]["parameters"]
            .get("additionalProperties")
            .is_none(),
        "{}",
        request.body["tools"][0]["functionDeclarations"][0]["parameters"]
    );
    assert_eq!(
        request.body["tools"][0]["functionDeclarations"][0]["parameters"]["properties"]["code"]["type"],
        "string"
    );
    assert_eq!(
        request.body["toolConfig"]["functionCallingConfig"]["mode"],
        "NONE"
    );
    assert_eq!(request.body["generationConfig"]["maxOutputTokens"], 4096);
    assert_eq!(
        request.body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        1024
    );
    assert_eq!(
        request.body["generationConfig"]["thinkingConfig"]["includeThoughts"],
        true
    );
    let contents = request.body["contents"].as_array().expect("contents");
    assert_eq!(contents[0]["role"], "user");
    assert_eq!(contents[1]["role"], "model");
    assert_eq!(contents[1]["parts"][1]["functionCall"]["name"], "readFile");
    assert_eq!(contents[2]["role"], "user");
    assert_eq!(
        contents[2]["parts"][0]["functionResponse"]["name"],
        "readFile"
    );
}

#[tokio::test]
async fn gemini_errors_inside_the_stream_are_reported_as_provider_errors() {
    let body = event(
        json!({"error":{"code":400,"message":"API key not valid","status":"INVALID_ARGUMENT"}}),
    );
    let (base, _captured) = scripted_server(vec![sse(&body)]).await;
    let config = LlmClientConfig::new(format!("{base}/v1beta"), "gemini-2.5-pro")
        .with_protocol(LlmProtocol::GoogleGemini)
        .with_retries(0, Duration::from_millis(10));
    let err = LlmClient::with_api_key_provider(config, Arc::new(StaticKey(Some("k"))))
        .expect("client")
        .stream_chat(&user("hi"), &[], &CancellationToken::new())
        .await
        .expect_err("provider error");
    assert!(
        matches!(err, LlmError::Provider(ref message) if message.contains("API key not valid")),
        "{err:?}"
    );
}

#[tokio::test]
async fn anthropic_rejects_a_thinking_budget_that_leaves_no_output_room() {
    let config = LlmClientConfig::new("http://127.0.0.1:1", "claude-sonnet-4")
        .with_protocol(LlmProtocol::AnthropicMessages)
        .with_max_tokens(1024);
    let mut config = config;
    config.thinking_budget_tokens = Some(2048);
    let client =
        LlmClient::with_api_key_provider(config, Arc::new(StaticKey(Some("k")))).expect("client");
    let err = client
        .stream_chat(&user("hi"), &[], &CancellationToken::new())
        .await
        .expect_err("max_tokens must exceed the thinking budget");
    assert!(matches!(err, LlmError::InvalidConfig(_)), "{err:?}");
    assert!(err.to_string().contains("thinking_budget_tokens"), "{err}");
}

#[tokio::test]
async fn rate_limits_and_server_errors_are_retried_until_success() {
    let (base, captured) = scripted_server(vec![
        status_only(429, "retry-after: 0\r\n"),
        status_only(503, ""),
        sse(&format!(
            "{}data: [DONE]\n\n",
            event(
                json!({"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]})
            )
        )),
    ])
    .await;
    let completion = client(&format!("{base}/v1"), LlmProtocol::OpenAiChat, 2)
        .stream_chat(&user("hi"), &[], &CancellationToken::new())
        .await
        .expect("third attempt succeeds");
    assert_eq!(completion.content, "done");
    assert_eq!(captured.lock().expect("captured").len(), 3);
}

#[tokio::test]
async fn client_errors_fail_fast_and_retries_are_bounded() {
    let (base, captured) = scripted_server(vec![status_only(401, "")]).await;
    let err = client(&format!("{base}/v1"), LlmProtocol::OpenAiChat, 3)
        .stream_chat(&user("hi"), &[], &CancellationToken::new())
        .await
        .expect_err("401 is not retried");
    assert!(matches!(err, LlmError::HttpStatus(401)), "{err:?}");
    assert_eq!(captured.lock().expect("captured").len(), 1);

    let (base, captured) = scripted_server(vec![status_only(500, ""), status_only(500, "")]).await;
    let err = client(&format!("{base}/v1"), LlmProtocol::OpenAiChat, 1)
        .stream_chat(&user("hi"), &[], &CancellationToken::new())
        .await
        .expect_err("retries exhausted");
    assert!(matches!(err, LlmError::HttpStatus(500)), "{err:?}");
    assert_eq!(captured.lock().expect("captured").len(), 2);
}

#[tokio::test]
async fn retry_waits_release_the_io_slot_and_each_attempt_takes_a_fresh_one() {
    let body = format!(
        "{}data: [DONE]\n\n",
        event(json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]}))
    );
    let (base, captured) = scripted_server(vec![status_only(500, ""), sse(&body)]).await;
    let io = RecordingIo::default();
    let mut client = client(&format!("{base}/v1"), LlmProtocol::OpenAiChat, 1);
    client.io = Arc::new(io.clone());

    let completion = client
        .stream_chat(&user("hi"), &[], &CancellationToken::new())
        .await
        .expect("the retry succeeds");
    assert_eq!(completion.content, "ok");
    assert_eq!(captured.lock().expect("captured").len(), 2);

    assert_eq!(
        io.0.acquisitions.load(Ordering::SeqCst),
        2,
        "one slot per HTTP attempt"
    );
    assert_eq!(
        io.0.peak.load(Ordering::SeqCst),
        1,
        "attempts never overlap"
    );
    assert_eq!(
        *io.0.outcomes.lock().expect("outcomes"),
        vec![
            (
                AttemptOutcome::Retryable {
                    status: Some(500),
                    retry_after: None
                },
                0
            ),
            (AttemptOutcome::Success, 1),
        ],
        "a retry is recorded after its slot is released; a success while it streams"
    );
}

/// [`AttemptIo`] that tracks live slots and what each recorded outcome observed.
#[derive(Debug, Clone, Default)]
struct RecordingIo(Arc<RecordingIoState>);

#[derive(Debug, Default)]
struct RecordingIoState {
    live: AtomicUsize,
    peak: AtomicUsize,
    acquisitions: AtomicUsize,
    outcomes: Mutex<Vec<(AttemptOutcome, usize)>>,
}

#[derive(Debug)]
struct LiveSlot(Arc<RecordingIoState>);

impl Drop for LiveSlot {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::SeqCst);
    }
}

impl AttemptIo for RecordingIo {
    fn acquire<'a>(
        &'a self,
        _key: &'a aimd::AttemptKey,
        _cancel: &'a CancellationToken,
    ) -> AttemptIoFuture<'a> {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            state.acquisitions.fetch_add(1, Ordering::SeqCst);
            let live = state.live.fetch_add(1, Ordering::SeqCst) + 1;
            state.peak.fetch_max(live, Ordering::SeqCst);
            Ok(AttemptSlot::new(LiveSlot(state)))
        })
    }

    fn record(&self, _key: &aimd::AttemptKey, outcome: AttemptOutcome) {
        let live = self.0.live.load(Ordering::SeqCst);
        self.0
            .outcomes
            .lock()
            .expect("outcomes")
            .push((outcome, live));
    }
}

#[tokio::test]
async fn a_silent_endpoint_hits_the_idle_timeout() {
    let (base, _captured) = scripted_server(vec!["HANG".to_string()]).await;
    let started = Instant::now();
    let err = client(&format!("{base}/v1"), LlmProtocol::OpenAiChat, 0)
        .stream_chat(&user("hi"), &[], &CancellationToken::new())
        .await
        .expect_err("silent endpoint");
    assert!(matches!(err, LlmError::IdleTimeout(_)), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn probes_read_the_protocols_own_model_listing() {
    let (base, captured) = scripted_server(vec![json_response(
        &json!({"data":[{"id":"gpt-5"},{"id":"gpt-5-mini"}]}),
    )])
    .await;
    let config = LlmClientConfig::new(format!("{base}/v1"), "gpt-5");
    let report = LlmClient::with_api_key_provider(config, Arc::new(StaticKey(Some("k"))))
        .expect("client")
        .probe()
        .await
        .expect("probe");
    assert_eq!(report.protocol, LlmProtocol::OpenAiChat);
    assert!(report.key_found);
    assert_eq!(report.model_listed, Some(true));
    assert_eq!(report.models.len(), 2);
    assert_eq!(captured.lock().expect("captured")[0].target(), "/v1/models");

    let (base, captured) = scripted_server(vec![json_response(
        &json!({"data":[{"id":"claude-sonnet-4"}],"has_more":false}),
    )])
    .await;
    let config = LlmClientConfig::new(base.clone(), "claude-sonnet-4")
        .with_protocol(LlmProtocol::AnthropicMessages);
    let report = LlmClient::with_api_key_provider(config, Arc::new(StaticKey(Some("k"))))
        .expect("client")
        .probe()
        .await
        .expect("probe");
    assert_eq!(report.protocol, LlmProtocol::AnthropicMessages);
    assert_eq!(report.model_listed, Some(true));
    let request = captured.lock().expect("captured")[0].clone();
    assert_eq!(request.target(), "/v1/models");
    assert_eq!(request.header("x-api-key"), Some("k"));
    assert_eq!(request.header("anthropic-version"), Some("2023-06-01"));

    let (base, _captured) = scripted_server(vec![json_response(
        &json!({"models":[{"name":"models/gemini-2.5-pro"},{"name":"models/gemini-2.5-flash"}]}),
    )])
    .await;
    let config = LlmClientConfig::new(format!("{base}/v1beta"), "gemini-2.5-pro")
        .with_protocol(LlmProtocol::GoogleGemini);
    let report = LlmClient::with_api_key_provider(config, Arc::new(StaticKey(Some("k"))))
        .expect("client")
        .probe()
        .await
        .expect("probe");
    assert_eq!(report.protocol, LlmProtocol::GoogleGemini);
    assert_eq!(report.model_listed, Some(true));
    assert_eq!(report.models[0], "gemini-2.5-pro");
}

#[tokio::test]
async fn an_empty_model_listing_reports_the_model_as_unlisted() {
    let (base, _captured) = scripted_server(vec![json_response(&json!({"data": []}))]).await;
    let config = LlmClientConfig::new(format!("{base}/v1"), "gpt-5");
    let report = LlmClient::with_api_key_provider(config, Arc::new(StaticKey(Some("k"))))
        .expect("client")
        .probe()
        .await
        .expect("probe");
    assert_eq!(report.models, Vec::<String>::new());
    assert_eq!(report.model_listed, Some(false));
}

#[tokio::test]
async fn a_protocol_without_a_model_listing_still_probes_as_reachable() {
    let (base, _captured) = scripted_server(vec![status_only(404, "")]).await;
    let config =
        LlmClientConfig::new(base, "claude-sonnet-4").with_protocol(LlmProtocol::AnthropicMessages);
    let report = LlmClient::with_api_key_provider(config, Arc::new(StaticKey(Some("k"))))
        .expect("client")
        .probe()
        .await
        .expect("reachable");
    assert_eq!(report.models, Vec::<String>::new());
    assert_eq!(report.model_listed, None);
    assert!(report.key_found);

    let (base, _captured) = scripted_server(vec![status_only(401, "")]).await;
    let config =
        LlmClientConfig::new(base, "claude-sonnet-4").with_protocol(LlmProtocol::AnthropicMessages);
    let err = LlmClient::with_api_key_provider(config, Arc::new(StaticKey(Some("k"))))
        .expect("client")
        .probe()
        .await
        .expect_err("401 is a real authentication failure");
    assert!(matches!(err, LlmError::HttpStatus(401)), "{err:?}");
}

#[tokio::test]
async fn key_sources_read_files_and_commands_without_storing_them_in_config() {
    let tmp = tempfile::tempdir().expect("tmp");
    let file = tmp.path().join("key");
    std::fs::write(&file, "sk-file\nignored\n").expect("write");
    let from_file = SourceApiKeyProvider::new(ApiKeySource::File { path: file });
    assert_eq!(from_file.api_key().await.as_deref(), Some("sk-file"));

    let from_command = SourceApiKeyProvider::new(ApiKeySource::Command {
        argv: vec!["/bin/echo".to_string(), "sk-command".to_string()],
    });
    assert_eq!(from_command.api_key().await.as_deref(), Some("sk-command"));

    let missing = SourceApiKeyProvider::new(ApiKeySource::File {
        path: tmp.path().join("absent"),
    });
    assert_eq!(missing.api_key().await, None);
    assert_eq!(
        ApiKeySource::Command {
            argv: vec!["security".to_string(), "secret".to_string()]
        }
        .describe(),
        "command:security"
    );
}

#[tokio::test]
async fn a_stored_config_key_is_sent_as_the_bearer_token() {
    let (base, captured) = scripted_server(vec![sse(&format!(
        "{}data: [DONE]\n\n",
        event(json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2}}))
    ))])
    .await;
    let key = gateway_key();
    let mut llm = workbee_core::LlmConfig {
        base_url: Some(format!("{base}/v1")),
        model: "group/workbee".to_string(),
        api_key: Some(workbee_core::PlaintextApiKey::new(key.clone())),
        max_retries: 0,
        ..workbee_core::LlmConfig::default()
    };
    llm.api_key_env = None;
    let endpoint = llm
        .resolve(workbee_core::PolicyProfile::Scout, None)
        .expect("endpoint");
    let config = LlmClientConfig::from_resolved(&endpoint);
    let client = LlmClient::new(config).expect("client");
    client
        .stream_chat_with(
            &user("hi"),
            &tool_schema(),
            None,
            &CancellationToken::new(),
            None,
            RequestOptions::default(),
        )
        .await
        .expect("completes");

    let requests = captured.lock().expect("captured").clone();
    let request = requests.first().expect("one request");
    assert_eq!(
        request.header("authorization"),
        Some(format!("Bearer {key}").as_str()),
        "the stored key authenticates the request"
    );
}

#[test]
fn an_exported_key_outranks_the_stored_one_and_a_blank_export_falls_through() {
    let stored = workbee_core::PlaintextApiKey::new(gateway_key());
    assert_eq!(
        pick_key(Some("exported-key"), &stored).as_deref(),
        Some("exported-key")
    );
    assert_eq!(
        pick_key(Some("   "), &stored).as_deref(),
        Some(gateway_key().as_str()),
        "a variable that exports whitespace must not win"
    );
    assert_eq!(
        pick_key(None, &stored).as_deref(),
        Some(gateway_key().as_str())
    );
    let blank = workbee_core::PlaintextApiKey::new("  ");
    assert_eq!(pick_key(None, &blank), None);
    assert_eq!(
        pick_key(Some("  exported  "), &blank).as_deref(),
        Some("exported"),
        "the exported key is trimmed like every other source"
    );
}

#[tokio::test]
async fn a_key_from_config_is_read_and_an_exported_variable_still_wins() {
    let key = workbee_core::PlaintextApiKey::new(format!("  {}  ", gateway_key()));
    let stored = SourceApiKeyProvider::new(ApiKeySource::EnvThenStored {
        // A variable no test or shell exports, so the stored key is what answers.
        env: "WORKBEE_TEST_STORED_KEY_ONLY".to_string(),
        key: key.clone(),
    });
    assert_eq!(
        stored.api_key().await.as_deref(),
        Some(gateway_key().as_str())
    );

    // A blank stored key never authenticates.
    let blank = SourceApiKeyProvider::new(ApiKeySource::EnvThenStored {
        env: "WORKBEE_TEST_STORED_KEY_ONLY".to_string(),
        key: workbee_core::PlaintextApiKey::new("   "),
    });
    assert_eq!(blank.api_key().await, None);

    // The description names the variable and the masked key, never the key itself.
    assert_eq!(
        ApiKeySource::EnvThenStored {
            env: "WORKBEE_TEST_STORED_KEY_ONLY".to_string(),
            key,
        }
        .describe(),
        format!(
            "env:WORKBEE_TEST_STORED_KEY_ONLY|config:{}",
            workbee_core::PlaintextApiKey::new(gateway_key()).masked()
        )
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_hung_key_command_is_killed_without_blocking_the_runtime() {
    let provider = SourceApiKeyProvider::new(ApiKeySource::Command {
        argv: vec!["/bin/sleep".to_string(), "30".to_string()],
    })
    .with_command_timeout(Duration::from_millis(200));
    // On a single-threaded runtime a blocking lookup would starve this ticker.
    let ticks = Arc::new(AtomicUsize::new(0));
    let ticker = {
        let ticks = Arc::clone(&ticks);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(20)).await;
                ticks.fetch_add(1, Ordering::Relaxed);
            }
        })
    };
    let started = Instant::now();
    assert_eq!(provider.api_key().await, None);
    ticker.abort();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(ticks.load(Ordering::Relaxed) >= 3);
}

#[tokio::test]
async fn concurrent_lookups_on_a_cold_cache_run_the_key_command_once() {
    let tmp = tempfile::tempdir().expect("tmp");
    let runs = tmp.path().join("runs");
    let script = format!("echo run >> '{}'; sleep 0.2; echo sk-once", runs.display());
    let provider = Arc::new(SourceApiKeyProvider::new(ApiKeySource::Command {
        argv: vec!["/bin/sh".to_string(), "-c".to_string(), script],
    }));
    let lookups = (0..8).map(|_| {
        let provider = Arc::clone(&provider);
        tokio::spawn(async move { provider.api_key().await })
    });
    for lookup in lookups.collect::<Vec<_>>() {
        assert_eq!(lookup.await.expect("join").as_deref(), Some("sk-once"));
    }
    let count = std::fs::read_to_string(&runs)
        .expect("runs")
        .lines()
        .count();
    assert_eq!(count, 1, "the command ran {count} times");
}

/// One system turn plus one user turn, the shape the Agent Loop sends.
fn system_and_user(system: &str, user: &str) -> Vec<ChatMessage> {
    vec![
        ChatMessage::System {
            content: system.to_string(),
        },
        ChatMessage::User {
            content: user.to_string(),
            images: Vec::new(),
        },
    ]
}

#[tokio::test]
async fn chat_requests_keep_the_legacy_body_without_explicit_cache_control() {
    let body = format!(
        "{}data: [DONE]\n\n",
        event(json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]}))
    );
    let (base, captured) = scripted_server(vec![sse(&body)]).await;
    let config = LlmClientConfig::new(format!("{base}/v1"), "gpt-5")
        .with_retries(0, Duration::from_millis(10));
    LlmClient::with_api_key_provider(config, Arc::new(StaticKey(Some("k"))))
        .expect("client")
        .stream_chat_with(
            &system_and_user("frozen prefix", "do the task"),
            &tool_schema(),
            None,
            &CancellationToken::new(),
            None,
            RequestOptions::default(),
        )
        .await
        .expect("completes");

    let requests = captured.lock().expect("captured").clone();
    let body = &requests[0].body;
    assert!(body["messages"][0]["content"].is_string());
    assert!(body["tools"][0].get("cache_control").is_none());
    assert!(!body.to_string().contains("cache_control"));
}

#[tokio::test]
async fn anthropic_ephemeral_marks_the_system_prefix_and_last_tool_on_chat_requests() {
    let body = format!(
        "{}data: [DONE]\n\n",
        event(json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]}))
    );
    let (base, captured) = scripted_server(vec![sse(&body)]).await;
    let mut config = LlmClientConfig::new(format!("{base}/v1"), "gpt-5")
        .with_retries(0, Duration::from_millis(10));
    config.cache_control_mode = CacheControlMode::AnthropicEphemeral;
    let mut tools = tool_schema();
    tools.push(json!({
        "name": "search_tools",
        "description": "Search tools",
        "parameters": { "type": "object", "properties": {} },
    }));
    LlmClient::with_api_key_provider(config, Arc::new(StaticKey(Some("k"))))
        .expect("client")
        .stream_chat_with(
            &system_and_user("frozen prefix", "do the task"),
            &tools,
            None,
            &CancellationToken::new(),
            None,
            RequestOptions::default(),
        )
        .await
        .expect("completes");

    let requests = captured.lock().expect("captured").clone();
    let body = &requests[0].body;
    assert_eq!(body["messages"][0]["content"][0]["type"], "text");
    assert_eq!(body["messages"][0]["content"][0]["text"], "frozen prefix");
    assert_eq!(
        body["messages"][0]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );
    assert_eq!(body["messages"][1]["content"], "do the task");
    assert_eq!(body["tools"][1]["cache_control"]["type"], "ephemeral");
    assert!(body["tools"][0].get("cache_control").is_none());
}

#[tokio::test]
async fn anthropic_cache_control_off_omits_every_breakpoint() {
    let body = format!("{}data: [DONE]\n\n", event(json!({"type":"message_stop"})));
    let (base, captured) = scripted_server(vec![sse(&body)]).await;
    let mut config = LlmClientConfig::new(format!("{base}/v1"), "claude-sonnet-4")
        .with_protocol(LlmProtocol::AnthropicMessages)
        .with_retries(0, Duration::from_millis(10));
    config.cache_control_mode = CacheControlMode::Off;
    LlmClient::with_api_key_provider(config, Arc::new(StaticKey(Some("k"))))
        .expect("client")
        .stream_chat_with(
            &[
                ChatMessage::System {
                    content: "frozen prefix".to_string(),
                },
                ChatMessage::User {
                    content: "read".to_string(),
                    images: Vec::new(),
                },
                ChatMessage::Tool {
                    tool_call_id: "call_0".to_string(),
                    content: "output".to_string(),
                },
                ChatMessage::User {
                    content: "summarize".to_string(),
                    images: Vec::new(),
                },
            ],
            &tool_schema(),
            None,
            &CancellationToken::new(),
            None,
            RequestOptions::default(),
        )
        .await
        .expect("completes");

    let requests = captured.lock().expect("captured").clone();
    let body = &requests[0].body;
    assert!(body["system"][0].get("cache_control").is_none());
    assert!(body["tools"][0].get("cache_control").is_none());
    assert!(
        !body["messages"].to_string().contains("cache_control"),
        "{}",
        body["messages"]
    );
}

#[test]
fn prefix_guard_new_matches_the_serialized_system_message_and_tools() {
    use workbee_core::prompt::{frozen_prefix_wire_bytes, prefix_wire_bytes};
    use workbee_core::{
        FrozenPrefix, LoadedRules, PrefixHashGuard, RulesSource, format_blake3_hash,
    };

    let rules = LoadedRules {
        source: RulesSource::None,
        path: None,
        content: String::new(),
        content_hash: format_blake3_hash(b""),
        estimated_tokens: 0,
        truncated: false,
        warnings: Vec::new(),
    };
    let prefix = FrozenPrefix::assemble_default(&rules, "workbee");
    let tools: Vec<Value> = serde_json::from_str(&prefix.tools_schema_json).expect("tools");
    let message = ChatMessage::System {
        content: prefix.render_system_message(),
    };
    let direct = prefix_wire_bytes(&message, &tools).expect("bytes");
    assert_eq!(frozen_prefix_wire_bytes(&prefix), direct);
    assert_eq!(
        PrefixHashGuard::new(&prefix).expected_hash(),
        format_blake3_hash(&direct)
    );
}

#[test]
fn prefix_guard_hashes_the_serialized_system_turn_and_tool_schema() {
    use workbee_core::prompt::prefix_wire_bytes;
    use workbee_core::{PrefixCheckResult, PrefixHashGuard};

    let tools = tool_schema();
    let system = ChatMessage::System {
        content: "frozen prefix".to_string(),
    };
    let baseline = prefix_wire_bytes(&system, &tools).expect("bytes");
    let mut guard = PrefixHashGuard::from_wire_bytes(baseline);

    let sent = prefix_wire_bytes(&system, &tools).expect("bytes");
    assert_eq!(
        guard.check_bytes(&sent),
        PrefixCheckResult::Stable {
            hash: guard.expected_hash().to_string()
        }
    );
    assert_eq!(guard.drift_count(), 0);

    // Injecting a change into the system turn — the first message actually serialized onto the
    // wire — must be reported as real drift.
    let tampered = ChatMessage::System {
        content: "frozen prefix (rewritten)".to_string(),
    };
    let tampered_bytes = prefix_wire_bytes(&tampered, &tools).expect("bytes");
    assert!(matches!(
        guard.check_bytes(&tampered_bytes),
        PrefixCheckResult::Drifted { drift_count: 1, .. }
    ));
    assert_eq!(guard.drift_count(), 1);
}

/// Minimal HTTP/1.1 keeper: accepts one connection, answers `turns` requests on it, and counts
/// accepted connections so a test can prove the pool was reused.
async fn keep_alive_server(turns: usize) -> (String, Arc<AtomicUsize>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let accepted = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&accepted);
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        counter.fetch_add(1, Ordering::SeqCst);
        let mut buffer: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        for _ in 0..turns {
            let head_end = loop {
                if let Some(position) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                    break position;
                }
                let Ok(n) = socket.read(&mut chunk).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                buffer.extend_from_slice(&chunk[..n]);
            };
            let head = String::from_utf8_lossy(&buffer[..head_end]).to_string();
            let content_length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap_or(0))
                })
                .unwrap_or(0);
            while buffer.len() < head_end + 4 + content_length {
                let Ok(n) = socket.read(&mut chunk).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                buffer.extend_from_slice(&chunk[..n]);
            }
            buffer.drain(..head_end + 4 + content_length);

            let body = event(json!({
                "choices": [{"index": 0, "delta": {"content": "ok"}, "finish_reason": "stop"}]
            }));
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            );
            if socket.write_all(response.as_bytes()).await.is_err() {
                return;
            }
            let _ = socket.flush().await;
        }
        // Keep the socket open so the client's pool still holds it when the test asserts.
        tokio::time::sleep(Duration::from_millis(200)).await;
    });
    (format!("http://{addr}"), accepted)
}

#[tokio::test]
async fn llm_clients_sharing_one_pooled_client_reuse_the_tcp_connection() {
    let (base, accepted) = keep_alive_server(2).await;
    let http = pooled_http_client(Duration::from_secs(5)).expect("pooled client");
    let build = |http| {
        LlmClient::with_api_key_provider_and_http(
            LlmClientConfig::new(&base, "mock").with_stream_idle_timeout(Duration::from_secs(1)),
            Arc::new(StaticKey(Some("k"))),
            http,
            Arc::new(UnboundedAttemptIo),
        )
        .expect("client")
    };
    let first = build(http.clone());
    let second = build(http);

    for (client, text) in [(first, "one"), (second, "two")] {
        client
            .stream_chat(&user(text), &[], &CancellationToken::new())
            .await
            .expect("turn completes");
    }

    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "both turns must reuse one pooled TCP connection"
    );
}

/// [`AttemptIo`] backed by a real AIMD registry, like the broker's scheduler wiring.
#[derive(Debug, Clone)]
struct AimdIo(Arc<aimd::AimdBuckets>);

impl AttemptIo for AimdIo {
    fn acquire<'a>(
        &'a self,
        key: &'a aimd::AttemptKey,
        cancel: &'a CancellationToken,
    ) -> AttemptIoFuture<'a> {
        Box::pin(async move { self.0.acquire(key, cancel).await.map(AttemptSlot::new) })
    }

    fn record(&self, key: &aimd::AttemptKey, outcome: AttemptOutcome) {
        self.0.record(key, outcome);
    }

    fn paces_rate_limits(&self) -> bool {
        true
    }
}

fn aimd_io(initial: usize, cooldown: Duration) -> AimdIo {
    AimdIo(Arc::new(aimd::AimdBuckets::new(aimd::AimdConfig {
        max_concurrency: 8,
        initial_concurrency: initial,
        cooldown,
        jitter: Duration::ZERO,
    })))
}

#[tokio::test]
async fn a_429_waits_for_the_bucket_cooldown_instead_of_the_per_request_backoff() {
    let body = format!(
        "{}data: [DONE]\n\n",
        event(json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]}))
    );
    let (base, captured) =
        scripted_server(vec![status_only(429, "retry-after: 1\r\n"), sse(&body)]).await;
    let io = aimd_io(0, Duration::from_millis(50));
    let buckets = Arc::clone(&io.0);
    let mut client = client(&format!("{base}/v1"), LlmProtocol::OpenAiChat, 1);
    client.io = Arc::new(io);

    let started = Instant::now();
    let completion = client
        .stream_chat(&user("hi"), &[], &CancellationToken::new())
        .await
        .expect("the retry succeeds");
    assert_eq!(completion.content, "ok");
    assert_eq!(captured.lock().expect("captured").len(), 2);
    assert!(
        started.elapsed() >= Duration::from_millis(900),
        "the 1s Retry-After cooldown governs, not the 10ms backoff: waited {:?}",
        started.elapsed()
    );
    let key = aimd::AttemptKey::new(&format!("{base}/v1"), Some("test-key"), "mock");
    let status = buckets.status_for(&key);
    assert_eq!(status.cwnd, 4, "one 429 halves the initial window of 8");
    assert_eq!(status.halvings, 1);
}

#[tokio::test]
async fn a_5xx_still_uses_the_single_request_exponential_backoff() {
    let body = format!(
        "{}data: [DONE]\n\n",
        event(json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]}))
    );
    let (base, _captured) = scripted_server(vec![status_only(503, ""), sse(&body)]).await;
    let config = LlmClientConfig::new(format!("{base}/v1"), "mock")
        .with_retries(1, Duration::from_millis(300));
    let client =
        LlmClient::with_api_key_provider(config, Arc::new(StaticKey(Some("k")))).expect("client");

    let started = Instant::now();
    client
        .stream_chat(&user("hi"), &[], &CancellationToken::new())
        .await
        .expect("the retry succeeds");
    assert!(
        started.elapsed() >= Duration::from_millis(250),
        "the 300ms backoff must still apply to 5xx: waited {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn completion_attempts_of_one_bee_carry_one_user_agent_and_one_session_header() {
    let body = format!(
        "{}data: [DONE]\n\n",
        event(json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]}))
    );
    // The first attempt is retried, so the header must survive across HTTP attempts too.
    let (base, captured) = scripted_server(vec![
        status_only(429, "retry-after: 0\r\n"),
        sse(&body),
        sse(&body),
    ])
    .await;
    let client = client(&format!("{base}/v1"), LlmProtocol::OpenAiChat, 1).for_session("bee-1");
    let cancel = CancellationToken::new();
    client
        .stream_chat(&user("first"), &[], &cancel)
        .await
        .expect("first turn");
    client
        .stream_chat(&user("second"), &[], &cancel)
        .await
        .expect("second turn");

    let requests = captured.lock().expect("captured").clone();
    assert_eq!(requests.len(), 3, "one retry plus two successful turns");
    for request in &requests {
        let agent = request.header("user-agent").expect("user-agent");
        assert!(
            agent.starts_with("workbee/"),
            "unexpected user-agent: {agent}"
        );
        assert_eq!(request.headers(MAGPIE_SESSION_HEADER), vec!["bee-1"]);
    }
}

#[tokio::test]
async fn different_bees_send_different_magpie_session_ids() {
    let body = format!(
        "{}data: [DONE]\n\n",
        event(json!({"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]}))
    );
    let (base, captured) = scripted_server(vec![sse(&body), sse(&body)]).await;
    let base = format!("{base}/v1");
    let first = client(&base, LlmProtocol::OpenAiChat, 0).for_session("bee-alpha");
    let second = client(&base, LlmProtocol::OpenAiChat, 0).for_session("bee-beta");
    first
        .stream_chat(&user("a"), &[], &CancellationToken::new())
        .await
        .expect("first bee's turn");
    second
        .stream_chat(&user("b"), &[], &CancellationToken::new())
        .await
        .expect("second bee's turn");

    let requests = captured.lock().expect("captured").clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].header(MAGPIE_SESSION_HEADER), Some("bee-alpha"));
    assert_eq!(requests[1].header(MAGPIE_SESSION_HEADER), Some("bee-beta"));
}

#[tokio::test]
async fn probe_identifies_workbee_but_never_claims_a_bee_session() {
    let (base, captured) =
        scripted_server(vec![json_response(&json!({"data": [{"id": "mock"}]}))]).await;
    let client = client(&format!("{base}/v1"), LlmProtocol::OpenAiChat, 0).for_session("bee-probe");
    let report = client.probe().await.expect("probe");
    assert_eq!(report.models, vec!["mock"]);

    let requests = captured.lock().expect("captured").clone();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .header("user-agent")
            .expect("user-agent")
            .starts_with("workbee/")
    );
    assert_eq!(requests[0].header(MAGPIE_SESSION_HEADER), None);
}

fn with_one_image(text: &str) -> Vec<ChatMessage> {
    let mut messages = system_and_user("frozen prefix", text);
    if let ChatMessage::User { images, .. } = &mut messages[1] {
        *images = vec![ImagePart {
            mime: "image/png".to_string(),
            bytes: b"PNG".to_vec(),
            sha256: "a".repeat(64),
        }];
    }
    messages
}

fn body_string(body: &Value) -> String {
    serde_json::to_string(body).expect("body serializes")
}

#[test]
fn text_only_requests_keep_their_exact_legacy_wire_bytes() {
    let config = LlmClientConfig::new("http://127.0.0.1:1/v1", "mock");
    let messages = system_and_user("frozen prefix", "do the task");
    let tools = tool_schema();
    let cases = [
        (
            super::openai_chat::prepare(
                &config,
                &messages,
                &tools,
                None,
                RequestOptions::default(),
            )
            .expect("chat"),
            r#"{"messages":[{"content":"frozen prefix","role":"system"},{"content":"do the task","role":"user"}],"model":"mock","stream":true,"stream_options":{"include_usage":true},"tools":[{"description":"Run JavaScript","name":"execute_code","parameters":{"additionalProperties":false,"properties":{"code":{"type":"string"}},"required":["code"],"type":"object"},"type":"function"}]}"#,
        ),
        (
            super::openai_responses::prepare(&config, &messages, &tools, None).expect("responses"),
            r#"{"input":[{"content":"do the task","role":"user"}],"instructions":"frozen prefix","model":"mock","stream":true,"tools":[{"description":"Run JavaScript","name":"execute_code","parameters":{"additionalProperties":false,"properties":{"code":{"type":"string"}},"required":["code"],"type":"object"},"type":"function"}]}"#,
        ),
        (
            super::anthropic_messages::prepare(
                &config,
                &messages,
                &tools,
                None,
                RequestOptions::default(),
            )
            .expect("anthropic"),
            r#"{"max_tokens":8192,"messages":[{"content":[{"text":"do the task","type":"text"}],"role":"user"}],"model":"mock","stream":true,"system":[{"cache_control":{"type":"ephemeral"},"text":"frozen prefix","type":"text"}],"tools":[{"cache_control":{"type":"ephemeral"},"description":"Run JavaScript","input_schema":{"additionalProperties":false,"properties":{"code":{"type":"string"}},"required":["code"],"type":"object"},"name":"execute_code"}]}"#,
        ),
        (
            super::google_gemini::prepare(&config, &messages, &tools, None).expect("gemini"),
            r#"{"contents":[{"parts":[{"text":"do the task"}],"role":"user"}],"systemInstruction":{"parts":[{"text":"frozen prefix"}]},"tools":[{"functionDeclarations":[{"description":"Run JavaScript","name":"execute_code","parameters":{"properties":{"code":{"type":"string"}},"required":["code"],"type":"object"}}]}]}"#,
        ),
    ];
    // Compare parsed values: key order depends on whether a workspace crate
    // enables serde_json's `preserve_order`, but every key and value must match.
    for (index, (prepared, expected)) in cases.iter().enumerate() {
        let expected: Value = serde_json::from_str(expected).expect("expected body parses");
        assert_eq!(
            prepared.body,
            expected,
            "protocol {index} changed its text-only request body: {}",
            body_string(&prepared.body)
        );
    }
}

#[test]
fn inline_images_are_encoded_natively_by_every_protocol() {
    let config = LlmClientConfig::new("http://127.0.0.1:1/v1", "mock");
    let messages = with_one_image("review");
    let tools = tool_schema();

    let chat =
        super::openai_chat::prepare(&config, &messages, &tools, None, RequestOptions::default())
            .expect("chat");
    assert_eq!(
        chat.body["messages"][1]["content"][1],
        json!({
            "type": "image_url",
            "image_url": { "url": "data:image/png;base64,UE5H" },
        })
    );
    assert_eq!(chat.body["messages"][0]["content"], "frozen prefix");

    let responses =
        super::openai_responses::prepare(&config, &messages, &tools, None).expect("responses");
    assert_eq!(
        responses.body["input"][0]["content"][1],
        json!({
            "type": "input_image",
            "image_url": "data:image/png;base64,UE5H",
        })
    );
    assert_eq!(responses.body["instructions"], "frozen prefix");

    let anthropic = super::anthropic_messages::prepare(
        &config,
        &messages,
        &tools,
        None,
        RequestOptions::default(),
    )
    .expect("anthropic");
    assert_eq!(
        anthropic.body["messages"][0]["content"][1],
        json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": "image/png",
                "data": "UE5H",
            },
        })
    );

    let gemini = super::google_gemini::prepare(&config, &messages, &tools, None).expect("gemini");
    assert_eq!(
        gemini.body["contents"][0]["parts"][1],
        json!({
            "inline_data": { "mime_type": "image/png", "data": "UE5H" },
        })
    );

    let wire = format!(
        "{} {} {} {}",
        body_string(&chat.body),
        body_string(&responses.body),
        body_string(&anthropic.body),
        body_string(&gemini.body)
    );
    assert!(wire.contains("UE5H"));
    assert!(!wire.contains("504e47"), "raw byte hex must not leak");
}

/// Every `cache_control` marker in one request body, wherever it sits.
fn breakpoint_count(value: &Value) -> usize {
    match value {
        Value::Object(map) => {
            usize::from(map.contains_key("cache_control"))
                + map.values().map(breakpoint_count).sum::<usize>()
        }
        Value::Array(items) => items.iter().map(breakpoint_count).sum(),
        _ => 0,
    }
}

/// One assistant tool call plus its result, the shape a conversation grows by.
fn tool_turn(index: usize) -> Vec<ChatMessage> {
    vec![
        ChatMessage::Assistant {
            content: Some(format!("step {index}")),
            tool_calls: vec![ToolCall {
                id: format!("call_{index}"),
                kind: "function".to_string(),
                function: ToolFunction {
                    name: "readFile".to_string(),
                    arguments: "{\"path\":\"src/lib.rs\"}".to_string(),
                },
            }],
        },
        ChatMessage::Tool {
            tool_call_id: format!("call_{index}"),
            content: format!("output {index}"),
        },
    ]
}

#[test]
fn anthropic_ephemeral_chat_requests_roll_the_breakpoint_with_each_turn() {
    let mut config = LlmClientConfig::new("http://127.0.0.1:1/v1", "mock");
    config.cache_control_mode = CacheControlMode::AnthropicEphemeral;
    let tools = tool_schema();
    let mut messages = vec![
        ChatMessage::System {
            content: "frozen prefix".to_string(),
        },
        ChatMessage::User {
            content: "do the task".to_string(),
            images: Vec::new(),
        },
    ];
    for turn in 0..3 {
        messages.extend(tool_turn(turn));
        let body = super::openai_chat::prepare(
            &config,
            &messages,
            &tools,
            None,
            RequestOptions::default(),
        )
        .expect("chat")
        .body;
        let conversation = body["messages"].as_array().expect("messages");
        // The second-newest conversation message is the last turn the next request repeats.
        let rolling = 2 * turn + 2;
        assert_eq!(conversation.len(), rolling + 2, "turn {turn}");
        assert_eq!(
            conversation[rolling]["content"],
            json!([{
                "type": "text",
                "text": format!("step {turn}"),
                "cache_control": { "type": "ephemeral" },
            }]),
            "turn {turn} must mark the last stable turn"
        );
        for (index, message) in conversation.iter().enumerate() {
            if index == 0 || index == rolling {
                continue;
            }
            assert!(
                message["content"].is_string(),
                "turn {turn} message {index} must keep its plain body: {message}"
            );
        }
        // The system block, the last tool definition, and the rolling turn.
        assert_eq!(breakpoint_count(&body), 3, "turn {turn}");
    }

    // The default mode never emits a breakpoint, so its request stays byte-identical.
    let plain = LlmClientConfig::new("http://127.0.0.1:1/v1", "mock");
    let body =
        super::openai_chat::prepare(&plain, &messages, &tools, None, RequestOptions::default())
            .expect("chat")
            .body;
    assert!(!body.to_string().contains("cache_control"));
}

#[test]
fn anthropic_ephemeral_chat_walks_back_over_a_tool_only_turn() {
    let mut config = LlmClientConfig::new("http://127.0.0.1:1/v1", "mock");
    config.cache_control_mode = CacheControlMode::AnthropicEphemeral;
    let messages = vec![
        ChatMessage::System {
            content: "frozen prefix".to_string(),
        },
        ChatMessage::User {
            content: "do the task".to_string(),
            images: Vec::new(),
        },
        ChatMessage::Assistant {
            content: None,
            tool_calls: vec![ToolCall {
                id: "call_0".to_string(),
                kind: "function".to_string(),
                function: ToolFunction {
                    name: "readFile".to_string(),
                    arguments: "{}".to_string(),
                },
            }],
        },
        ChatMessage::Tool {
            tool_call_id: "call_0".to_string(),
            content: "output 0".to_string(),
        },
    ];
    let body = super::openai_chat::prepare(
        &config,
        &messages,
        &tool_schema(),
        None,
        RequestOptions::default(),
    )
    .expect("chat")
    .body;

    // The newest message is the tool result, and the assistant turn before it carries only tool
    // calls, so the marker walks back to the user task: three breakpoints, no empty text block.
    assert_eq!(
        body["messages"][1]["content"][0]["cache_control"]["type"],
        "ephemeral"
    );
    assert_eq!(body["messages"][2]["content"], Value::Null);
    assert_eq!(body["messages"][3]["content"], "output 0");
    assert_eq!(breakpoint_count(&body), 3);
}

#[test]
fn anthropic_ephemeral_chat_marks_a_multimodal_turn_without_reshaping_it() {
    let mut config = LlmClientConfig::new("http://127.0.0.1:1/v1", "mock");
    config.cache_control_mode = CacheControlMode::AnthropicEphemeral;
    let mut messages = with_one_image("review");
    messages.push(ChatMessage::Assistant {
        content: Some("looking".to_string()),
        tool_calls: Vec::new(),
    });
    let body = super::openai_chat::prepare(
        &config,
        &messages,
        &tool_schema(),
        None,
        RequestOptions::default(),
    )
    .expect("chat")
    .body;

    // The image turn is the last stable one: its text and image blocks stay untouched and only
    // the last block of the turn gains the marker.
    assert_eq!(
        body["messages"][1]["content"][0],
        json!({ "type": "text", "text": "review" })
    );
    assert_eq!(
        body["messages"][1]["content"][1],
        json!({
            "type": "image_url",
            "image_url": { "url": "data:image/png;base64,UE5H" },
            "cache_control": { "type": "ephemeral" },
        })
    );
    assert_eq!(body["messages"][2]["content"], "looking");
    assert_eq!(breakpoint_count(&body), 3);
}

#[test]
fn chat_marks_the_compaction_anchor_without_duplicating_the_rolling_breakpoint() {
    let mut config = LlmClientConfig::new("http://127.0.0.1:1/v1", "mock");
    config.cache_control_mode = CacheControlMode::AnthropicEphemeral;
    let tools = tool_schema();
    let mut messages = vec![
        ChatMessage::System {
            content: "frozen prefix".to_string(),
        },
        ChatMessage::User {
            content: "do the task".to_string(),
            images: Vec::new(),
        },
        ChatMessage::User {
            content: "[CONTEXT_HANDOFF] objective: read src/lib.rs".to_string(),
            images: Vec::new(),
        },
    ];
    messages.extend(tool_turn(0));

    let body = super::openai_chat::prepare(
        &config,
        &messages,
        &tools,
        None,
        RequestOptions {
            stable_anchor: Some(2),
        },
    )
    .expect("chat")
    .body;
    assert_eq!(
        body["messages"][2]["content"][0]["cache_control"]["type"], "ephemeral",
        "the hand-off turn closes the prefix a compaction rebuilt"
    );
    assert_eq!(
        body["messages"][3]["content"][0]["cache_control"]["type"], "ephemeral",
        "the rolling marker stays on the assistant turn"
    );
    assert_eq!(breakpoint_count(&body), 4);

    // An anchor that already is the rolling turn adds nothing.
    let body = super::openai_chat::prepare(
        &config,
        &messages,
        &tools,
        None,
        RequestOptions {
            stable_anchor: Some(3),
        },
    )
    .expect("chat")
    .body;
    assert_eq!(breakpoint_count(&body), 3);
}

#[test]
fn anthropic_messages_marks_the_compaction_anchor_inside_the_breakpoint_budget() {
    let config = LlmClientConfig::new("http://127.0.0.1:1/v1", "mock")
        .with_protocol(LlmProtocol::AnthropicMessages);
    let mut messages = vec![
        ChatMessage::System {
            content: "frozen prefix".to_string(),
        },
        ChatMessage::User {
            content: "do the task".to_string(),
            images: Vec::new(),
        },
        ChatMessage::User {
            content: "[CONTEXT_HANDOFF] objective: read src/lib.rs".to_string(),
            images: Vec::new(),
        },
    ];
    messages.extend(tool_turn(0));
    let body = super::anthropic_messages::prepare(
        &config,
        &messages,
        &tool_schema(),
        None,
        RequestOptions {
            stable_anchor: Some(2),
        },
    )
    .expect("anthropic")
    .body;

    // Consecutive user messages merge into one turn: [user(task, hand-off), assistant, user].
    assert_eq!(body["messages"][0]["content"][0]["text"], "do the task");
    assert!(
        body["messages"][0]["content"][0]
            .get("cache_control")
            .is_none()
    );
    assert_eq!(
        body["messages"][0]["content"][1]["text"],
        "[CONTEXT_HANDOFF] objective: read src/lib.rs"
    );
    assert_eq!(
        body["messages"][0]["content"][1]["cache_control"]["type"],
        "ephemeral"
    );
    // The rolling marker lands on the last block of the turn before the newest one.
    assert!(
        body["messages"][1]["content"][0]
            .get("cache_control")
            .is_none()
    );
    assert_eq!(
        body["messages"][1]["content"][1]["cache_control"]["type"],
        "ephemeral"
    );
    assert_eq!(breakpoint_count(&body), 4);
}

#[test]
fn anthropic_messages_keeps_one_breakpoint_when_the_anchor_is_the_rolling_turn() {
    let config = LlmClientConfig::new("http://127.0.0.1:1/v1", "mock")
        .with_protocol(LlmProtocol::AnthropicMessages);
    let mut messages = vec![
        ChatMessage::System {
            content: "frozen prefix".to_string(),
        },
        ChatMessage::User {
            content: "do the task".to_string(),
            images: Vec::new(),
        },
    ];
    messages.extend(tool_turn(0));

    // The assistant turn is both the rolling turn and the anchor.
    let body = super::anthropic_messages::prepare(
        &config,
        &messages,
        &tool_schema(),
        None,
        RequestOptions {
            stable_anchor: Some(2),
        },
    )
    .expect("anthropic")
    .body;
    assert_eq!(breakpoint_count(&body), 3);

    // Breakpoints switched off: the anchor cannot resurrect one.
    let mut off = config.clone();
    off.cache_control_mode = CacheControlMode::Off;
    let body = super::anthropic_messages::prepare(
        &off,
        &messages,
        &tool_schema(),
        None,
        RequestOptions {
            stable_anchor: Some(2),
        },
    )
    .expect("anthropic")
    .body;
    assert_eq!(breakpoint_count(&body), 0);
}
