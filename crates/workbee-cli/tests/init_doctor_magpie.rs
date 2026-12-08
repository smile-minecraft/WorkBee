//! End-to-end checks for `workbee init` Magpie detection flags and `workbee doctor`.
//!
//! The fake gateways bind loopback ports, so these tests need a host that allows
//! loopback listeners (the sandbox used for local editing denies them; CI allows them).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn workbee() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_workbee"));
    cmd.stdin(Stdio::null());
    cmd
}

/// One-shot loopback HTTP server on a thread answering with `response`.
fn serve_canned(response: String, requests: usize) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake gateway");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for _ in 0..requests {
            let Ok((mut socket, _)) = listener.accept() else {
                return;
            };
            let mut buf = vec![0u8; 64 * 1024];
            let mut seen = Vec::new();
            let mut head_end = None;
            let mut content_length = 0usize;
            loop {
                let n = socket.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                seen.extend_from_slice(&buf[..n]);
                if head_end.is_none()
                    && let Some(position) = seen.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    head_end = Some(position);
                    let head = String::from_utf8_lossy(&seen[..position]).to_string();
                    content_length = head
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
            let _ = socket.write_all(response.as_bytes());
            let _ = socket.flush();
        }
    });
    format!("http://{addr}")
}

fn http_json(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn dead_loopback() -> String {
    // Bind then drop so the port is closed; probes fail fast instead of hanging.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind probe port");
    let addr = listener.local_addr().expect("addr");
    drop(listener);
    format!("http://{addr}/v1")
}

/// One-shot server that sends `200` headers promising a body, then stalls it.
fn serve_hanging_headers() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind hanging gateway");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        let Ok((mut socket, _)) = listener.accept() else {
            return;
        };
        let mut buf = vec![0u8; 64 * 1024];
        let mut seen = Vec::new();
        while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
            match socket.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => seen.extend_from_slice(&buf[..n]),
            }
        }
        let _ = socket.write_all(
            b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
              content-length: 1024\r\nconnection: close\r\n\r\n",
        );
        let _ = socket.flush();
        std::thread::sleep(Duration::from_secs(30));
    });
    format!("http://{addr}/v1")
}

#[test]
fn init_detects_a_fake_magpie_gateway_and_lists_models_and_route_groups() {
    let body = r#"{"data":[{"id":"group/fast"},{"id":"magpie-model"},{"id":"group/strong"}]}"#;
    let magpie = serve_canned(http_json(body), 1);
    let dead = dead_loopback();
    let tmp = tempfile::tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let output = workbee()
        .env("HOME", &home)
        .env("WORKBEE_MAGPIE_URL", format!("{magpie}/v1"))
        .args([
            "init",
            "-y",
            "--force",
            "--skip-smoke-test",
            "--llm-protocol",
            "openai_chat",
            "--json",
        ])
        .output()
        .expect("init");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("utf8");
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON object");
    assert_eq!(value["ok"], true);
    let endpoints = value["detected_endpoints"].as_array().expect("endpoints");
    assert_eq!(endpoints[0]["name"], "Magpie");
    assert_eq!(endpoints[0]["reachable"], true);
    assert_eq!(endpoints[0]["models"], serde_json::json!(["magpie-model"]));
    assert_eq!(
        endpoints[0]["route_groups"],
        serde_json::json!(["group/fast", "group/strong"])
    );
    let _ = dead;
}

#[test]
fn init_without_a_magpie_gateway_probes_quickly() {
    let tmp = tempfile::tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let started = Instant::now();
    let output = workbee()
        .env("HOME", &home)
        .env("WORKBEE_MAGPIE_URL", dead_loopback())
        .args(["init", "-y", "--force", "--skip-smoke-test", "--json"])
        .output()
        .expect("init");
    let elapsed = started.elapsed();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(elapsed < Duration::from_secs(10), "init took {elapsed:?}");
    let stdout = String::from_utf8(output.stdout).expect("utf8");
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON object");
    let endpoints = value["detected_endpoints"].as_array().expect("endpoints");
    assert_eq!(endpoints[0]["name"], "Magpie");
    assert_eq!(endpoints[0]["reachable"], false);
}

