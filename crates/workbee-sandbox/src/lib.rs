//! OS-level sandboxing and process-group lifecycle management for WorkBee.
//!
//! Enforces `.project-doc/workbee-v1-spec.md` §4.1 and §4.2:
//! - Defense-in-depth preset allowlist validation and path/flag sanitization (never invokes a shell).
//! - macOS: `/usr/sbin/taskpolicy -b /usr/bin/sandbox-exec` with embedded Seatbelt `.sb` profiles
//!   and validated `-D WORKSPACE=... -D TMPDIR=...` injection.
//! - Linux: `pre_exec` Landlock (filesystem + ABI v4 TCP network detection), `RLIMIT_CPU`,
//!   `RLIMIT_NOFILE`, `RLIMIT_FSIZE`, `nice(10)`, and optional cgroup v2 slice attachment.
//! - Guaranteed `process_group(0)` isolation with `-pgid` `SIGKILL` cleanup on completion,
//!   timeout, or `CancellationToken` cancellation.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use workbee_core::{NetworkAccess, PolicyProfile, PresetsConfig, SensitivePathPolicy};

pub mod env;
pub mod error;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod preset;
pub mod process;

pub use error::SandboxError;
pub use preset::{ResolvedPreset, resolve_executable, validate_and_resolve_preset};
pub use process::{DEFAULT_MAX_OUTPUT_BYTES, ProcessRunResult, kill_process_group, process_exists};
pub use workbee_core::NetworkAccess as SandboxNetworkAccess;

/// Embedded macOS Seatbelt read-only profile template.
pub const SEATBELT_READONLY_PROFILE: &str = include_str!("../../../profiles/seatbelt-readonly.sb");

/// Embedded macOS Seatbelt workspace-writable profile template.
pub const SEATBELT_WORKSPACE_PROFILE: &str =
    include_str!("../../../profiles/seatbelt-workspace.sb");

/// Runtime status of OS-level network isolation for a sandboxed execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkIsolationStatus {
    /// Outbound/inbound network access is actively denied by the OS sandbox.
    Enforced,
    /// Only loopback TCP and Unix-domain sockets under the session temp dir are permitted;
    /// external network access stays denied (macOS `Editor`/`Verifier` loopback mode).
    LoopbackOnly,
    /// The host OS/kernel does not support OS-level network isolation (e.g. Linux kernel < 6.7
    /// without Landlock ABI v4). Never silently misrepresented as enforced.
    Unavailable { reason: String },
}

impl NetworkIsolationStatus {
    /// Returns `true` if network isolation is actively enforced by the OS.
    pub fn is_enforced(&self) -> bool {
        matches!(self, Self::Enforced)
    }

    /// Returns `true` if the run permits loopback-only networking (external access denied).
    pub fn is_loopback_only(&self) -> bool {
        matches!(self, Self::LoopbackOnly)
    }
}

/// Summary of OS sandbox capabilities on the current host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxCapabilities {
    /// Platform identifier (`"macos"`, `"linux"`, or `"unsupported"`).
    pub platform: &'static str,
    /// Whether OS filesystem write isolation is available.
    pub fs_isolation: bool,
    /// Whether OS network isolation is available and enforced.
    pub network_isolation: NetworkIsolationStatus,
}

/// Linux-specific resource limits applied in `pre_exec` (ignored on macOS).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxResourceLimits {
    /// `RLIMIT_CPU` ceiling in seconds.
    pub cpu_seconds: u64,
    /// `RLIMIT_NOFILE` open file descriptor ceiling.
    pub nofile: u64,
    /// `RLIMIT_FSIZE` maximum single file size in bytes.
    pub fsize_bytes: u64,
    /// Process niceness increment passed to `nice(2)` (spec default: `10`).
    pub nice_increment: i32,
    /// Optional cgroup v2 directory (e.g. `/sys/fs/cgroup/workbee.slice`) whose `cgroup.procs`
    /// will receive the child PID before `exec`.
    pub cgroup_slice: Option<PathBuf>,
}

impl Default for LinuxResourceLimits {
    fn default() -> Self {
        Self {
            cpu_seconds: 180,
            nofile: 256,
            fsize_bytes: 64 * 1024 * 1024,
            nice_increment: 10,
            cgroup_slice: None,
        }
    }
}

