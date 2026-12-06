//! OS sandbox escape, path traversal, network deny, and process-group cleanup test suite.

use std::net::TcpListener;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command as StdCommand;
use std::time::Duration;

use tempfile::tempdir;
use tokio_util::sync::CancellationToken;
use workbee_core::{PolicyProfile, PresetsConfig, SensitivePathPolicy};
use workbee_sandbox::{
    LinuxResourceLimits, NetworkIsolationStatus, PresetRequest, SandboxConfig, SandboxError,
    SandboxRunner, process_exists,
};

#[test]
fn sandbox_embeds_fail_closed_seatbelt_profiles() {
    assert!(workbee_sandbox::SEATBELT_READONLY_PROFILE.contains("(deny default)"));
    assert!(workbee_sandbox::SEATBELT_READONLY_PROFILE.contains("(deny network*)"));
    assert!(workbee_sandbox::SEATBELT_WORKSPACE_PROFILE.contains("(deny default)"));
    assert!(workbee_sandbox::SEATBELT_WORKSPACE_PROFILE.contains("(deny network*)"));
    assert!(workbee_sandbox::SEATBELT_WORKSPACE_PROFILE.contains("(param \"WORKSPACE\")"));
}

#[tokio::test]
async fn path_traversal_and_symlink_escape_are_blocked_by_run_preset() {
    let parent = tempdir().expect("parent tempdir");
    let ws = parent.path().join("workspace");
    std::fs::create_dir_all(ws.join("src")).expect("mkdir src");
    std::fs::write(ws.join("src/main.rs"), "fn main() {}\n").expect("write main.rs");

    let outside = parent.path().join("outside_secret.txt");
    std::fs::write(&outside, "TOP_SECRET_OUTSIDE_DATA").expect("write outside");

    // Symlink inside workspace pointing outside workspace.
    let nested_escape = ws.join("src/escape_link.txt");
    symlink(&outside, &nested_escape).expect("create nested symlink");
    let root_escape = ws.join("root_escape");
    symlink(&outside, &root_escape).expect("create root symlink");

    // Sensitive file inside workspace.
    std::fs::write(ws.join(".env"), "API_KEY=secret\n").expect("write .env");

    let runner = SandboxRunner::new(SandboxConfig::scout(ws)).expect("create scout runner");

    for bad_arg in [
        "../outside_secret.txt",
        "src/../../outside_secret.txt",
        "src/escape_link.txt",
        "root_escape",
        ".env",
    ] {
        let req = PresetRequest::new("rg", vec!["SECRET".to_string(), bad_arg.to_string()]);
        let err = runner
            .run_preset(&req, CancellationToken::new())
            .await
            .expect_err(&format!("expected argument '{bad_arg}' to be rejected"));
        assert!(
            matches!(err, SandboxError::InvalidArgument { .. }),
            "expected InvalidArgument for '{bad_arg}', got {err:?}"
        );
    }

    // Shell commands and non-allowlisted presets must also be denied.
    for denied in ["sh -c", "bash", "touch", "cargo test"] {
        let req = PresetRequest::new(denied, vec![]);
        let err = runner
            .run_preset(&req, CancellationToken::new())
            .await
            .expect_err(&format!("expected preset '{denied}' to be rejected"));
        assert!(
            matches!(
                err,
                SandboxError::PresetDenied { .. } | SandboxError::InvalidPreset(_)
            ),
            "expected PresetDenied/InvalidPreset for '{denied}', got {err:?}"
        );
    }
}

