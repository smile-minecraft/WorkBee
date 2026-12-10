//! Offline end-to-end checks for workbee bench driven by a local mock LLM server.
//!
//! The mock binds 127.0.0.1:0 only, so the suite needs a host that allows loopback
//! listeners (the editing sandbox denies them; CI allows them). Scripts replay one
//! OpenAI-compatible SSE response per model request, in bench case order.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

fn workbee() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_workbee"));
    cmd.stdin(Stdio::null());
    cmd
}

#[derive(Debug, Clone)]
struct MockResponse(Vec<Value>);

struct MockServer {
    addr: SocketAddr,
    #[allow(dead_code)]
    requests: Arc<Mutex<Vec<Value>>>,
}

impl MockServer {
    fn start(scripts: Vec<Vec<Value>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let addr = listener.local_addr().expect("mock addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let queue = Arc::new(Mutex::new(
            scripts.into_iter().map(MockResponse).collect::<Vec<_>>(),
        ));
        let seen = Arc::clone(&requests);
        std::thread::spawn(move || {
            for mut socket in listener.incoming().flatten() {
                let seen = Arc::clone(&seen);
                let queue = Arc::clone(&queue);
                std::thread::spawn(move || {
                    let Some(body) = read_body(&mut socket) else {
                        return;
                    };
                    let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    seen.lock().expect("seen").push(parsed);
                    let response = {
                        let mut guard = queue.lock().expect("queue");
                        if guard.is_empty() {
                            Vec::new()
                        } else {
                            guard.remove(0).0
                        }
                    };
                    let payload = chunks_payload(response);
                    let _ = socket.write_all(streaming_response(&payload).as_bytes());
                    let _ = socket.flush();
                });
            }
        });
        Self { addr, requests }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

fn read_body(socket: &mut std::net::TcpStream) -> Option<String> {
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let read = socket.read(&mut chunk).ok()?;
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
                .then(|| value.trim().parse::<usize>().unwrap_or(0))
        })
        .unwrap_or(0);
    while buffer.len() < header_end + 4 + content_length {
        let read = socket.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let body_start = header_end + 4;
    let body_end = (body_start + content_length).min(buffer.len());
    Some(String::from_utf8_lossy(&buffer[body_start..body_end]).to_string())
}

fn streaming_response(payload: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
        payload.len()
    )
}

fn chunks_payload(chunks: Vec<Value>) -> String {
    let mut out = String::new();
    for chunk in chunks {
        out.push_str(&format!("data: {chunk}\n\n"));
    }
    out.push_str("data: [DONE]\n\n");
    out
}

fn text_chunks(text: &str, usage: Value) -> Vec<Value> {
    vec![
        json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":usage}),
    ]
}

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

fn bench_scripts() -> Vec<Vec<Value>> {
    // codemode: execute_code readFiles, then the exact final reply.
    let codemode_code = json!({"code": "return await tools.readFiles({ requests: [{ path: 'src/main.rs' }, { path: 'src/lib.rs' }] });"});
    // editor: editFile uses the edits array shape; then runPreset rg verifies, then final text.
    let edit_code = json!({"code": "await tools.editFile({ path: 'src/calc.rs', edits: [{ oldText: 'value + 1', newText: 'value + 2' }] }); return 'edited';"});
    let verify_code = json!({"code": "return await tools.runPreset({ preset: 'rg', args: ['value \\+ 2', 'src/calc.rs'] });"});
    vec![
        tool_chunks("execute_code", &codemode_code, "", usage(120, 40, 0, 30)),
        text_chunks("bench-ok", usage(80, 20, 0, 5)),
        text_chunks("src/scanner.rs:4", usage(90, 10, 0, 8)),
        tool_chunks("execute_code", &edit_code, "", usage(110, 30, 0, 25)),
        tool_chunks("execute_code", &verify_code, "", usage(70, 0, 0, 20)),
        text_chunks("fixed", usage(60, 0, 0, 4)),
        text_chunks("Bench fixture project.", usage(100, 25, 0, 9)),
    ]
}

fn write_config(home: &std::path::Path, data_dir: &std::path::Path, base_url: &str) {
    let config_dir = home.join(".config").join("workbee");
    std::fs::create_dir_all(&config_dir).expect("config dir");
    let body = format!(
        "[storage]\ndata_dir = \"{}\"\n\n[llm]\nprotocol = \"openai_chat\"\nbase_url = \"{base_url}\"\nmodel = \"mock-bench-model\"\nrequire_api_key = false\nmax_retries = 0\nconnect_timeout_secs = 5\nstream_idle_timeout_secs = 5\n",
        data_dir.display()
    );
    std::fs::write(config_dir.join("config.toml"), body).expect("write config");
}