/// Configuration for constructing a [`SandboxRunner`].
#[derive(Debug, Clone)]
pub struct SandboxConfig {
    /// Unified permission switch: `true` keeps the workspace read-only, `false` makes it
    /// writable.
    pub read_only: bool,
    /// Workspace directory (canonicalized at construction time).
    pub workspace_root: PathBuf,
    /// Per-session temporary directory: the only writable path of a read-only worker, and
    /// required for a read-write one.
    pub session_tmp_dir: Option<PathBuf>,
    /// Optional shared build cache root (only writable by a read-write worker when configured).
    pub build_cache_dir: Option<PathBuf>,
    /// Preset allowlist configuration from `WorkbeeConfig::presets`.
    pub presets: PresetsConfig,
    /// When `true`, fail closed with [`SandboxError::NetworkIsolationUnavailable`] if the host
    /// kernel cannot enforce OS network isolation.
    pub require_network_isolation: bool,
    /// Effective sandbox network mode, derived from `[permissions].allow_network` /
    /// `allow_loopback` (see [`NetworkAccess::from_flags`]).
    pub network_access: NetworkAccess,
    /// Linux `pre_exec` resource limits and optional cgroup v2 slice.
    pub linux_limits: LinuxResourceLimits,
    /// Sensitive-path policy applied to path-like preset arguments (shared with host file tools).
    pub sensitive: SensitivePathPolicy,
}

impl SandboxConfig {
    /// Creates a read-only sandbox configuration rooted at `workspace_root`.
    pub fn read_only(workspace_root: PathBuf) -> Self {
        Self {
            read_only: true,
            workspace_root,
            session_tmp_dir: None,
            build_cache_dir: None,
            presets: PresetsConfig::default(),
            require_network_isolation: false,
            network_access: NetworkAccess::Deny,
            linux_limits: LinuxResourceLimits::default(),
            sensitive: SensitivePathPolicy::default(),
        }
    }

    /// Creates a read-write sandbox configuration rooted at `workspace_root`.
    pub fn read_write(workspace_root: PathBuf) -> Self {
        Self {
            read_only: false,
            workspace_root,
            session_tmp_dir: None,
            build_cache_dir: None,
            presets: PresetsConfig::default(),
            require_network_isolation: false,
            network_access: NetworkAccess::Deny,
            linux_limits: LinuxResourceLimits::default(),
            sensitive: SensitivePathPolicy::default(),
        }
    }

    /// Creates a read-only sandbox configuration rooted at `workspace_root`.
    ///
    /// Kept for callers written against the per-profile API; identical to
    /// [`Self::read_only`].
    pub fn scout(workspace_root: PathBuf) -> Self {
        Self::read_only(workspace_root)
    }
}

/// Request to run an allowlisted preset inside the OS sandbox.
#[derive(Debug, Clone)]
pub struct PresetRequest {
    /// Preset command name (e.g. `"rg"`, `"git diff"`, `"cargo test"`).
    pub preset: String,
    /// Additional arguments appended after the preset's fixed tokens (validated against path escapes
    /// and dangerous flags).
    pub args: Vec<String>,
    /// Extra environment variables injected into the sandboxed child.
    pub env: BTreeMap<String, String>,
    /// Wall-clock timeout before `-pgid` receives `SIGKILL`.
    pub timeout: Duration,
    /// Maximum bytes captured per stream (`stdout` / `stderr`).
    pub max_output_bytes: usize,
}

impl PresetRequest {
    /// Creates a preset request with default 30-second timeout and 1 MiB stream capture limit.
    pub fn new(preset: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            preset: preset.into(),
            args,
            env: BTreeMap::new(),
            timeout: Duration::from_secs(30),
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        }
    }
}

