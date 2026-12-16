//! OS sandbox escape, path traversal, network deny, and process-group cleanup test suite.

use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::os::unix::fs::symlink;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command as StdCommand;
use std::time::Duration;

use tempfile::{TempDir, tempdir, tempdir_in};

use tokio_util::sync::CancellationToken;
use workbee_broker::BrokerClient;
use workbee_core::{NetworkAccess, PresetsConfig, SensitivePathPolicy};
use workbee_sandbox::{
    LinuxResourceLimits, NetworkIsolationStatus, PresetRequest, SandboxConfig, SandboxError,
    SandboxRunner, process_exists,
};

/// Short-path tempdir for Unix-socket-length-sensitive tests: prefers `/tmp` (keeps UDS
/// paths under the limit outside the sandbox), falls back to the default temp dir when
/// `/tmp` is not writable (inside a sandbox).
fn short_tempdir() -> std::io::Result<TempDir> {
    match tempdir_in("/tmp") {
        Ok(dir) => Ok(dir),
        Err(_) => tempfile::tempdir(),
    }
}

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
    for denied in ["sh -c", "bash", "touch"] {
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

    // A read-only worker may run verification presets such as `cargo test`, but mutating
    // presets stay refused even when allowlisted.
    let mutating = PresetRequest::new("git add", vec![]);
    let err = runner
        .run_preset(&mutating, CancellationToken::new())
        .await
        .expect_err("expected mutating preset 'git add' to be rejected for a read-only worker");
    assert!(
        matches!(err, SandboxError::MutatingPresetDenied { .. }),
        "expected MutatingPresetDenied for 'git add', got {err:?}"
    );
}

#[tokio::test]
async fn read_only_worker_denies_workspace_writes_in_os_sandbox() {
    let parent = tempdir().expect("parent tempdir");
    let ws = parent.path().join("workspace");
    let tmp = parent.path().join("tmp");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    std::fs::create_dir_all(&tmp).expect("mkdir tmp");

    let cfg = SandboxConfig {
        read_only: true,
        workspace_root: ws.clone(),
        session_tmp_dir: Some(tmp.clone()),
        build_cache_dir: None,
        presets: PresetsConfig::default(),
        network_access: NetworkAccess::Deny,
        require_network_isolation: false,
        linux_limits: LinuxResourceLimits::default(),
        sensitive: SensitivePathPolicy::default(),
    };
    let runner = SandboxRunner::new(cfg).expect("create read-only runner");

    // Attempt writing inside workspace: must be denied by OS sandbox.
    let ws_target = ws.join("read_only_should_not_exist.txt");
    let out_ws = runner
        .probe_write_attempt(
            &ws_target,
            Duration::from_secs(10),
            CancellationToken::new(),
        )
        .await
        .expect("probe read-only workspace write");
    assert!(
        !out_ws.success(),
        "read-only OS sandbox must deny writes to workspace"
    );
    assert!(
        !ws_target.exists(),
        "workspace file must not be created in read-only mode"
    );

    // The session temp directory is the one path a read-only worker may write, so the
    // denial above comes from the filesystem policy rather than from a sandbox that refuses
    // every write.
    let tmp_target = tmp.join("read_only_tmp_output.txt");
    let out_tmp = runner
        .probe_write_attempt(
            &tmp_target,
            Duration::from_secs(10),
            CancellationToken::new(),
        )
        .await
        .expect("probe read-only tmp write");
    assert!(
        out_tmp.success(),
        "a read-only worker may write inside session_tmp_dir: {}",
        String::from_utf8_lossy(&out_tmp.stderr)
    );
    assert!(tmp_target.exists());
}