#[test]
fn bench_all_cases_pass_against_mock_llm() {
    let tmp = tempfile::tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let data_dir = tmp.path().join("data");
    std::fs::create_dir_all(&home).expect("home");
    let server = MockServer::start(bench_scripts());
    let _ = &server;
    write_config(&home, &data_dir, &server.base_url());
    let output_path = tmp.path().join("report.json");
    let mut cmd = workbee();
    // Isolate the broker socket too: without its own runtime dir the bench would
    // attach to the developer's already-running shared broker and its config.
    cmd.env("HOME", &home)
        .env("WORKBEE_RUNTIME_DIR", tmp.path().join("run"))
        .env("WORKBEE_DATA_DIR", data_dir.to_str().expect("utf8"))
        .env_remove("WORKBEE_LLM_API_KEY")
        .env_remove("WORKBEE_LLM_BASE_URL")
        .env_remove("WORKBEE_LLM_MODEL")
        .env_remove("WORKBEE_MAGPIE_URL");
    cmd.arg("bench")
        .arg("--json")
        .arg("--model")
        .arg("mock-bench-model")
        .arg("--timeout-secs")
        .arg("120")
        .arg("--output")
        .arg(&output_path);
    let output = cmd.output().expect("bench run");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(output.status.success(), "bench failed: {stderr}\n{stdout}");
    let report: Value = serde_json::from_str(&stdout).expect("bench JSON");
    assert_eq!(report["schemaVersion"], 1);
    assert_eq!(report["model"], "mock-bench-model");
    assert_eq!(report["passed"], true, "{report}");
    let cases = report["cases"].as_array().expect("cases");
    assert_eq!(cases.len(), 4);
    let names: Vec<&str> = cases.iter().filter_map(|c| c["case"].as_str()).collect();
    assert_eq!(names, vec!["codemode", "scout", "editor", "compliance"]);
    for case in cases {
        assert_eq!(case["passed"], true, "{case}");
        assert_eq!(case["score"], 100, "{case}");
        assert_eq!(case["maxScore"], 100, "{case}");
        assert!(
            case["sessionId"]
                .as_str()
                .is_some_and(|s| s.starts_with("sess_")),
            "{case}"
        );
        // Steps count tool executions: cases the mock answers in plain text report 0.
        let expects_tool_steps = matches!(case["case"].as_str(), Some("codemode" | "editor"));
        let steps = case["steps"].as_u64().expect("steps");
        assert_eq!(steps > 0, expects_tool_steps, "{case}");
        assert!(
            case["tokens"]["input"].as_u64().is_some_and(|v| v > 0),
            "{case}"
        );
        assert!(case["memory"].get("brokerRssBytes").is_some(), "{case}");
    }
    assert_eq!(report["totalScore"], 400);
    assert_eq!(report["maxScore"], 400);
    let written: Value =
        serde_json::from_str(&std::fs::read_to_string(&output_path).expect("report file"))
            .expect("written JSON");
    assert_eq!(written["passed"], true);

    // Nothing is left behind: the fixture repo and the editor case's worktree are removed.
    let fixture = std::path::PathBuf::from(report["fixturePath"].as_str().expect("fixturePath"));
    assert!(!fixture.exists(), "fixture left at {}", fixture.display());
    fn find_named(dir: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
        for entry in std::fs::read_dir(dir).ok()?.flatten() {
            let path = entry.path();
            if path.file_name().is_some_and(|n| n == name) {
                return Some(path);
            }
            if entry.file_type().is_ok_and(|t| t.is_dir())
                && let Some(found) = find_named(&path, name)
            {
                return Some(found);
            }
        }
        None
    }
    assert_eq!(
        find_named(&data_dir, "calc.rs"),
        None,
        "editor worktree left behind"
    );
    let _ = Duration::from_secs(1);
}

#[test]
fn bench_rejects_unknown_case() {
    let tmp = tempfile::tempdir().expect("tmp");
    let output = workbee()
        .env("WORKBEE_RUNTIME_DIR", tmp.path().join("run"))
        .args(["bench", "--cases", "bogus"])
        .output()
        .expect("bench");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unknown bench case"), "{stderr}");
}