/// Output of a sandboxed command execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxOutput {
    /// Exit code if the child exited normally; `None` if terminated by signal.
    pub exit_code: Option<i32>,
    /// Captured `stdout` bytes (bounded by `max_output_bytes`).
    pub stdout: Vec<u8>,
    /// Captured `stderr` bytes (bounded by `max_output_bytes`).
    pub stderr: Vec<u8>,
    /// Whether `stdout` was truncated at `max_output_bytes`.
    pub stdout_truncated: bool,
    /// Whether `stderr` was truncated at `max_output_bytes`.
    pub stderr_truncated: bool,
    /// Whether execution was killed due to wall-clock timeout.
    pub timed_out: bool,
    /// Whether execution was killed due to `CancellationToken`.
    pub cancelled: bool,
    /// Wall-clock execution duration.
    pub duration: Duration,
    /// Effective OS network isolation status for this run.
    pub network_isolation: NetworkIsolationStatus,
}

impl SandboxOutput {
    /// Returns `true` if the command exited with code `0` without timing out or being cancelled.
    pub fn success(&self) -> bool {
        !self.timed_out && !self.cancelled && self.exit_code == Some(0)
    }

    fn from_process_result(
        res: ProcessRunResult,
        network_isolation: NetworkIsolationStatus,
    ) -> Self {
        Self {
            exit_code: res.exit_code,
            stdout: res.stdout,
            stderr: res.stderr,
            stdout_truncated: res.stdout_truncated,
            stderr_truncated: res.stderr_truncated,
            timed_out: res.timed_out,
            cancelled: res.cancelled,
            duration: res.duration,
            network_isolation,
        }
    }
}

/// Result of [`SandboxRunner::probe_background_grandchild`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrandchildProbeResult {
    /// PID reported by the spawned background grandchild before cleanup (if captured before kill).
    pub grandchild_pid: Option<u32>,
    /// Execution result of the probe process.
    pub output: SandboxOutput,
}

/// Probes OS sandbox capabilities for the current platform.
pub fn probe_platform_capabilities() -> SandboxCapabilities {
    #[cfg(target_os = "macos")]
    {
        macos::probe_capabilities()
    }
    #[cfg(target_os = "linux")]
    {
        linux::probe_capabilities()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        SandboxCapabilities {
            platform: "unsupported",
            fs_isolation: false,
            network_isolation: NetworkIsolationStatus::Unavailable {
                reason: "unsupported OS platform".to_string(),
            },
        }
    }
}

/// Cross-platform OS sandbox runner for allowlisted `run_preset` commands.
#[derive(Debug, Clone)]
pub struct SandboxRunner {
    read_only: bool,
    canonical_workspace: PathBuf,
    canonical_tmp: Option<PathBuf>,
    canonical_build_cache: Option<PathBuf>,
    presets: PresetsConfig,
    sensitive: SensitivePathPolicy,
    require_network_isolation: bool,
    network_access: NetworkAccess,
    linux_limits: LinuxResourceLimits,
    capabilities: SandboxCapabilities,
}

impl SandboxRunner {
    /// Validates and canonicalizes `config` paths and initializes the sandbox runner.
    pub fn new(config: SandboxConfig) -> Result<Self, SandboxError> {
        let canonical_workspace = std::fs::canonicalize(&config.workspace_root).map_err(|err| {
            SandboxError::InvalidSandboxPath {
                label: "workspace_root",
                path: config.workspace_root.clone(),
                reason: err.to_string(),
            }
        })?;
        if !canonical_workspace.is_dir() {
            return Err(SandboxError::InvalidSandboxPath {
                label: "workspace_root",
                path: canonical_workspace,
                reason: "workspace_root must be a directory".to_string(),
            });
        }

        let canonical_tmp = match config.session_tmp_dir {
            Some(dir) => {
                let canon = std::fs::canonicalize(&dir).map_err(|err| {
                    SandboxError::InvalidSandboxPath {
                        label: "session_tmp_dir",
                        path: dir.clone(),
                        reason: err.to_string(),
                    }
                })?;
                if !canon.is_dir() {
                    return Err(SandboxError::InvalidSandboxPath {
                        label: "session_tmp_dir",
                        path: canon,
                        reason: "session_tmp_dir must be a directory".to_string(),
                    });
                }
                Some(canon)
            }
            None => None,
        };

        let canonical_build_cache = match (!config.read_only, config.build_cache_dir) {
            (true, Some(dir)) => {
                let canon = std::fs::canonicalize(&dir).map_err(|err| {
                    SandboxError::InvalidSandboxPath {
                        label: "build_cache_dir",
                        path: dir.clone(),
                        reason: err.to_string(),
                    }
                })?;
                if !canon.is_dir() {
                    return Err(SandboxError::InvalidSandboxPath {
                        label: "build_cache_dir",
                        path: canon,
                        reason: "build_cache_dir must be a directory".to_string(),
                    });
                }
                Some(canon)
            }
            _ => None,
        };

        // Fail early on invalid Seatbelt parameter characters on macOS.
        #[cfg(target_os = "macos")]
        {
            macos::validate_seatbelt_param("workspace_root", &canonical_workspace)?;
            if let Some(ref tmp) = canonical_tmp {
                macos::validate_seatbelt_param("session_tmp_dir", tmp)?;
            }
            if let Some(ref cache) = canonical_build_cache {
                macos::validate_seatbelt_param("build_cache_dir", cache)?;
            }
        }

        if !config.read_only && canonical_tmp.is_none() {
            return Err(SandboxError::InvalidSandboxPath {
                label: "session_tmp_dir",
                path: canonical_workspace,
                reason: "a read-write sandbox requires a canonicalized session_tmp_dir".to_string(),
            });
        }

        let capabilities = probe_platform_capabilities();

        Ok(Self {
            read_only: config.read_only,
            canonical_workspace,
            canonical_tmp,
            canonical_build_cache,
            presets: config.presets,
            sensitive: config.sensitive,
            require_network_isolation: config.require_network_isolation,
            network_access: config.network_access,
            linux_limits: config.linux_limits,
            capabilities,
        })
    }