#[tokio::test]
async fn read_write_worker_may_write_the_workspace_in_os_sandbox() {
    let parent = tempdir().expect("parent tempdir");
    let ws = parent.path().join("workspace");
    let tmp = parent.path().join("tmp");
    std::fs::create_dir_all(&ws).expect("mkdir ws");
    std::fs::create_dir_all(&tmp).expect("mkdir tmp");

    let cfg = SandboxConfig {
        read_only: false,
        workspace_root: ws.clone(),
        session_tmp_dir: Some(tmp.clone()),
        build_cache_dir: None,
        presets: PresetsConfig::default(),
        network_access: NetworkAccess::Deny,
        require_network_isolation: false,
        linux_limits: LinuxResourceLimits::default(),
        sensitive: SensitivePathPolicy::default(),
    };
    let runner = SandboxRunner::new(cfg).expect("create read-write runner");

    // Writing to session_tmp_dir is allowed.
    let tmp_target = tmp.join("read_write_report.json");
    let out_tmp = runner
        .probe_write_attempt(
            &tmp_target,
            Duration::from_secs(10),
            CancellationToken::new(),
        )
        .await
        .expect("probe read-write tmp write");
    assert!(
        out_tmp.success(),
        "a read-write worker may write inside session_tmp_dir: {}",
        String::from_utf8_lossy(&out_tmp.stderr)
    );
    assert!(tmp_target.exists());

    // Writing to the workspace is what the read-write switch unlocks.
    let ws_target = ws.join("read_write_allowed.txt");
    let out_ws = runner
        .probe_write_attempt(
            &ws_target,
            Duration::from_secs(10),
            CancellationToken::new(),
        )
        .await
        .expect("probe read-write ws write");
    assert!(
        out_ws.success(),
        "a read-write worker must be allowed to write to the workspace: {}",
        String::from_utf8_lossy(&out_ws.stderr)
    );
    assert!(ws_target.exists());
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
            NetworkIsolationStatus::LoopbackOnly => {
                panic!("Linux never grants loopback-only networking, least of all to Scout")
            }
        }
    }

    drop(listener);
}

/// Python probe run inside the sandbox. It performs one socket operation and prints
/// `ok`, `eperm` (denied by the sandbox), or `other:<error>` (any other failure, such as an
/// unreachable network), so a denial can be told apart from a host without connectivity.
#[cfg(target_os = "macos")]
const SOCKET_PROBE: &str = r#"
import socket
try:
    if kind == "tcp-self":
        family = socket.AF_INET6 if ":" in target else socket.AF_INET
        s = socket.socket(family); s.bind((target, 0)); s.listen(1)
        c = socket.create_connection(s.getsockname()[:2], timeout=5)
        a, _ = s.accept(); c.sendall(b"x"); assert a.recv(1) == b"x"
    elif kind == "uds-self":
        s = socket.socket(socket.AF_UNIX); s.bind(target); s.listen(1)
        c = socket.socket(socket.AF_UNIX); c.connect(target)
    elif kind == "tcp-connect":
        host, port = target.rsplit(":", 1)
        socket.create_connection((host, int(port)), timeout=5)
    elif kind == "uds-connect":
        c = socket.socket(socket.AF_UNIX); c.connect(target)
    print("ok")
except PermissionError:
    print("eperm")
except Exception as exc:
    print("other:" + type(exc).__name__)
"#;