#[test]
fn init_non_interactive_flags_write_a_valid_config_and_json_without_a_key_value() {
    let tmp = tempfile::tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let dead = dead_loopback();
    let key_file = tmp.path().join("llm.key");
    std::fs::write(&key_file, "dummy-key-value-must-not-leak\n").expect("write key file");
    let output = workbee()
        .env("HOME", &home)
        .env("WORKBEE_MAGPIE_URL", &dead)
        .args([
            "init",
            "-y",
            "--force",
            "--skip-smoke-test",
            "--llm-base-url",
            &dead,
            "--llm-model",
            "group/strong",
            "--llm-protocol",
            "openai_responses",
            "--llm-api-key-file",
            key_file.to_str().expect("utf8 path"),
            "--llm-scout-model",
            "group/fast",
            "--llm-verifier-model",
            "group/strong",
            "--json",
        ])
        .output()
        .expect("init");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("utf8");
    assert!(
        !stdout.contains("dummy-key-value-must-not-leak"),
        "{stdout}"
    );
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON object");
    assert_eq!(value["ok"], true);
    assert_eq!(value["llm"]["protocol"], "openai_responses");
    assert_eq!(value["llm"]["profiles"]["scout"], "group/fast");
    assert_eq!(value["llm"]["profiles"]["verifier"], "group/strong");
    let config_path = home.join(".config/workbee/config.toml");
    let raw = std::fs::read_to_string(&config_path).expect("config");
    assert!(!raw.contains("dummy-key-value-must-not-leak"), "{raw}");
    let validated = workbee()
        .env("HOME", &home)
        .arg("config")
        .arg("validate")
        .output()
        .expect("validate");
    assert!(
        validated.status.success(),
        "validate: {}",
        String::from_utf8_lossy(&validated.stderr)
    );
}

#[test]
fn doctor_reports_an_offline_magpie_gateway_with_status_guidance() {
    // The gateway under test is a dead loopback port named through
    // WORKBEE_MAGPIE_URL, never the real 3425: this test must pass whether or
    // not a real Magpie happens to be running on the host. HOME is isolated so
    // a real ~/.config/magpie-workbee/selection.json cannot leak in.
    let tmp = tempfile::tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let data_dir = tmp.path().join("data");
    let dead = dead_loopback();
    let init = workbee()
        .env("HOME", &home)
        .env("WORKBEE_MAGPIE_URL", &dead)
        .args([
            "init",
            "-y",
            "--force",
            "--skip-smoke-test",
            "--data-dir",
            data_dir.to_str().expect("utf8 path"),
            "--llm-base-url",
            &dead,
            "--llm-model",
            "group/fast",
        ])
        .output()
        .expect("init");
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    let doctor = workbee()
        .env("HOME", &home)
        .env("WORKBEE_MAGPIE_URL", &dead)
        .env("WORKBEE_DATA_DIR", data_dir.to_str().expect("utf8 path"))
        .args(["doctor", "--json"])
        .output()
        .expect("doctor");
    assert!(!doctor.status.success(), "offline gateway must fail doctor");
    let stdout = String::from_utf8(doctor.stdout).expect("utf8");
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("doctor JSON");
    let checks = value["checks"].as_array().expect("checks");
    let magpie = checks
        .iter()
        .find(|check| check["name"] == "magpie")
        .expect("magpie check");
    assert_eq!(magpie["level"], "fail");
    let detail = magpie["detail"].as_str().expect("detail");
    assert!(detail.contains("Magpie App"), "{detail}");
    assert!(detail.contains("magpie status"), "{detail}");
}