    /// Returns the compatibility [`PolicyProfile`] of the active mode.
    pub fn profile(&self) -> PolicyProfile {
        PolicyProfile::from_read_only(self.read_only)
    }

    /// Returns `true` when the sandbox keeps the workspace read-only.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Returns the canonicalized workspace root path.
    pub fn workspace_root(&self) -> &Path {
        &self.canonical_workspace
    }

    /// Returns the canonicalized per-session temporary directory, if configured.
    pub fn session_tmp_dir(&self) -> Option<&Path> {
        self.canonical_tmp.as_deref()
    }

    /// Returns the probed OS sandbox capabilities for this host.
    pub fn capabilities(&self) -> &SandboxCapabilities {
        &self.capabilities
    }

    /// Executes an allowlisted preset inside the OS sandbox with `process_group(0)` isolation and
    /// guaranteed `-pgid` `SIGKILL` cleanup on completion, timeout, or cancellation.
    pub async fn run_preset(
        &self,
        request: &PresetRequest,
        cancel: CancellationToken,
    ) -> Result<SandboxOutput, SandboxError> {
        let resolved = validate_and_resolve_preset(
            self.read_only,
            &self.presets,
            &self.sensitive,
            &self.canonical_workspace,
            &request.preset,
            &request.args,
        )?;

        // Resolve before sandboxing: a tool that is not installed is then one clear error
        // naming the preset and the executable on every platform, and the sandbox launches a
        // single absolute path instead of relying on its own PATH lookup.
        let program = resolve_executable(&resolved.program).ok_or_else(|| {
            SandboxError::ExecutableNotFound {
                preset: resolved.preset.clone(),
                program: resolved.program.clone(),
            }
        })?;
        let program = program.to_string_lossy().into_owned();

        self.exec_internal(
            &program,
            &resolved.args,
            &request.env,
            request.timeout,
            request.max_output_bytes,
            cancel,
        )
        .await
    }