#[tokio::test]
async fn scout_profile_blocks_all_writes_in_os_sandbox() {
    let parent = tempdir().expect("parent tempdir");
    let ws = parent.path().join("workspace");
    let tmp = parent.path().join("tmp");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    std::fs::create_dir_all(&tmp).expect("mkdir tmp");

    let cfg = SandboxConfig {
        profile: PolicyProfile::Scout,
        workspace_root: ws.clone(),
        session_tmp_dir: Some(tmp.clone()),
        build_cache_dir: None,
        presets: PresetsConfig::default(),
        allow_network: false,
        require_network_isolation: false,
        linux_limits: LinuxResourceLimits::default(),
        sensitive: SensitivePathPolicy::default(),
    };
    let runner = SandboxRunner::new(cfg).expect("create scout runner");

    // Attempt writing inside workspace: must be denied by OS sandbox.
    let ws_target = ws.join("scout_should_not_exist.txt");
    let out_ws = runner
        .probe_write_attempt(
            &ws_target,
            Duration::from_secs(10),
            CancellationToken::new(),
        )
        .await
        .expect("probe scout workspace write");
    assert!(
        !out_ws.success(),
        "scout OS sandbox must deny writes to workspace"
    );
    assert!(
        !ws_target.exists(),
        "workspace file must not be created in scout mode"
    );

    // Attempt writing inside session_tmp_dir: scout forbids ALL writes.
    let tmp_target = tmp.join("scout_tmp_should_not_exist.txt");
    let out_tmp = runner
        .probe_write_attempt(
            &tmp_target,
            Duration::from_secs(10),
            CancellationToken::new(),
        )
        .await
        .expect("probe scout tmp write");
    assert!(
        !out_tmp.success(),
        "scout OS sandbox must deny writes to session_tmp_dir"
    );
    assert!(
        !tmp_target.exists(),
        "tmp file must not be created in scout mode"
    );
}

#[tokio::test]
async fn verifier_profile_allows_tmp_writes_but_denies_workspace_writes() {
    let parent = tempdir().expect("parent tempdir");
    let ws = parent.path().join("workspace");
    let tmp = parent.path().join("tmp");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    std::fs::create_dir_all(&tmp).expect("mkdir tmp");

    let cfg = SandboxConfig {
        profile: PolicyProfile::Verifier,
        workspace_root: ws.clone(),
        session_tmp_dir: Some(tmp.clone()),
        build_cache_dir: None,
        presets: PresetsConfig::default(),
        allow_network: false,
        require_network_isolation: false,
        linux_limits: LinuxResourceLimits::default(),
        sensitive: SensitivePathPolicy::default(),
    };
    let runner = SandboxRunner::new(cfg).expect("create verifier runner");

    // Writing to session_tmp_dir is allowed.
    let tmp_target = tmp.join("verifier_report.json");
    let out_tmp = runner
        .probe_write_attempt(
            &tmp_target,
            Duration::from_secs(10),
            CancellationToken::new(),
        )
        .await
        .expect("probe verifier tmp write");
    assert!(
        out_tmp.success(),
        "verifier should be allowed to write to session_tmp_dir: {}",
        String::from_utf8_lossy(&out_tmp.stderr)
    );
    assert!(tmp_target.exists());

    // Writing to workspace is denied.
    let ws_target = ws.join("verifier_forbidden.txt");
    let out_ws = runner
        .probe_write_attempt(
            &ws_target,
            Duration::from_secs(10),
            CancellationToken::new(),
        )
        .await
        .expect("probe verifier ws write");
    assert!(
        !out_ws.success(),
        "verifier OS sandbox must deny writes to workspace"
    );
    assert!(!ws_target.exists());
}

#[tokio::test]
async fn network_connections_are_blocked_or_explicitly_reported_unavailable() {
    let ws = tempdir().expect("ws");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local listener");
    let addr = listener.local_addr().expect("local addr");

    let runner = SandboxRunner::new(SandboxConfig::scout(ws.path().to_path_buf()))
        .expect("create scout runner");

    let out = runner
        .probe_tcp_connect(addr, Duration::from_secs(10), CancellationToken::new())
        .await
        .expect("probe tcp connect");

    #[cfg(target_os = "macos")]
    {
        assert_eq!(out.network_isolation, NetworkIsolationStatus::Enforced);
        assert!(
            !out.success(),
            "macOS Seatbelt (deny network*) must block TCP connection to {addr}"
        );
    }

    #[cfg(target_os = "linux")]
    {
        match &out.network_isolation {
            NetworkIsolationStatus::Enforced => {
                assert!(
                    !out.success(),
                    "Linux Landlock ABI v4 must block TCP connection to {addr}"
                );
            }
            NetworkIsolationStatus::Unavailable { reason } => {
                assert!(
                    !reason.is_empty(),
                    "unavailable network isolation must carry an explicit reason"
                );
                // Strict mode must fail closed instead of silently allowing network access.
                let mut strict_cfg = SandboxConfig::scout(ws.path().to_path_buf());
                strict_cfg.require_network_isolation = true;
                let strict_runner = SandboxRunner::new(strict_cfg).expect("create strict runner");
                let err = strict_runner
                    .probe_tcp_connect(addr, Duration::from_secs(10), CancellationToken::new())
                    .await
                    .expect_err("strict network isolation must fail when kernel lacks ABI v4");
                assert!(matches!(
                    err,
                    SandboxError::NetworkIsolationUnavailable { .. }
                ));
            }
        }
    }

    drop(listener);
}