#[test]
fn doctor_offline_with_only_a_leftover_selection_warns_instead_of_failing() {
    let tmp = tempfile::tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let data_dir = tmp.path().join("data");
    let dead = dead_loopback();
    let init = workbee()
        .env("HOME", &home)
        .env_remove("WORKBEE_MAGPIE_URL")
        .args([
            "init",
            "-y",
            "--force",
            "--skip-smoke-test",
            "--data-dir",
            data_dir.to_str().expect("utf8 path"),
            "--llm-base-url",
            &dead,
            "--llm-model",
            "group/fast",
        ])
        .output()
        .expect("init");
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    // A leftover plugin selection under the isolated HOME, and no Magpie
    // base_url (the dead port above is not the 3425 gateway and no override
    // is passed to doctor): `--offline` probes nothing, so warn, never fail.
    let selection = home.join(".config/magpie-workbee/selection.json");
    std::fs::create_dir_all(selection.parent().expect("selection dir")).expect("mkdir");
    std::fs::write(&selection, "{}\n").expect("selection");
    let doctor = workbee()
        .env("HOME", &home)
        .env_remove("WORKBEE_MAGPIE_URL")
        .env("WORKBEE_DATA_DIR", data_dir.to_str().expect("utf8 path"))
        .args(["doctor", "--offline", "--json"])
        .output()
        .expect("doctor");
    let stdout = String::from_utf8(doctor.stdout).expect("utf8");
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("doctor JSON");
    let checks = value["checks"].as_array().expect("checks");
    let magpie = checks
        .iter()
        .find(|check| check["name"] == "magpie")
        .expect("magpie check");
    assert_eq!(magpie["level"], "warn", "{stdout}");
    let detail = magpie["detail"].as_str().expect("detail");
    assert!(detail.contains("--offline"), "{detail}");
}

#[test]
fn init_ends_promptly_when_a_gateway_stalls_after_headers() {
    let tmp = tempfile::tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let started = Instant::now();
    let output = workbee()
        .env("HOME", &home)
        .env("WORKBEE_MAGPIE_URL", serve_hanging_headers())
        .args(["init", "-y", "--force", "--skip-smoke-test", "--json"])
        .output()
        .expect("init");
    let elapsed = started.elapsed();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(elapsed < Duration::from_secs(6), "init took {elapsed:?}");
    let stdout = String::from_utf8(output.stdout).expect("utf8");
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON object");
    let endpoints = value["detected_endpoints"].as_array().expect("endpoints");
    assert_eq!(endpoints[0]["name"], "Magpie");
    assert_eq!(endpoints[0]["reachable"], false);
}

#[test]
fn init_json_early_failure_still_prints_a_json_error_object() {
    // Non-TTY without an endpoint and without `-y`: init refuses before
    // writing. With `--json` stdout must still be one parseable error object.
    let tmp = tempfile::tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let output = workbee()
        .env("HOME", &home)
        .env("WORKBEE_MAGPIE_URL", dead_loopback())
        .args(["init", "--json"])
        .output()
        .expect("init");
    assert!(!output.status.success(), "non-TTY init must refuse");
    let stdout = String::from_utf8(output.stdout).expect("utf8");
    let value: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("one JSON error object");
    assert_eq!(value["ok"], false);
    let error = value["error"].as_str().expect("error message");
    assert!(error.contains("not a terminal"), "{error}");
}

#[test]
fn init_ignores_a_magpie_url_override_without_an_http_scheme() {
    let tmp = tempfile::tempdir().expect("tmp");
    let home = tmp.path().join("home");
    let output = workbee()
        .env("HOME", &home)
        .env("WORKBEE_MAGPIE_URL", "ftp://127.0.0.1:3425/v1")
        .args(["init", "-y", "--force", "--skip-smoke-test", "--json"])
        .output()
        .expect("init");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("ignoring invalid WORKBEE_MAGPIE_URL"),
        "{stderr}"
    );
    let stdout = String::from_utf8(output.stdout).expect("utf8");
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("one JSON object");
    let endpoints = value["detected_endpoints"].as_array().expect("endpoints");
    assert_eq!(endpoints[0]["base_url"], "http://127.0.0.1:3425/v1");
}