/// Runs [`SOCKET_PROBE`] under `runner` and returns its one-word verdict. The operands are
/// embedded in the script (not passed as argv) because preset path arguments must stay
/// inside the workspace.
#[cfg(target_os = "macos")]
async fn socket_probe(runner: &SandboxRunner, kind: &str, target: &str) -> String {
    let code = format!("kind, target = {kind:?}, {target:?}\n{SOCKET_PROBE}");
    let req = PresetRequest::new("python3", vec!["-c".to_string(), code]);
    let out = runner
        .run_preset(&req, CancellationToken::new())
        .await
        .expect("run socket probe");
    assert!(
        out.success(),
        "socket probe {kind} {target} must exit cleanly: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Builds a loopback-mode runner for the unified `read_only` switch that may run the
/// `python3` socket probe.
#[cfg(target_os = "macos")]
fn loopback_runner(read_only: bool, ws: &Path, tmp: &Path) -> SandboxRunner {
    let mut cfg = SandboxConfig::read_write(ws.to_path_buf());
    cfg.read_only = read_only;
    cfg.network_access = NetworkAccess::Loopback;
    cfg.session_tmp_dir = Some(tmp.to_path_buf());
    cfg.presets = PresetsConfig {
        allow: Some(vec!["python3".to_string()]),
        ..PresetsConfig::default()
    };
    SandboxRunner::new(cfg).expect("loopback runner")
}

/// macOS-only: in loopback mode a read-write worker may bind and connect loopback TCP and
/// Unix sockets under the session TMPDIR from inside the sandbox, while external TCP and
/// Unix sockets anywhere else are denied by the sandbox itself (EPERM, not a network
/// error). A read-only worker stays fully denied.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn loopback_mode_allows_loopback_and_tmpdir_uds_but_denies_external_and_read_only() {
    let ws = tempdir().expect("ws");
    let tmp = short_tempdir().expect("loopback tmpdir");
    let tmp_sock = tmp.path().join("in.sock");
    let tmp_sock = tmp_sock.to_str().expect("tmpdir sock path");
    // The workspace is writable for a read-write worker, so a failed bind there can only come
    // from the network rules, not from the filesystem policy.
    let ws_sock = ws.path().join("out.sock");
    let ws_sock = ws_sock.to_str().expect("workspace sock path");

    let worker = loopback_runner(false, ws.path(), tmp.path());
    let _ = std::fs::remove_file(tmp_sock);
    assert_eq!(
        socket_probe(&worker, "tcp-self", "127.0.0.1").await,
        "ok",
        "loopback IPv4 bind+connect inside the sandbox"
    );
    assert_eq!(
        socket_probe(&worker, "tcp-self", "::1").await,
        "ok",
        "loopback IPv6 bind+connect inside the sandbox"
    );
    assert_eq!(
        socket_probe(&worker, "uds-self", tmp_sock).await,
        "ok",
        "Unix socket bind+connect under TMPDIR"
    );
    assert_eq!(
        socket_probe(&worker, "tcp-connect", "1.1.1.1:443").await,
        "eperm",
        "external TCP must be denied by the sandbox"
    );
    if std::path::Path::new("/var/run/mDNSResponder").exists() {
        assert_eq!(
            socket_probe(&worker, "uds-connect", "/var/run/mDNSResponder").await,
            "eperm",
            "Unix socket outside TMPDIR must be denied"
        );
    }
    assert_eq!(
        socket_probe(&worker, "uds-self", ws_sock).await,
        "eperm",
        "a Unix socket bind in the writable workspace (outside TMPDIR) must be denied"
    );

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
    let addr = listener.local_addr().expect("addr");
    let probed = worker
        .probe_tcp_connect(addr, Duration::from_secs(10), CancellationToken::new())
        .await
        .expect("probe read-write loopback");
    assert_eq!(
        probed.network_isolation,
        NetworkIsolationStatus::LoopbackOnly
    );
    assert!(
        probed.success(),
        "a read-write worker's loopback TCP connect must succeed"
    );

    let read_only = loopback_runner(true, ws.path(), tmp.path());
    let blocked = read_only
        .probe_tcp_connect(addr, Duration::from_secs(10), CancellationToken::new())
        .await
        .expect("probe read-only loopback");
    assert_eq!(blocked.network_isolation, NetworkIsolationStatus::Enforced);
    assert!(
        !blocked.success(),
        "a read-only worker must stay fully denied in loopback mode"
    );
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

// ---------------------------------------------------------------------------------------------
// Broker process group: a client's teardown must not kill the shared daemon
// ---------------------------------------------------------------------------------------------

/// Marker line the helper half prints once its broker accepts connections.
const BROKER_GROUP_HELPER_READY: &str = "WORKBEE_BROKER_GROUP_HELPER_READY";
/// Environment marker that turns this test binary into the helper half.
const BROKER_GROUP_HELPER_ENV: &str = "WORKBEE_BROKER_GROUP_HELPER";
/// Test name the parent re-executes; the helper half is marked ignored so plain runs skip it.
const BROKER_GROUP_HELPER_TEST: &str = "broker_group_helper_child";

/// Helper half of the broker process-group tests.
///
/// Re-executed by the parent tests below. It spawns the daemon through
/// [`workbee_broker::ProcessSpawner`] — the same spawn every client mode shares — prints the broker
/// pid, then blocks so the parent can signal this process group. Without the marker env (a plain
/// `cargo test` run) it returns immediately.
#[tokio::test]
#[ignore = "broker process-group helper; the parent tests re-execute it"]
async fn broker_group_helper_child() {
    if std::env::var_os(BROKER_GROUP_HELPER_ENV).is_none() {
        return;
    }
    use std::io::Write as _;

    let runtime_dir =
        std::env::var("WORKBEE_RUNTIME_DIR").expect("the helper needs WORKBEE_RUNTIME_DIR");
    let runtime = workbee_broker::RuntimePaths::new(std::path::PathBuf::from(runtime_dir));
    runtime.ensure_dir().expect("runtime dir");
    let spawner = workbee_broker::ProcessSpawner::new(
        env!("CARGO_BIN_EXE_workbee"),
        ["--broker".to_string()],
    );
    let launcher = workbee_broker::BrokerLauncher::new(runtime.clone())
        .with_spawner(std::sync::Arc::new(spawner))
        .with_startup_timeout(Duration::from_secs(30));
    let client = launcher
        .connect_or_spawn()
        .await
        .expect("the helper must reach the broker it spawned");
    let info = client.broker_info().await.expect("broker_info from helper");
    let mut stdout = std::io::stdout().lock();
    writeln!(
        stdout,
        "{BROKER_GROUP_HELPER_READY} broker_pid={} helper_pid={}",
        info.pid,
        std::process::id()
    )
    .expect("write the ready line");
    stdout.flush().expect("flush the ready line");
    // Hold this process group alive until the parent signals it.
    tokio::time::sleep(Duration::from_secs(3600)).await;
}

/// `SIGTERM` to the spawning client's process group must not kill the shared broker.
///
/// The helper runs in its own process group (`process_group(0)`) and spawns the broker through
/// [`workbee_broker::ProcessSpawner`]. The parent then sends `SIGTERM` to that group — the exact
/// `"-pgid"` kill a harness issues when a client scope ends — and asserts the broker is still alive,
/// sits in a different process group, and accepts new connections.
#[tokio::test]
async fn spawned_broker_survives_sigterm_to_the_client_process_group() {
    let fixture = BrokerGroupFixture::start();
    let (broker_pid, helper_pid, helper_pgid) = fixture.launch_helper().await;
    fixture.stop_helper(helper_pid).await;

    assert!(
        process_exists(broker_pid),
        "broker pid {broker_pid} must survive SIGTERM to its client's process group ({helper_pgid})"
    );
    let broker_pgid = process_group_id(broker_pid).expect("broker process group");
    assert_ne!(
        broker_pgid, helper_pgid,
        "the broker must not share the process group of the client that spawned it"
    );
    let client = workbee_broker::BrokerClient::connect(&fixture.runtime)
        .await
        .expect("the broker must still accept new connections after its client died");
    assert_eq!(
        client
            .broker_info()
            .await
            .expect("broker_info after its client died")
            .pid,
        broker_pid
    );
    fixture.stop_broker().await;
}

/// A hangup must not take the shared broker down either.
///
/// Closing a terminal sends `SIGHUP` to the foreground process group, and a client that inherited
/// its terminal's disposition could pass it on. The daemon therefore ignores `SIGHUP` outright: this
/// asserts the broker is still serving after a hangup aimed directly at it.
#[tokio::test]
async fn a_broker_in_its_own_process_group_ignores_sighup() {
    let fixture = BrokerGroupFixture::start();
    let (broker_pid, helper_pid, _) = fixture.launch_helper().await;
    let broker_pgid = process_group_id(broker_pid).expect("broker process group");
    signal_process_group(broker_pgid, "HUP");

    assert!(
        process_exists(broker_pid),
        "broker pid {broker_pid} must survive SIGHUP aimed at its own process group ({broker_pgid})"
    );
    let client = workbee_broker::BrokerClient::connect(&fixture.runtime)
        .await
        .expect("the broker must still accept new connections after a hangup");
    assert_eq!(
        client
            .broker_info()
            .await
            .expect("broker_info after a hangup")
            .pid,
        broker_pid
    );
    fixture.stop_helper(helper_pid).await;
    fixture.stop_broker().await;
}

/// A signal shutdown names the signal plus the live session and connection counts in the log.
#[tokio::test]
async fn signal_shutdown_logs_the_signal_and_live_counts() {
    let data_dir = short_tempdir().expect("short /tmp dir for the UDS path");
    let tmp = short_tempdir().expect("short /tmp dir for the UDS path");
    let runtime = workbee_broker::RuntimePaths::new(tmp.path().join("run"));
    std::fs::create_dir_all(runtime.dir()).expect("runtime dir");
    let log_path = data_dir.path().join("logs").join("broker.log");
    let mut broker = StdCommand::new(env!("CARGO_BIN_EXE_workbee"))
        .arg("--broker")
        .env("WORKBEE_RUNTIME_DIR", runtime.dir())
        .env("WORKBEE_DATA_DIR", data_dir.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .expect("spawn the broker");
    let broker_pid = broker.id();
    let client = wait_for_broker_client(&runtime).await;
    // Hold the connection so the shutdown line reports a live connection, not zero.
    let _ = client.broker_info().await.expect("broker_info");
    signal_process_group(
        i32::try_from(broker_pid).expect("broker pid fits i32"),
        "TERM",
    );
    let _ = broker.wait();
    wait_until_gone(broker_pid, Duration::from_secs(10)).await;
    let log = wait_until_log_contains(&log_path, "stopped", Duration::from_secs(10)).await;
    for expected in ["SIGTERM", "active_sessions", "connections"] {
        assert!(
            log.contains(expected),
            "the shutdown line must record `{expected}`:\n{log}"
        );
    }
}

/// Private runtime directory plus the process-group bookkeeping the broker tests need.
struct BrokerGroupFixture {
    runtime: workbee_broker::RuntimePaths,
    _tmp: tempfile::TempDir,
}

impl BrokerGroupFixture {
    fn start() -> Self {
        let tmp = short_tempdir().expect("short /tmp dir for the UDS path");
        let runtime = workbee_broker::RuntimePaths::new(tmp.path().join("run"));
        std::fs::create_dir_all(runtime.dir()).expect("runtime dir");
        Self { runtime, _tmp: tmp }
    }

    /// Runs the helper half in its own process group and waits for its ready line.
    async fn launch_helper(&self) -> (u32, u32, i32) {
        let exe = std::env::current_exe().expect("current test binary");
        let mut helper = StdCommand::new(&exe)
            .args(["--exact", BROKER_GROUP_HELPER_TEST, "--ignored"])
            .env(BROKER_GROUP_HELPER_ENV, "1")
            .env("WORKBEE_RUNTIME_DIR", self.runtime.dir())
            .env("WORKBEE_DATA_DIR", self._tmp.path().join("data"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .expect("spawn the broker group helper");
        let helper_pid = helper.id();
        let stdout = helper.stdout.take().expect("helper stdout");
        let stderr = helper.stderr.take().expect("helper stderr");
        let broker_pid = read_helper_ready(stdout, stderr).await;
        let helper_pgid = process_group_id(helper_pid).expect("helper process group");
        assert_eq!(
            helper_pgid,
            i32::try_from(helper_pid).expect("helper pid fits i32"),
            "the helper must lead its own process group, like a detached harness child"
        );
        // The helper is killed by `stop_helper`; this handle only reaps it so no zombie is left.
        std::mem::drop(helper);
        (broker_pid, helper_pid, helper_pgid)
    }

    /// `SIGTERM`s the helper's whole process group and waits for it to disappear.
    async fn stop_helper(&self, helper_pid: u32) {
        let pgid = process_group_id(helper_pid).expect("helper process group");
        signal_process_group(pgid, "TERM");
        wait_until_gone(helper_pid, Duration::from_secs(5)).await;
    }

    /// Stops a broker the test started directly, so no daemon survives the test binary.
    async fn stop_broker(&self) {
        if let Ok(client) = BrokerClient::connect(&self.runtime).await {
            let _ = client
                .shutdown(workbee_broker::protocol::ShutdownParams { force: true })
                .await;
        }
    }
}

/// Reads the helper's stdout until its ready line arrives, carrying stderr along for diagnostics.
async fn read_helper_ready(
    stdout: std::process::ChildStdout,
    stderr: std::process::ChildStderr,
) -> u32 {
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let (err_tx, err_rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok_and(|n| n > 0) {
            let _ = err_tx.send(std::mem::take(&mut line));
        }
    });
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok_and(|n| n > 0) {
            let _ = tx.send(std::mem::take(&mut line));
        }
    });

    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(line) => {
                if let Some(broker_pid) = parse_helper_ready(&line) {
                    return broker_pid;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if std::time::Instant::now() >= deadline {
                    let mut diagnostics = String::new();
                    while let Ok(line) = err_rx.try_recv() {
                        diagnostics.push_str(&line);
                    }
                    panic!("the broker group helper never became ready; stderr:\n{diagnostics}");
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("the broker group helper exited before becoming ready");
            }
        }
    }
}

/// Extracts `broker_pid=` from the helper's ready line.
fn parse_helper_ready(line: &str) -> Option<u32> {
    line.split("broker_pid=")
        .nth(1)?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// Process group id of `pid`, read from `ps` so the assertion does not need `unsafe`.
fn process_group_id(pid: u32) -> Option<i32> {
    let output = StdCommand::new("/bin/ps")
        .args(["-o", "pgid=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

/// Sends `signal` to the whole process group `pgid`.
///
/// The `--` separator matters: util-linux `kill` would otherwise read a negative process-group id
/// (`-9425`) as an option cluster and fail, while BSD `kill` accepts it either way.
fn signal_process_group(pgid: i32, signal: &str) {
    assert!(pgid > 0, "refusing to signal the test's own process group");
    let output = StdCommand::new("/bin/kill")
        .args(["-s", signal, "--", &format!("-{pgid}")])
        .output()
        .unwrap_or_else(|err| panic!("kill -s {signal} -{pgid}: {err}"));
    assert!(
        output.status.success(),
        "kill -s {signal} -{pgid} failed: {} ({})",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
}

/// Connects to a broker that was just spawned, polling until its socket is live.
async fn wait_for_broker_client(runtime: &workbee_broker::RuntimePaths) -> BrokerClient {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        match BrokerClient::connect(runtime).await {
            Ok(client) => return client,
            Err(workbee_broker::BrokerError::NotRunning) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the broker never started listening on {}",
                    runtime.socket_path().display()
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(err) => panic!("unexpected broker connection failure: {err}"),
        }
    }
}

/// Reads `path` until it contains `needle`, returning whatever it holds at the deadline.
async fn wait_until_log_contains(path: &Path, needle: &str, max_wait: Duration) -> String {
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        if let Ok(log) = std::fs::read_to_string(path)
            && log.contains(needle)
        {
            return log;
        }
        if tokio::time::Instant::now() >= deadline {
            return std::fs::read_to_string(path).unwrap_or_default();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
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