    /// Built-in diagnostic probe (for `workbee doctor` and escape tests): attempts to create/touch
    /// `target` inside the active OS sandbox without exposing arbitrary command execution.
    pub async fn probe_write_attempt(
        &self,
        target: &Path,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<SandboxOutput, SandboxError> {
        let target_str = target
            .to_str()
            .ok_or_else(|| SandboxError::InvalidSandboxPath {
                label: "probe_target",
                path: target.to_path_buf(),
                reason: "target path must be valid UTF-8".to_string(),
            })?;
        let args = vec![target_str.to_string()];
        self.exec_internal(
            "touch",
            &args,
            &BTreeMap::new(),
            timeout,
            DEFAULT_MAX_OUTPUT_BYTES,
            cancel,
        )
        .await
    }

    /// Built-in diagnostic probe (for `workbee doctor` and escape tests): attempts a TCP connect
    /// to `addr` inside the active OS sandbox to verify OS network isolation.
    pub async fn probe_tcp_connect(
        &self,
        addr: SocketAddr,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<SandboxOutput, SandboxError> {
        let script = "import socket, sys; s = socket.create_connection((sys.argv[1], int(sys.argv[2])), timeout=2); s.close()";
        let args = vec![
            "-c".to_string(),
            script.to_string(),
            addr.ip().to_string(),
            addr.port().to_string(),
        ];
        self.exec_internal(
            "python3",
            &args,
            &BTreeMap::new(),
            timeout,
            DEFAULT_MAX_OUTPUT_BYTES,
            cancel,
        )
        .await
    }

    /// Built-in diagnostic probe (for `workbee doctor` and escape tests): spawns a sandboxed process
    /// that forks a background `sleep 60` grandchild, prints the grandchild's PID, and waits until
    /// `timeout` or `cancel` triggers `-pgid` `SIGKILL` cleanup.
    pub async fn probe_background_grandchild(
        &self,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<GrandchildProbeResult, SandboxError> {
        // Fixed internal script (never model-controlled): background a `sleep` grandchild, print
        // its PID, then block. `/bin/sh` starts in milliseconds even on cold CI runners, unlike
        // an interpreter that may need seconds to warm up under `taskpolicy -b`.
        let script = "sleep 60 & echo $!; wait";
        let args = vec!["-c".to_string(), script.to_string()];
        let output = self
            .exec_internal(
                "/bin/sh",
                &args,
                &BTreeMap::new(),
                timeout,
                DEFAULT_MAX_OUTPUT_BYTES,
                cancel,
            )
            .await?;

        let grandchild_pid = String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .and_then(|line| line.trim().parse::<u32>().ok());

        Ok(GrandchildProbeResult {
            grandchild_pid,
            output,
        })
    }

    async fn exec_internal(
        &self,
        program: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        timeout: Duration,
        max_output_bytes: usize,
        cancel: CancellationToken,
    ) -> Result<SandboxOutput, SandboxError> {
        let env = env::build_child_env_with_passthrough(env, &self.presets.env_passthrough)?;
        let (cmd, network_isolation) = self.build_platform_command(program, args, &env)?;
        let res =
            process::spawn_and_supervise(cmd, program, timeout, max_output_bytes, cancel).await?;
        Ok(SandboxOutput::from_process_result(res, network_isolation))
    }

    fn build_platform_command(
        &self,
        program: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<(Command, NetworkIsolationStatus), SandboxError> {
        #[cfg(target_os = "macos")]
        {
            let _ = (&self.linux_limits, self.require_network_isolation);
            macos::build_sandboxed_command(macos::MacosCommandSpec {
                read_only: self.read_only,
                canonical_workspace: &self.canonical_workspace,
                canonical_tmp: self.canonical_tmp.as_deref(),
                canonical_build_cache: self.canonical_build_cache.as_deref(),
                program,
                args,
                env,
                network_access: self.network_access,
            })
        }
        #[cfg(target_os = "linux")]
        {
            linux::build_sandboxed_command(linux::LinuxCommandSpec {
                read_only: self.read_only,
                canonical_workspace: &self.canonical_workspace,
                canonical_tmp: self.canonical_tmp.as_deref(),
                canonical_build_cache: self.canonical_build_cache.as_deref(),
                program,
                args,
                env,
                limits: &self.linux_limits,
                require_network_isolation: self.require_network_isolation,
                network_access: self.network_access,
            })
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (program, args, env);
            Err(SandboxError::UnsupportedPlatform(std::env::consts::OS))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn embedded_seatbelt_profiles_are_non_empty_and_deny_network() {
        assert!(SEATBELT_READONLY_PROFILE.contains("(deny default)"));
        assert!(SEATBELT_READONLY_PROFILE.contains("(deny network*)"));
        assert!(SEATBELT_WORKSPACE_PROFILE.contains("(deny default)"));
        assert!(SEATBELT_WORKSPACE_PROFILE.contains("(deny network*)"));
        assert!(SEATBELT_WORKSPACE_PROFILE.contains("(param \"WORKSPACE\")"));
    }

    #[tokio::test]
    async fn scout_runs_allowlisted_git_and_truncates_large_output() {
        let ws = tempdir().expect("ws");
        let run_git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(ws.path())
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test User"]);
        std::fs::write(ws.path().join("sample.txt"), "base\n").expect("write");
        run_git(&["add", "sample.txt"]);
        run_git(&["commit", "-q", "-m", "base"]);

        let payload = "needle_line_content\n".repeat(100);
        std::fs::write(ws.path().join("sample.txt"), payload).expect("write modified");

        let runner = SandboxRunner::new(SandboxConfig::scout(ws.path().to_path_buf()))
            .expect("create runner");

        let mut req = PresetRequest::new("git diff", vec!["sample.txt".to_string()]);
        req.max_output_bytes = 64;

        let out = runner
            .run_preset(&req, CancellationToken::new())
            .await
            .expect("run git diff");
        assert!(
            out.success(),
            "git diff failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.stdout.len(), 64);
        assert!(out.stdout_truncated);
    }

    #[tokio::test]
    async fn a_preset_with_a_missing_executable_names_the_preset_and_program() {
        let ws = tempdir().expect("ws");
        let cfg = SandboxConfig {
            read_only: true,
            workspace_root: ws.path().to_path_buf(),
            session_tmp_dir: None,
            build_cache_dir: None,
            presets: PresetsConfig {
                scout: vec!["workbee-definitely-missing-tool --flag".to_string()],
                ..PresetsConfig::default()
            },
            require_network_isolation: false,
            network_access: NetworkAccess::Deny,
            linux_limits: LinuxResourceLimits::default(),
            sensitive: SensitivePathPolicy::default(),
        };
        let runner = SandboxRunner::new(cfg).expect("scout runner");
        let err = runner
            .run_preset(
                &PresetRequest::new("workbee-definitely-missing-tool --flag", Vec::new()),
                CancellationToken::new(),
            )
            .await
            .expect_err("missing tool");
        assert!(
            matches!(
                &err,
                SandboxError::ExecutableNotFound { preset, program }
                    if preset == "workbee-definitely-missing-tool --flag"
                        && program == "workbee-definitely-missing-tool"
            ),
            "{err:?}"
        );
        let message = err.to_string();
        assert!(
            message.contains("workbee-definitely-missing-tool"),
            "{message}"
        );
        assert!(message.contains("PATH"), "{message}");
    }

    #[tokio::test]
    async fn sandboxed_child_does_not_inherit_host_environment() {
        let parent = tempdir().expect("parent");
        let ws = parent.path().join("workspace");
        let tmp = parent.path().join("tmp");
        std::fs::create_dir_all(&ws).expect("mkdir ws");
        std::fs::create_dir_all(&tmp).expect("mkdir tmp");

        let cfg = SandboxConfig {
            read_only: false,
            workspace_root: ws,
            session_tmp_dir: Some(tmp),
            build_cache_dir: None,
            presets: PresetsConfig {
                editor: vec!["env".to_string()],
                verifier: Vec::new(),
                ..PresetsConfig::default()
            },
            require_network_isolation: false,
            network_access: NetworkAccess::Deny,
            linux_limits: LinuxResourceLimits::default(),
            sensitive: SensitivePathPolicy::default(),
        };
        let runner = SandboxRunner::new(cfg).expect("editor runner");

        let mut req = PresetRequest::new("env", Vec::new());
        req.env.insert(
            "CARGO_TARGET_DIR".to_string(),
            "/tmp/shared-target".to_string(),
        );
        let out = runner
            .run_preset(&req, CancellationToken::new())
            .await
            .expect("run env");
        assert!(
            out.success(),
            "env failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let stdout = String::from_utf8_lossy(&out.stdout);
        let keys: Vec<&str> = stdout
            .lines()
            .filter_map(|line| line.split_once('=').map(|(k, _)| k))
            .collect();
        assert!(keys.contains(&"CARGO_TARGET_DIR"), "keys: {keys:?}");
        assert!(keys.contains(&"PATH"), "keys: {keys:?}");
        for key in keys {
            assert!(
                env::INHERITED_ENV_KEYS.contains(&key)
                    || env::ALLOWED_CALLER_ENV_KEYS.contains(&key)
                    || key == "TMPDIR"
                    // Injected by macOS libSystem for every process; carries no host data.
                    || key == "__CF_USER_TEXT_ENCODING",
                "unexpected inherited environment variable {key}"
            );
        }

        let mut denied = PresetRequest::new("env", Vec::new());
        denied.env.insert(
            "DYLD_INSERT_LIBRARIES".to_string(),
            "/tmp/x.dylib".to_string(),
        );
        assert!(matches!(
            runner.run_preset(&denied, CancellationToken::new()).await,
            Err(SandboxError::InvalidArgument { .. })
        ));
    }

    #[tokio::test]
    async fn editor_allows_writes_in_workspace_and_tmp_but_denies_outside() {
        let parent = tempdir().expect("parent");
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
            require_network_isolation: false,
            network_access: NetworkAccess::Deny,
            linux_limits: LinuxResourceLimits::default(),
            sensitive: SensitivePathPolicy::default(),
        };
        let runner = SandboxRunner::new(cfg).expect("editor runner");

        let inside_ws = ws.join("allowed.txt");
        let out_ws = runner
            .probe_write_attempt(
                &inside_ws,
                Duration::from_secs(10),
                CancellationToken::new(),
            )
            .await
            .expect("probe ws write");
        assert!(
            out_ws.success(),
            "editor write in workspace should succeed: {}",
            String::from_utf8_lossy(&out_ws.stderr)
        );
        assert!(inside_ws.exists());

        let inside_tmp = tmp.join("scratch.txt");
        let out_tmp = runner
            .probe_write_attempt(
                &inside_tmp,
                Duration::from_secs(10),
                CancellationToken::new(),
            )
            .await
            .expect("probe tmp write");
        assert!(
            out_tmp.success(),
            "editor write in session tmp should succeed: {}",
            String::from_utf8_lossy(&out_tmp.stderr)
        );
        assert!(inside_tmp.exists());

        let outside = parent.path().join("forbidden.txt");
        let out_outside = runner
            .probe_write_attempt(&outside, Duration::from_secs(10), CancellationToken::new())
            .await
            .expect("probe outside write");
        assert!(
            !out_outside.success(),
            "editor write outside workspace must fail"
        );
        assert!(!outside.exists());
    }

    #[tokio::test]
    async fn editor_allows_writes_in_shared_build_cache_dir_when_configured() {
        let parent = tempdir().expect("parent");
        let ws = parent.path().join("workspace");
        let tmp = parent.path().join("tmp");
        let cache = parent.path().join("build-caches");
        std::fs::create_dir_all(&ws).expect("mkdir ws");
        std::fs::create_dir_all(&tmp).expect("mkdir tmp");
        std::fs::create_dir_all(&cache).expect("mkdir cache");

        let cfg = SandboxConfig {
            read_only: false,
            workspace_root: ws,
            session_tmp_dir: Some(tmp),
            build_cache_dir: Some(cache.clone()),
            presets: PresetsConfig::default(),
            require_network_isolation: false,
            network_access: NetworkAccess::Deny,
            linux_limits: LinuxResourceLimits::default(),
            sensitive: SensitivePathPolicy::default(),
        };
        let runner = SandboxRunner::new(cfg).expect("editor runner");

        let inside_cache = cache.join("cargo-target-marker.txt");
        let out_cache = runner
            .probe_write_attempt(
                &inside_cache,
                Duration::from_secs(10),
                CancellationToken::new(),
            )
            .await
            .expect("probe cache write");
        assert!(
            out_cache.success(),
            "editor write in build_cache_dir should succeed: {}",
            String::from_utf8_lossy(&out_cache.stderr)
        );
        assert!(inside_cache.exists());

        let outside = parent.path().join("still-forbidden.txt");
        let out_outside = runner
            .probe_write_attempt(&outside, Duration::from_secs(10), CancellationToken::new())
            .await
            .expect("probe outside write");
        assert!(
            !out_outside.success(),
            "editor write outside workspace/tmp/build_cache_dir must still fail"
        );
        assert!(!outside.exists());
    }
}