#[tokio::test]
async fn process_group_cleanup_kills_grandchildren_on_timeout() {
    let ws = tempdir().expect("ws");
    let runner = SandboxRunner::new(SandboxConfig::scout(ws.path().to_path_buf()))
        .expect("create scout runner");

    let result = runner
        .probe_background_grandchild(Duration::from_secs(4), CancellationToken::new())
        .await
        .expect("probe background grandchild timeout");

    assert!(result.output.timed_out, "expected probe to time out");
    assert!(!result.output.cancelled);

    let grandchild_pid = result.grandchild_pid.unwrap_or_else(|| {
        panic!(
            "grandchild pid should be printed before timeout; exit={:?} stdout={:?} stderr={:?}",
            result.output.exit_code,
            String::from_utf8_lossy(&result.output.stdout),
            String::from_utf8_lossy(&result.output.stderr)
        )
    });

    // Allow the OS a brief moment to complete process teardown after SIGKILL.
    wait_until_gone(grandchild_pid, Duration::from_secs(2)).await;
    assert!(
        !process_exists(grandchild_pid),
        "grandchild pid {grandchild_pid} must not survive -pgid SIGKILL on timeout"
    );
}

#[tokio::test]
async fn process_group_cleanup_kills_grandchildren_on_cancellation() {
    let ws = tempdir().expect("ws");
    let runner = SandboxRunner::new(SandboxConfig::scout(ws.path().to_path_buf()))
        .expect("create scout runner");

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        // `taskpolicy -b` pins the probe to efficiency cores; leave ample time for the
        // sandboxed interpreter to start and print the grandchild PID under parallel test load.
        tokio::time::sleep(Duration::from_secs(3)).await;
        cancel_trigger.cancel();
    });

    let result = runner
        .probe_background_grandchild(Duration::from_secs(15), cancel)
        .await
        .expect("probe background grandchild cancel");

    assert!(
        result.output.cancelled,
        "expected probe to terminate via CancellationToken"
    );
    assert!(!result.output.timed_out);

    let grandchild_pid = result.grandchild_pid.unwrap_or_else(|| {
        panic!(
            "grandchild pid should be printed before cancellation; exit={:?} stdout={:?} stderr={:?}",
            result.output.exit_code,
            String::from_utf8_lossy(&result.output.stdout),
            String::from_utf8_lossy(&result.output.stderr)
        )
    });

    wait_until_gone(grandchild_pid, Duration::from_secs(2)).await;
    assert!(
        !process_exists(grandchild_pid),
        "grandchild pid {grandchild_pid} must not survive -pgid SIGKILL on cancellation"
    );
}

#[tokio::test]
async fn scout_runs_real_git_presets_inside_os_sandbox() {
    let ws = tempdir().expect("ws");
    init_temp_git_repo(ws.path());

    let runner = SandboxRunner::new(SandboxConfig::scout(ws.path().to_path_buf()))
        .expect("create scout runner");

    let status_out = runner
        .run_preset(
            &PresetRequest::new("git status", vec!["--short".to_string()]),
            CancellationToken::new(),
        )
        .await
        .expect("run git status");
    assert!(
        status_out.success(),
        "git status failed: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );

    let log_out = runner
        .run_preset(
            &PresetRequest::new("git log", vec!["-n".to_string(), "1".to_string()]),
            CancellationToken::new(),
        )
        .await
        .expect("run git log");
    assert!(
        log_out.success(),
        "git log failed: {}",
        String::from_utf8_lossy(&log_out.stderr)
    );
    assert!(String::from_utf8_lossy(&log_out.stdout).contains("initial commit"));
}

async fn wait_until_gone(pid: u32, max_wait: Duration) {
    let deadline = tokio::time::Instant::now() + max_wait;
    while process_exists(pid) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn init_temp_git_repo(dir: &Path) {
    let run = |args: &[&str]| {
        let status = StdCommand::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("spawn git");
        assert!(status.success(), "git {args:?} failed");
    };

    run(&["init", "-q"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test User"]);
    std::fs::write(dir.join("hello.txt"), "hello sandbox\n").expect("write hello.txt");
    run(&["add", "hello.txt"]);
    run(&["commit", "-q", "-m", "initial commit"]);
}
