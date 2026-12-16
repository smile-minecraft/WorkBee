//! `workbee doctor`: verified host diagnostics for the sandbox backend, tools, config, and storage.
//!
//! Every check runs against the real host, so a report says what this machine can actually do
//! rather than what the configuration wishes for. Missing prerequisites are diagnosed with their
//! consequence and a non-zero exit code instead of a panic, and an unavailable OS sandbox is a
//! hard failure: WorkBee is fail-closed by design.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use serde::Serialize;
use workbee_broker::llm::LlmProtocol;
use workbee_broker::protocol::BrokerInfoResult;
use workbee_broker::{LlmClient, LlmClientConfig, ProbeReport, RuntimePaths};
use workbee_core::{
    ApiKeySource, CoreError, LlmConfig, ManagedMcpReport, NetworkAccess, PolicyProfile,
    PresetsConfig, ResolvedLlmEndpoint, StorageLayout, WslKind, classify_wsl, windows_drive_mount,
};
use workbee_sandbox::{NetworkIsolationStatus, SandboxCapabilities, probe_platform_capabilities};

use crate::context::RuntimeContext;

/// Severity of one diagnostic check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// The host satisfies the requirement.
    Ok,
    /// Usable, but the host is not in the intended configuration.
    Warn,
    /// WorkBee cannot run safely; the command exits non-zero.
    Fail,
}

impl Level {
    /// Returns the report label of this level.
    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "FAIL",
        }
    }

    /// Maps a level onto the process exit code.
    pub fn exit_code(self) -> ExitCode {
        match self {
            Self::Fail => ExitCode::FAILURE,
            Self::Ok | Self::Warn => ExitCode::SUCCESS,
        }
    }
}

/// One line of the diagnostic report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    /// Short name of the checked subsystem.
    pub name: &'static str,
    /// Outcome of the check.
    pub level: Level,
    /// Human-readable finding, including the consequence of a failure.
    pub detail: String,
}

/// Complete diagnostic report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    /// Checks in reporting order.
    pub checks: Vec<Check>,
}

impl Report {
    /// Returns the worst level in the report.
    pub fn level(&self) -> Level {
        if self.checks.iter().any(|check| check.level == Level::Fail) {
            Level::Fail
        } else if self.checks.iter().any(|check| check.level == Level::Warn) {
            Level::Warn
        } else {
            Level::Ok
        }
    }

    /// Returns the process exit code implied by the report.
    pub fn exit_code(&self) -> ExitCode {
        self.level().exit_code()
    }
}

/// Injectable host probes so the diagnostics can be tested without a specific host.
pub trait HostProbe: std::fmt::Debug {
    /// Probes the OS sandbox backend.
    fn sandbox_capabilities(&self) -> SandboxCapabilities;

    /// Returns the first line of `<program> --version`, or a failure reason.
    fn command_version(&self, program: &str) -> Result<String, String>;

    /// Returns the executable a self-exec broker spawner would launch.
    fn current_executable(&self) -> Result<PathBuf, String>;

    /// Resolves `program` on the host `PATH`, exactly as `tools.runPreset` does before it
    /// launches a sandboxed command.
    fn find_executable(&self, program: &str) -> Option<PathBuf> {
        workbee_sandbox::resolve_executable(program)
    }

    /// Reads the key and lists models of one endpoint; `None` means the probe was skipped.
    fn probe_llm(&self, _endpoint: &ResolvedLlmEndpoint) -> Option<Result<ProbeReport, String>> {
        None
    }

    /// `true` when a Magpie WorkBee selection file exists under `home`.
    ///
    /// Injectable so doctor tests can point at a throwaway home instead of the real one.
    fn magpie_selection_exists(&self, _home: Option<&Path>) -> bool {
        false
    }

    /// `true` when network probes are being skipped (`--offline`).
    ///
    /// Diagnostics that cannot probe must not report an endpoint as unreachable
    /// just because nothing was asked; at most they warn that it was not checked.
    fn is_offline(&self) -> bool {
        false
    }

    /// Reads `broker_info` from a running daemon without starting one (`Ok(None)`: not running).
    fn broker_info(&self, _runtime: &RuntimePaths) -> Result<Option<BrokerInfoResult>, String> {
        Ok(None)
    }

    /// Observed host signals for WSL detection: (osrelease, proc version, WSL_DISTRO_NAME).
    fn platform_signals(&self) -> (Option<String>, Option<String>, Option<String>) {
        (None, None, None)
    }
}

/// Real probe that inspects the host it runs on.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemProbe {
    /// Skip network probes of the LLM endpoint.
    pub offline: bool,
}

impl HostProbe for SystemProbe {
    fn sandbox_capabilities(&self) -> SandboxCapabilities {
        probe_platform_capabilities()
    }

    fn command_version(&self, program: &str) -> Result<String, String> {
        let output = Command::new(program)
            .arg("--version")
            .output()
            .map_err(|err| format!("{program} is not runnable: {err}"))?;
        if !output.status.success() {
            return Err(format!("{program} --version exited with {}", output.status));
        }
        // Some tools print their version on stderr, so both streams are considered.
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let first = stdout
            .lines()
            .chain(stderr.lines())
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("(no version output)");
        Ok(first.to_string())
    }

    fn current_executable(&self) -> Result<PathBuf, String> {
        std::env::current_exe().map_err(|err| err.to_string())
    }

    fn platform_signals(&self) -> (Option<String>, Option<String>, Option<String>) {
        let read = |path: &str| {
            std::fs::read_to_string(path)
                .ok()
                .map(|text| text.trim().to_string())
        };
        (
            read("/proc/sys/kernel/osrelease"),
            read("/proc/version"),
            std::env::var("WSL_DISTRO_NAME").ok(),
        )
    }

    fn probe_llm(&self, endpoint: &ResolvedLlmEndpoint) -> Option<Result<ProbeReport, String>> {
        if self.offline {
            return None;
        }
        let mut config = LlmClientConfig::from_resolved(endpoint);
        // A doctor run should answer quickly even when the endpoint hangs.
        config.stream_idle_timeout = config
            .stream_idle_timeout
            .min(std::time::Duration::from_secs(10));
        let result = crate::ops::block_on(async move {
            LlmClient::new(config)
                .map_err(|err| err.to_string())?
                .probe()
                .await
                .map_err(|err| err.to_string())
        });
        Some(result.unwrap_or_else(|err| Err(err.to_string())))
    }

    fn magpie_selection_exists(&self, home: Option<&Path>) -> bool {
        home.is_some_and(|home| magpie_selection_path(home).exists())
    }

    fn is_offline(&self) -> bool {
        self.offline
    }

    fn broker_info(&self, runtime: &RuntimePaths) -> Result<Option<BrokerInfoResult>, String> {
        let runtime = runtime.clone();
        crate::ops::block_on(async move {
            match workbee_broker::BrokerClient::connect(&runtime).await {
                Ok(client) => client.broker_info().await.map(Some),
                Err(workbee_broker::BrokerError::NotRunning) => Ok(None),
                Err(err) => Err(err),
            }
        })
        .map_err(|err| err.to_string())?
        .map_err(|err| err.to_string())
    }
}

/// The configuration and storage the other checks need, or the error that prevented loading them.
type LoadedHost = Result<LoadedHostState, CoreError>;

/// Configuration path and validated storage layout.
#[derive(Debug, Clone)]
pub struct LoadedHostState {
    /// Resolved `config.toml` path, when one could be resolved.
    pub config_path: Option<PathBuf>,
    /// Validated storage layout.
    pub layout: StorageLayout,
    /// `[llm]` section after environment overrides.
    pub llm: LlmConfig,
    /// Directory Magpie's Library writes, when one could be resolved.
    pub managed_dir: Option<PathBuf>,
    /// Managed MCP servers imported into the effective configuration, and why any were skipped.
    pub mcp_import: ManagedMcpReport,
    /// `[presets]` allowlists, checked for executables that are not installed.
    pub presets: PresetsConfig,
    /// Deprecated configuration keys still in effect. They keep working, so doctor only advises.
    pub deprecations: Vec<String>,
    /// `[rules] rules_max_tokens`: the budget the managed instructions share.
    pub rules_max_tokens: usize,
    /// Sandbox network mode derived from `[permissions] allow_network` / `allow_loopback`.
    pub network_access: NetworkAccess,
    /// Fingerprint of this shell's effective configuration.
    pub fingerprint: String,
    /// Runtime directory of the broker socket.
    pub runtime: RuntimePaths,
}

impl From<RuntimeContext> for LoadedHostState {
    fn from(context: RuntimeContext) -> Self {
        Self {
            config_path: context.config_path().map(Path::to_path_buf),
            layout: context.layout().clone(),
            llm: context.config().llm.clone(),
            managed_dir: context.managed_dir().map(Path::to_path_buf),
            mcp_import: context.mcp_import().clone(),
            presets: context.config().presets.clone(),
            deprecations: context.config().deprecation_warnings(),
            rules_max_tokens: context.config().rules.rules_max_tokens,
            network_access: context.config().permissions.network_access(),
            fingerprint: context.fingerprint(),
            runtime: context.runtime(),
        }
    }
}

/// Runs `workbee doctor` against the real host.
pub fn run(json: bool, offline: bool) -> ExitCode {
    let loaded: LoadedHost = RuntimeContext::load(None).map(LoadedHostState::from);
    let report = diagnose(&SystemProbe { offline }, &loaded);
    if json {
        let body = serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "platform": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            "level": report.level(),
            "checks": report.checks,
        });
        match serde_json::to_string_pretty(&body) {
            Ok(text) => println!("{text}"),
            Err(err) => eprintln!("workbee: {err}"),
        }
        return report.exit_code();
    }
    println!("workbee doctor");
    println!("  version: {}", env!("CARGO_PKG_VERSION"));
    println!(
        "  platform: {}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    for check in &report.checks {
        println!(
            "  [{}] {}: {}",
            check.level.label(),
            check.name,
            check.detail
        );
    }
    println!(
        "workbee doctor: {}",
        match report.level() {
            Level::Ok => "all checks passed",
            Level::Warn => "usable with warnings",
            Level::Fail => "blocking problems found",
        }
    );
    report.exit_code()
}

/// Produces the diagnostic report for `probe`.
///
/// The load result is passed in so a configuration failure becomes one failed check instead of
/// aborting the diagnosis of everything else.
pub fn diagnose(probe: &dyn HostProbe, loaded: &LoadedHost) -> Report {
    let capabilities = probe.sandbox_capabilities();
    let mut checks = vec![
        platform_check(probe),
        sandbox_check(capabilities.clone()),
        command_check(probe, "git", REQUIRED_GIT),
        command_check(probe, "rg", REQUIRED_RG),
        executable_check(probe),
    ];
    if let Some(check) = git_version_check(probe) {
        checks.push(check);
    }

    match loaded {
        Ok(state) => {
            let (osrelease, proc_version, distro_name) = probe.platform_signals();
            if let Some(check) = magpie_check(probe, &state.llm) {
                checks.push(check);
            }
            let wsl = classify_wsl(
                osrelease.as_deref(),
                proc_version.as_deref(),
                distro_name.as_deref(),
            );
            checks.push(config_check(state.config_path.as_deref()));
            if let Some(check) = windows_mount_check(
                wsl,
                state.layout.data_dir(),
                std::env::current_dir().ok().as_deref(),
            ) {
                checks.push(check);
            }
            checks.push(storage_check(&state.layout));
            checks.push(network_check(&capabilities, state.network_access));
            checks.extend(preset_checks(probe, &state.presets));
            checks.extend(deprecation_checks(&state.deprecations));
            checks.extend(api_key_warning_checks(&state.llm));
            checks.extend(llm_checks(probe, &state.llm));
            checks.push(managed_check(
                state.managed_dir.as_deref(),
                state.config_path.as_deref(),
                &state.llm,
                state.rules_max_tokens,
                &state.mcp_import,
            ));
            checks.push(broker_check(probe, state));
        }
        Err(err) => {
            checks.push(Check {
                name: "config",
                level: Level::Fail,
                detail: format!("{err}"),
            });
        }
    }

    Report { checks }
}

/// `true` when `url` points at the local Magpie gateway: the loopback default
/// on port 3425, or equal to an explicit `WORKBEE_MAGPIE_URL` override.
///
/// The override lets an operator (or a test) point doctor at a gateway on a
/// non-default port: a configured `base_url` equal to the validated override
/// is treated as the local Magpie gateway even when its port is not 3425.
fn is_magpie_gateway_url_with_override(url: &str, override_url: Option<&str>) -> bool {
    // One implementation, shared with the managed-directory check, so a gateway is recognized the
    // same way wherever WorkBee reports on it.
    workbee_core::managed::is_local_magpie_gateway(url, override_url)
}

/// Path of the Magpie plugin selection file under a home directory.
fn magpie_selection_path(home: &Path) -> PathBuf {
    home.join(".config")
        .join("magpie-workbee")
        .join("selection.json")
}

/// Magpie-specific diagnosis: the gateway is configured (or selected) but unreachable.
///
/// Fires only when `[llm] base_url` points at the local Magpie gateway (the
/// loopback default on port 3425, or the validated `WORKBEE_MAGPIE_URL`
/// override) or a `~/.config/magpie-workbee/selection.json` exists, and the
/// endpoint probe actually fails. The generic `llm` check already reports the
/// failure; this check names the remedy.
///
/// When nothing was probed — `--offline`, or a leftover selection with no
/// Magpie `base_url` to ask — the gateway is not proven unreachable, so the
/// check warns instead of failing.
fn magpie_check(probe: &dyn HostProbe, llm: &LlmConfig) -> Option<Check> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let override_url = crate::init::magpie_url_override();
    let configured = llm
        .base_url
        .as_deref()
        .is_some_and(|url| is_magpie_gateway_url_with_override(url, override_url.as_deref()));
    let selected = match home.as_deref() {
        Some(home_dir) => probe.magpie_selection_exists(Some(home_dir)),
        None => false,
    };
    if !configured && !selected {
        return None;
    }
    let where_hint = if configured {
        "[llm] base_url points at the local Magpie gateway"
    } else {
        "a Magpie WorkBee selection exists"
    };
    // `None` means no probe could be run: `--offline` skipped it, the endpoint
    // did not resolve while offline, or there is no `base_url` to probe at all.
    let probe_outcome: Option<Result<ProbeReport, String>> = match llm.base_url.as_deref() {
        Some(base_url) => {
            let probe_llm = LlmConfig {
                base_url: Some(base_url.to_string()),
                model: "workbee-probe".to_string(),
                max_retries: 0,
                ..LlmConfig::default()
            };
            match probe_llm.resolve(PolicyProfile::Scout, home.as_deref()) {
                Some(endpoint) => probe.probe_llm(&endpoint),
                None if probe.is_offline() => None,
                None => Some(Err(format!("no endpoint resolved for {base_url}"))),
            }
        }
        None => None,
    };
    match probe_outcome {
        Some(Ok(_)) => None,
        Some(Err(_)) => Some(Check {
            name: "magpie",
            level: Level::Fail,
            detail: format!(
                "{where_hint} but the Magpie gateway is unreachable; confirm the Magpie App \
                 is running, then run `magpie status` to check the gateway; WorkBee bees \
                 cannot reach their model until it answers"
            ),
        }),
        None if probe.is_offline() => Some(Check {
            name: "magpie",
            level: Level::Warn,
            detail: format!(
                "{where_hint} but the Magpie gateway was not probed (--offline); confirm \
                 the Magpie App is running and run `magpie status` to check the gateway \
                 before spawning bees"
            ),
        }),
        None if llm.base_url.is_none() => Some(Check {
            name: "magpie",
            level: Level::Warn,
            detail: format!(
                "{where_hint} but no Magpie base_url is configured, so the gateway was \
                 not probed; run `magpie status` to check the gateway and configure \
                 [llm] base_url before spawning bees"
            ),
        }),
        None => None,
    }
}

/// One check per distinct endpoint: the key source, reachability and whether the model is listed.
fn llm_checks(probe: &dyn HostProbe, llm: &LlmConfig) -> Vec<Check> {
    if !llm.is_enabled() {
        return vec![Check {
            name: "llm",
            level: Level::Fail,
            detail: "no [llm] base_url is configured (nor WORKBEE_LLM_BASE_URL), so every bee \
                     reports runner_unavailable; set it with `workbee init --force \
                     --llm-base-url ...` or edit config.toml"
                .to_string(),
        }];
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut seen: Vec<(LlmProtocol, String, String, String)> = Vec::new();
    let mut checks = Vec::new();
    for profile in [
        PolicyProfile::Scout,
        PolicyProfile::Verifier,
        PolicyProfile::Editor,
    ] {
        let name = crate::ops::profile_name(profile);
        let Some(endpoint) = llm.resolve(profile, home.as_deref()) else {
            checks.push(Check {
                name: "llm",
                level: Level::Warn,
                detail: format!("{name}: no endpoint, so {name} bees cannot run"),
            });
            continue;
        };
        let key = (
            endpoint.protocol,
            endpoint.base_url.clone(),
            endpoint.model.clone(),
            endpoint.api_key.describe(),
        );
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let target = format!(
            "{} via {} @ {} (key {})",
            endpoint.model,
            endpoint.protocol,
            endpoint.base_url,
            endpoint.api_key.describe()
        );
        if let ApiKeySource::File { path } = &endpoint.api_key
            && let Some(check) = key_file_check(path)
        {
            checks.push(check);
        }
        let check = match probe.probe_llm(&endpoint) {
            None => Check {
                name: "llm",
                level: Level::Ok,
                detail: format!("{target}: configured; endpoint not probed (--offline)"),
            },
            Some(Err(err)) => Check {
                name: "llm",
                level: Level::Fail,
                detail: format!("{target}: {err}"),
            },
            Some(Ok(report)) => {
                let key_note = if report.key_found {
                    "key found"
                } else {
                    "no key found (requests are sent unauthenticated)"
                };
                match report.model_listed {
                    Some(true) | None => Check {
                        name: "llm",
                        level: if report.key_found || !endpoint.require_api_key {
                            Level::Ok
                        } else {
                            Level::Fail
                        },
                        detail: format!("{target}: reachable, {key_note}"),
                    },
                    Some(false) => Check {
                        name: "llm",
                        level: Level::Warn,
                        detail: format!(
                            "{target}: reachable, {key_note}, but the endpoint does not list \
                             model {} ({} models listed)",
                            endpoint.model,
                            report.models.len()
                        ),
                    },
                }
            }
        };
        checks.push(check);
    }
    checks
}

/// Warns when an `api_key_file` is readable or writable by group or others.
///
/// The key is only as private as the file; `0600` (or `0400`) keeps it to the owner.
fn key_file_check(path: &Path) -> Option<Check> {
    use std::os::unix::fs::PermissionsExt;

    let mode = std::fs::metadata(path).ok()?.permissions().mode() & 0o777;
    (mode & 0o077 != 0).then(|| Check {
        name: "llm",
        level: Level::Warn,
        detail: format!(
            "api_key_file {} has mode {mode:04o}, so other users can read the key; \
             run `chmod 600 {}`",
            path.display(),
            path.display()
        ),
    })
}

/// One warning per advisory about `[llm] api_key`, and never the key itself.
///
/// The messages come from [`LlmConfig::api_key_warnings`], so `doctor` and `config validate` say
/// exactly the same thing about the same configuration.
fn api_key_warning_checks(llm: &LlmConfig) -> Vec<Check> {
    llm.api_key_warnings()
        .into_iter()
        .map(|detail| Check {
            name: "llm",
            level: Level::Warn,
            detail,
        })
        .collect()
}

/// Reports what Magpie's Library wrote, and whether `[llm]` looks like its work.
///
/// Nothing here is a failure: a host without Magpie, or one where the user wrote `[llm]` by hand,
/// is a perfectly normal host. The check exists so a user connecting Magpie can see what it
/// actually did instead of inferring it from a prompt that changed.
fn managed_check(
    managed_dir: Option<&Path>,
    config_path: Option<&Path>,
    llm: &LlmConfig,
    max_tokens: usize,
    mcp_import: &ManagedMcpReport,
) -> Check {
    let report = match workbee_core::managed::inspect_managed_dir_at(
        managed_dir.map(Path::to_path_buf),
        max_tokens,
    ) {
        Ok(report) => report,
        Err(err) => {
            return Check {
                name: "managed",
                level: Level::Warn,
                detail: format!("managed directory could not be read: {err}"),
            };
        }
    };
    let origin = workbee_core::managed::llm_origin(
        config_path,
        llm,
        crate::init::magpie_url_override().as_deref(),
    );
    let mut detail = report.describe();
    if let Some(instructions) = &report.instructions
        && let Some(warning) = instructions.truncation_warning(max_tokens)
    {
        detail.push_str("; ");
        detail.push_str(&warning);
    }
    if origin.any() {
        detail.push_str(&format!(
            "; [llm] looks written by Magpie ({})",
            origin.describe()
        ));
    }
    detail.push_str("; ");
    detail.push_str(&mcp_import.describe());
    Check {
        name: "managed",
        level: if mcp_import.warnings.is_empty() {
            Level::Ok
        } else {
            Level::Warn
        },
        detail,
    }
}

/// Whether a daemon is running and whether it loaded this shell's configuration.
fn broker_check(probe: &dyn HostProbe, state: &LoadedHostState) -> Check {
    match probe.broker_info(&state.runtime) {
        Ok(None) => Check {
            name: "broker",
            level: Level::Ok,
            detail: "not running; ACP/MCP clients start it on demand".to_string(),
        },
        Ok(Some(info)) if info.config_fingerprint.as_deref() != Some(&state.fingerprint) => Check {
            name: "broker",
            level: Level::Warn,
            detail: format!(
                "pid {} runs with a different configuration than this shell; \
                 `workbee broker restart` applies config.toml",
                info.pid
            ),
        },
        Ok(Some(info)) if info.version != env!("CARGO_PKG_VERSION") => Check {
            name: "broker",
            level: Level::Warn,
            detail: format!(
                "pid {} is workbee {} but this binary is {}; `workbee broker restart`",
                info.pid,
                info.version,
                env!("CARGO_PKG_VERSION")
            ),
        },
        Ok(Some(info)) => Check {
            name: "broker",
            level: Level::Ok,
            detail: format!(
                "pid {} running, {} active session(s), log {}",
                info.pid,
                info.active_sessions,
                info.log_file
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "-".to_string())
            ),
        },
        Err(err) => Check {
            name: "broker",
            level: Level::Warn,
            detail: format!("socket present but the broker did not answer: {err}"),
        },
    }
}

const REQUIRED_GIT: &str = "worktrees and repository inspection need it";
const REQUIRED_RG: &str = "the scout preset allowlist is `rg`, `git status`, `git diff`, `git log`";

/// Verifies the host platform can run the Linux Landlock sandbox.
///
/// On non-WSL hosts this is a no-op pass, so existing doctor results on
/// macOS/Linux are unchanged. Under WSL1 the Landlock sandbox cannot work,
/// which is a blocking failure with upgrade guidance; under WSL2 it passes.
/// A data directory or working directory on a /mnt/<drive>/ mount only
/// warns: git worktrees and file I/O across the 9P bridge are very slow.
fn platform_check(probe: &dyn HostProbe) -> Check {
    let (osrelease, proc_version, distro_name) = probe.platform_signals();
    let kind = classify_wsl(
        osrelease.as_deref(),
        proc_version.as_deref(),
        distro_name.as_deref(),
    );
    match kind {
        WslKind::None => Check {
            name: "platform",
            level: Level::Ok,
            detail: "not running under WSL (native macOS/Linux host)".to_string(),
        },
        WslKind::Wsl2 => Check {
            name: "platform",
            level: Level::Ok,
            detail: "WSL2 detected; the Linux Landlock sandbox is available".to_string(),
        },
        WslKind::Wsl1 => Check {
            name: "platform",
            level: Level::Fail,
            detail: "WSL1 detected: it has no namespaces, so the Landlock sandbox is \
                     unavailable and WorkBee cannot run fail-closed. Upgrade the \
                     distribution to WSL2 with `wsl --set-version <distro> 2` in \
                     PowerShell, then restart the distribution."
                .to_string(),
        },
        WslKind::Unknown => Check {
            name: "platform",
            level: Level::Warn,
            detail: "WSL detected but the generation could not be determined; \
                     if the sandbox fails, upgrade to WSL2 with \
                     `wsl --set-version <distro> 2` in PowerShell."
                .to_string(),
        },
    }
}

/// Warns when the data directory or working directory sits on a Windows drive.
///
/// Only relevant under WSL; returns None elsewhere so other hosts are
/// unaffected. Kept in the report even though it is a warning, because the
/// same slowdown hits git worktrees and every file read.
fn windows_mount_check(wsl: WslKind, data_dir: &Path, cwd: Option<&Path>) -> Option<Check> {
    if wsl == WslKind::None {
        return None;
    }
    let (path, drive) = std::iter::once(data_dir)
        .chain(cwd)
        .find_map(|path| windows_drive_mount(path).map(|drive| (path, drive)))?;
    Some(Check {
        name: "windows_mount",
        level: Level::Warn,
        detail: format!(
            "{} is on the Windows {}: drive (/mnt/{}/), where git worktrees and file I/O \
             are very slow across the 9P bridge; move the data directory and your \
             repositories onto the WSL native filesystem (for example under ~/)",
            path.display(),
            drive.to_ascii_uppercase(),
            drive,
        ),
    })
}

/// Reports what the configured `[permissions]` network mode actually grants on this platform.
fn network_check(capabilities: &SandboxCapabilities, access: NetworkAccess) -> Check {
    let (level, detail) = match access {
        NetworkAccess::Deny => (Level::Ok, "presets run without network access".to_string()),
        NetworkAccess::Full => (
            Level::Warn,
            "allow_network = true: presets have unrestricted network access inside the OS sandbox"
                .to_string(),
        ),
        NetworkAccess::Loopback if capabilities.platform == "macos" => (
            Level::Ok,
            "allow_loopback = true: read-write presets may use loopback TCP (127.0.0.1 / ::1) \
             and Unix sockets under the session temp dir; external access stays denied and \
             read-only sessions stay fully denied. Seatbelt also lets presets bind 0.0.0.0 in \
             this mode"
                .to_string(),
        ),
        NetworkAccess::Loopback if capabilities.platform == "linux" => (
            Level::Warn,
            "allow_loopback = true has no effect on Linux: Landlock ABI v4 filters TCP by port, \
             not by address, so presets keep the same network isolation as with it off"
                .to_string(),
        ),
        NetworkAccess::Loopback => (
            Level::Warn,
            format!(
                "allow_loopback = true has no effect on {}: no OS sandbox can grant loopback-only \
                 access here",
                capabilities.platform
            ),
        ),
    };
    Check {
        name: "network",
        level,
        detail,
    }
}

fn sandbox_check(capabilities: SandboxCapabilities) -> Check {
    let network = match &capabilities.network_isolation {
        // Host capability probes never report LoopbackOnly; the configured mode is reported by
        // `network_check`.
        NetworkIsolationStatus::Enforced | NetworkIsolationStatus::LoopbackOnly => {
            "OS network isolation is enforced".to_string()
        }
        NetworkIsolationStatus::Unavailable { reason } => {
            format!("OS network isolation is unavailable ({reason})")
        }
    };
    if capabilities.fs_isolation {
        Check {
            name: "sandbox",
            level: Level::Ok,
            detail: format!(
                "{} filesystem isolation is available; {network}",
                capabilities.platform
            ),
        }
    } else {
        Check {
            name: "sandbox",
            level: Level::Fail,
            detail: format!(
                "{} filesystem isolation is unavailable, so presets cannot run fail-closed ({network})",
                capabilities.platform
            ),
        }
    }
}

fn command_check(probe: &dyn HostProbe, program: &'static str, why: &str) -> Check {
    match probe.command_version(program) {
        Ok(version) => Check {
            name: program,
            level: Level::Ok,
            detail: version,
        },
        Err(err) => Check {
            name: program,
            level: Level::Fail,
            detail: format!("{err} ({why})"),
        },
    }
}

/// Reports whether git is new enough for the `mergeConflicts` dry run.
///
/// `git merge-tree --write-tree` landed in git 2.38; older hosts still run every bee, they
/// only get `mergeConflicts: null` with a reason from `bee_status`. Returns `None` when git
/// itself is missing, because the `git` command check already fails in that case.
fn git_version_check(probe: &dyn HostProbe) -> Option<Check> {
    let line = probe.command_version("git").ok()?;
    let (min_major, min_minor) = workbee_core::MIN_GIT_MERGE_TREE_VERSION;
    Some(match workbee_core::parse_git_version(&line) {
        Some(version) if workbee_core::git_supports_merge_tree(version) => Check {
            name: "git version",
            level: Level::Ok,
            detail: format!("{line}: mergeConflicts is available"),
        },
        Some(version) => Check {
            name: "git version",
            level: Level::Warn,
            detail: format!(
                "git {}.{}.{} is older than {min_major}.{min_minor}: `bee_status` will report \
                 mergeConflicts: null (upgrade git to compare editor branches)",
                version.0, version.1, version.2
            ),
        },
        None => Check {
            name: "git version",
            level: Level::Warn,
            detail: format!(
                "could not read a version from '{line}': `bee_status` will report \
                 mergeConflicts: null unless git is >= {min_major}.{min_minor}"
            ),
        },
    })
}

/// One warning per executable that an allowlisted preset needs but the host does not have.
///
/// `tools.runPreset` resolves the executable before it launches anything, so a missing tool is a
/// clear runtime error; doctor reports it before a bee runs into it. Presets sharing a program
/// (`rg` is in the default allowlist) produce one warning naming an example preset. The unified
/// `[presets].allow` list is what runs, so that is what is checked.
/// Advisory check for deprecated configuration keys that still work.
///
/// Nothing is emitted when the configuration uses only current keys, so the check list is
/// unchanged for a clean config.
fn deprecation_checks(deprecations: &[String]) -> Vec<Check> {
    deprecations
        .iter()
        .map(|warning| Check {
            name: "config_keys",
            level: Level::Warn,
            detail: format!("{warning}; run `workbee init` for a current template"),
        })
        .collect()
}

fn preset_checks(probe: &dyn HostProbe, presets: &PresetsConfig) -> Vec<Check> {
    // The unified allowlist merges `[presets].allow` with the deprecated per-profile keys, so
    // it has to outlive the loop that borrows preset names out of it.
    let allow = presets.effective_allow();
    let mut missing: Vec<(&str, &str)> = Vec::new();
    for preset in &allow {
        let preset = preset.as_str();
        let Some(program) = preset.split_whitespace().next() else {
            continue;
        };
        if missing.iter().any(|(known, _)| *known == program) {
            continue;
        }
        if probe.find_executable(program).is_none() {
            missing.push((program, preset));
        }
    }
    missing
        .into_iter()
        .map(|(program, preset)| Check {
            name: "preset",
            level: Level::Warn,
            detail: format!(
                "preset '{preset}' is allowlisted but '{program}' is not on PATH; \
                 tools.runPreset will report it as not found"
            ),
        })
        .collect()
}

fn executable_check(probe: &dyn HostProbe) -> Check {
    match probe.current_executable() {
        Ok(path) => Check {
            name: "executable",
            level: Level::Ok,
            detail: format!(
                "{} can start the broker it talks to (self-exec `--broker`)",
                path.display()
            ),
        },
        Err(err) => Check {
            name: "executable",
            level: Level::Fail,
            detail: format!("cannot resolve the current executable: {err}"),
        },
    }
}

fn config_check(path: Option<&Path>) -> Check {
    match path {
        Some(path) if path.exists() => Check {
            name: "config",
            level: Level::Ok,
            detail: format!("{} loaded", path.display()),
        },
        Some(path) => Check {
            name: "config",
            level: Level::Warn,
            detail: format!(
                "{} does not exist; built-in defaults are in effect (run `workbee init`)",
                path.display()
            ),
        },
        None => Check {
            name: "config",
            level: Level::Warn,
            detail: "no configuration path is resolvable; built-in defaults are in effect"
                .to_string(),
        },
    }
}

fn storage_check(layout: &StorageLayout) -> Check {
    if layout.is_ephemeral_fallback() {
        return Check {
            name: "data_dir",
            level: Level::Warn,
            detail: format!(
                "{} is an ephemeral fallback because the configured volume is not mounted; \
                 worktrees, transcripts, and telemetry will not survive a reboot",
                layout.data_dir().display()
            ),
        };
    }
    let data_dir = layout.data_dir();
    if !data_dir.exists() {
        return Check {
            name: "data_dir",
            level: Level::Warn,
            detail: format!(
                "{} does not exist yet; `workbee init` or a broker start creates it",
                data_dir.display()
            ),
        };
    }
    match probe_write(data_dir) {
        Ok(()) => Check {
            name: "data_dir",
            level: Level::Ok,
            detail: format!("{} is writable", data_dir.display()),
        },
        Err(err) => Check {
            name: "data_dir",
            level: Level::Fail,
            detail: format!("{} is not writable: {err}", data_dir.display()),
        },
    }
}

fn probe_write(dir: &Path) -> Result<(), String> {
    let probe = dir.join(format!(".workbee-doctor-{}", std::process::id()));
    std::fs::write(&probe, b"probe").map_err(|err| err.to_string())?;
    std::fs::remove_file(&probe).map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_key_file_others_can_read_is_flagged() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tmp");
        let key = tmp.path().join("key");
        std::fs::write(&key, "sk-test\n").expect("write");
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        let check = key_file_check(&key).expect("0644 is flagged");
        assert_eq!(check.level, Level::Warn);
        assert!(check.detail.contains("0644"), "{}", check.detail);
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        assert!(key_file_check(&key).is_none());
        assert!(key_file_check(&tmp.path().join("absent")).is_none());
    }

    use super::*;
    use workbee_core::{MissingDataDirPolicy, RetentionConfig, RulesConfig};

    #[derive(Debug)]
    struct FakeProbe {
        capabilities: SandboxCapabilities,
        git: Result<String, String>,
        rg: Result<String, String>,
        platform: (Option<String>, Option<String>, Option<String>),
    }

    impl FakeProbe {
        fn healthy() -> Self {
            Self {
                capabilities: SandboxCapabilities {
                    platform: "macos",
                    fs_isolation: true,
                    network_isolation: NetworkIsolationStatus::Enforced,
                },
                git: Ok("git version 2.55.0".to_string()),
                rg: Ok("ripgrep 16.0.0".to_string()),
                platform: (None, None, None),
            }
        }
    }

    impl HostProbe for FakeProbe {
        fn sandbox_capabilities(&self) -> SandboxCapabilities {
            self.capabilities.clone()
        }

        fn command_version(&self, program: &str) -> Result<String, String> {
            match program {
                "git" => self.git.clone(),
                "rg" => self.rg.clone(),
                other => Err(format!("{other} is not runnable")),
            }
        }

        fn current_executable(&self) -> Result<PathBuf, String> {
            Ok(PathBuf::from("/usr/local/bin/workbee"))
        }

        fn find_executable(&self, program: &str) -> Option<PathBuf> {
            matches!(program, "git" | "rg").then(|| PathBuf::from(format!("/usr/bin/{program}")))
        }

        fn platform_signals(&self) -> (Option<String>, Option<String>, Option<String>) {
            self.platform.clone()
        }
    }

    #[derive(Debug)]
    struct NeverMounted;

    impl workbee_core::MountChecker for NeverMounted {
        fn is_separate_mount(&self, _volume_mount_point: &Path) -> Result<bool, CoreError> {
            Ok(false)
        }
    }

    fn state_at(data_dir: PathBuf) -> LoadedHostState {
        let layout = StorageLayout::resolve(
            data_dir.clone(),
            MissingDataDirPolicy::Fail,
            RetentionConfig::default(),
        )
        .expect("layout");
        LoadedHostState {
            config_path: Some(data_dir.join("config.toml")),
            layout,
            llm: configured_llm(),
            managed_dir: Some(data_dir.join("managed")),
            mcp_import: ManagedMcpReport::default(),
            deprecations: Vec::new(),
            presets: PresetsConfig {
                allow: Some(vec!["rg".to_string(), "git status".to_string()]),
                ..PresetsConfig::default()
            },
            rules_max_tokens: RulesConfig::default().rules_max_tokens,
            network_access: NetworkAccess::Deny,
            fingerprint: "blake3:shell".to_string(),
            runtime: RuntimePaths::new("/nonexistent-workbee-runtime"),
        }
    }

    fn configured_llm() -> LlmConfig {
        LlmConfig {
            base_url: Some("http://127.0.0.1:4000/v1".to_string()),
            model: "fast".to_string(),
            ..LlmConfig::default()
        }
    }

    #[derive(Debug)]
    struct EndpointProbe {
        llm: Result<ProbeReport, String>,
        broker_fingerprint: Option<&'static str>,
    }

    impl HostProbe for EndpointProbe {
        fn sandbox_capabilities(&self) -> SandboxCapabilities {
            FakeProbe::healthy().capabilities
        }
        fn command_version(&self, program: &str) -> Result<String, String> {
            FakeProbe::healthy().command_version(program)
        }
        fn current_executable(&self) -> Result<PathBuf, String> {
            Ok(PathBuf::from("/usr/local/bin/workbee"))
        }
        fn probe_llm(
            &self,
            _endpoint: &ResolvedLlmEndpoint,
        ) -> Option<Result<ProbeReport, String>> {
            Some(self.llm.clone())
        }
        fn broker_info(&self, _runtime: &RuntimePaths) -> Result<Option<BrokerInfoResult>, String> {
            Ok(self.broker_fingerprint.map(|fingerprint| {
                serde_json::from_value(serde_json::json!({
                    "protocolVersion": 1, "pid": 77, "dataDir": "/d", "dataDirStatus": "ready",
                    "dataDirEphemeral": false, "ramFreeRatio": 0.5, "minFreeRamRatio": 0.2,
                    "ramThrottled": false,
                    "queue": {"io": {"limit": 1, "inUse": 0, "available": 1},
                              "exec": {"limit": 1, "inUse": 0, "available": 1},
                              "ramThrottled": false, "ramFreeRatio": 0.5},
                    "activeSessions": 0, "retainedSessions": 0, "allowedProfiles": [],
                    "allowedPresets": [],
                    "cache": {"entries": 0, "bytes": 0, "capacityBytes": 0, "hits": 0, "misses": 0, "evictions": 0},
                    "worktrees": {"root": "/w", "shareBuildCaches": true, "staleTtlMins": 60, "retained": 0},
                    "startedAt": "2026-12-06T00:00:00Z",
                    "version": env!("CARGO_PKG_VERSION"),
                    "configFingerprint": fingerprint,
                }))
                .expect("broker info")
            }))
        }
    }

    #[test]
    fn an_unconfigured_llm_is_a_blocking_failure() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mut state = state_at(tmp.path().to_path_buf());
        state.llm = LlmConfig::default();
        let report = diagnose(&FakeProbe::healthy(), &Ok(state));
        let check = find(&report, "llm");
        assert_eq!(check.level, Level::Fail);
        assert!(
            check.detail.contains("runner_unavailable"),
            "{}",
            check.detail
        );
        assert_eq!(report.exit_code(), ExitCode::FAILURE);
    }

    /// Reports the protocol of every endpoint it probes, so doctor output says what was tested.
    #[derive(Debug)]
    struct ProtocolProbe {
        probed: std::sync::Mutex<Vec<LlmProtocol>>,
    }

    impl ProtocolProbe {
        fn new() -> Self {
            Self {
                probed: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn protocols(&self) -> Vec<LlmProtocol> {
            self.probed.lock().expect("probed").clone()
        }
    }

    impl HostProbe for ProtocolProbe {
        fn sandbox_capabilities(&self) -> SandboxCapabilities {
            FakeProbe::healthy().capabilities
        }
        fn command_version(&self, program: &str) -> Result<String, String> {
            FakeProbe::healthy().command_version(program)
        }
        fn current_executable(&self) -> Result<PathBuf, String> {
            Ok(PathBuf::from("/usr/local/bin/workbee"))
        }
        fn probe_llm(&self, endpoint: &ResolvedLlmEndpoint) -> Option<Result<ProbeReport, String>> {
            self.probed.lock().expect("probed").push(endpoint.protocol);
            Some(Ok(ProbeReport {
                protocol: endpoint.protocol,
                key_found: true,
                models: vec![endpoint.model.clone()],
                model_listed: Some(true),
            }))
        }
    }

    #[test]
    fn each_profile_is_probed_with_its_own_protocol() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mut state = state_at(tmp.path().to_path_buf());
        state.llm = LlmConfig {
            base_url: Some("http://127.0.0.1:4000/v1".to_string()),
            model: "fast".to_string(),
            protocol: LlmProtocol::OpenAiChat,
            ..LlmConfig::default()
        };
        state.llm.profiles.editor = Some(workbee_core::LlmEndpointOverride {
            protocol: Some(LlmProtocol::AnthropicMessages),
            base_url: Some("https://api.anthropic.com".to_string()),
            ..workbee_core::LlmEndpointOverride::default()
        });
        let probe = ProtocolProbe::new();
        let report = diagnose(&probe, &Ok(state));
        let details: Vec<&str> = report
            .checks
            .iter()
            .filter(|check| check.name == "llm")
            .map(|check| check.detail.as_str())
            .collect();
        assert!(
            details
                .iter()
                .any(|detail| detail.contains("via anthropic_messages")),
            "{details:?}"
        );
        assert!(
            details
                .iter()
                .any(|detail| detail.contains("via openai_chat")),
            "{details:?}"
        );
        assert!(
            report
                .checks
                .iter()
                .filter(|check| check.name == "llm")
                .all(|check| check.level == Level::Ok),
            "{:?}",
            report.checks
        );
        let mut protocols = probe.protocols();
        protocols.sort_by_key(|protocol| protocol.as_str());
        protocols.dedup();
        assert_eq!(
            protocols,
            vec![LlmProtocol::AnthropicMessages, LlmProtocol::OpenAiChat]
        );
    }

    #[test]
    fn the_llm_probe_and_broker_fingerprint_are_reported() {
        let tmp = tempfile::tempdir().expect("tmp");
        let state = || Ok(state_at(tmp.path().to_path_buf()));
        let reachable = EndpointProbe {
            llm: Ok(ProbeReport {
                protocol: LlmProtocol::OpenAiChat,
                key_found: true,
                models: vec!["fast".to_string()],
                model_listed: Some(true),
            }),
            broker_fingerprint: Some("blake3:shell"),
        };
        let report = diagnose(&reachable, &state());
        assert_eq!(find(&report, "llm").level, Level::Ok);
        assert_eq!(find(&report, "broker").level, Level::Ok);

        let unknown_model = EndpointProbe {
            llm: Ok(ProbeReport {
                protocol: LlmProtocol::OpenAiChat,
                key_found: true,
                models: vec!["other".to_string()],
                model_listed: Some(false),
            }),
            broker_fingerprint: Some("blake3:someone-else"),
        };
        let report = diagnose(&unknown_model, &state());
        assert_eq!(find(&report, "llm").level, Level::Warn);
        let broker = find(&report, "broker");
        assert_eq!(broker.level, Level::Warn);
        assert!(
            broker.detail.contains("broker restart"),
            "{}",
            broker.detail
        );

        let down = EndpointProbe {
            llm: Err("LLM request failed: connection refused".to_string()),
            broker_fingerprint: None,
        };
        let report = diagnose(&down, &state());
        assert_eq!(find(&report, "llm").level, Level::Fail);
        assert!(find(&report, "broker").detail.contains("not running"));
    }

    #[derive(Debug)]
    struct MagpieProbe {
        llm: Result<ProbeReport, String>,
        selection: bool,
        offline: bool,
    }

    impl HostProbe for MagpieProbe {
        fn sandbox_capabilities(&self) -> SandboxCapabilities {
            FakeProbe::healthy().capabilities
        }
        fn command_version(&self, program: &str) -> Result<String, String> {
            FakeProbe::healthy().command_version(program)
        }
        fn current_executable(&self) -> Result<PathBuf, String> {
            Ok(PathBuf::from("/usr/local/bin/workbee"))
        }
        fn probe_llm(
            &self,
            _endpoint: &ResolvedLlmEndpoint,
        ) -> Option<Result<ProbeReport, String>> {
            Some(self.llm.clone())
        }
        fn magpie_selection_exists(&self, _home: Option<&Path>) -> bool {
            self.selection
        }
        fn is_offline(&self) -> bool {
            self.offline
        }
    }

    #[test]
    fn an_offline_magpie_gateway_gets_a_status_diagnosis() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mut state = state_at(tmp.path().to_path_buf());
        state.llm = LlmConfig {
            base_url: Some("http://127.0.0.1:3425/v1".to_string()),
            model: "group/fast".to_string(),
            ..LlmConfig::default()
        };
        let probe = MagpieProbe {
            llm: Err("connection refused".to_string()),
            selection: false,
            offline: false,
        };
        let report = diagnose(&probe, &Ok(state));
        let check = find(&report, "magpie");
        assert_eq!(check.level, Level::Fail);
        assert!(check.detail.contains("Magpie App"), "{}", check.detail);
        assert!(check.detail.contains("magpie status"), "{}", check.detail);
        assert_eq!(report.exit_code(), ExitCode::FAILURE);
        let body = serde_json::json!({ "checks": report.checks });
        let text = serde_json::to_string(&body).expect("serialize");
        assert!(text.contains("\"name\":\"magpie\""), "{text}");
        assert!(text.contains("magpie status"), "{text}");
    }

    #[test]
    fn a_magpie_selection_without_a_gateway_endpoint_is_diagnosed() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mut state = state_at(tmp.path().to_path_buf());
        state.llm = LlmConfig {
            base_url: Some("http://127.0.0.1:4000/v1".to_string()),
            model: "fast".to_string(),
            ..LlmConfig::default()
        };
        let probe = MagpieProbe {
            llm: Err("connection refused".to_string()),
            selection: true,
            offline: false,
        };
        let report = diagnose(&probe, &Ok(state));
        let check = find(&report, "magpie");
        assert_eq!(check.level, Level::Fail);
        assert!(check.detail.contains("magpie status"), "{}", check.detail);
    }

    #[test]
    fn a_reachable_magpie_gateway_needs_no_extra_check() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mut state = state_at(tmp.path().to_path_buf());
        state.llm = LlmConfig {
            base_url: Some("http://127.0.0.1:3425/v1".to_string()),
            model: "group/fast".to_string(),
            ..LlmConfig::default()
        };
        let probe = MagpieProbe {
            llm: Ok(ProbeReport {
                protocol: LlmProtocol::OpenAiChat,
                key_found: true,
                models: vec!["group/fast".to_string()],
                model_listed: Some(true),
            }),
            selection: false,
            offline: false,
        };
        let report = diagnose(&probe, &Ok(state));
        assert!(report.checks.iter().all(|check| check.name != "magpie"));
    }

    #[test]
    fn a_leftover_selection_alone_offline_warns_instead_of_failing() {
        // Only a residual selection.json, `--offline`, and no Magpie base_url:
        // nothing was probed, so the magpie check must not claim the gateway is
        // unreachable (the generic llm check still reports the missing endpoint).
        let tmp = tempfile::tempdir().expect("tmp");
        let mut state = state_at(tmp.path().to_path_buf());
        state.llm = LlmConfig {
            base_url: None,
            model: "group/fast".to_string(),
            ..LlmConfig::default()
        };
        let probe = MagpieProbe {
            llm: Err("connection refused".to_string()),
            selection: true,
            offline: true,
        };
        let report = diagnose(&probe, &Ok(state));
        let check = find(&report, "magpie");
        assert_eq!(check.level, Level::Warn);
        assert!(check.detail.contains("--offline"), "{}", check.detail);
        assert!(check.detail.contains("magpie status"), "{}", check.detail);
    }

    #[test]
    fn magpie_gateway_url_matches_only_the_local_gateway_port() {
        assert!(is_magpie_gateway_url_with_override(
            "http://127.0.0.1:3425/v1",
            None
        ));
        assert!(is_magpie_gateway_url_with_override(
            "http://localhost:3425/v1/chat/completions",
            None
        ));
        assert!(!is_magpie_gateway_url_with_override(
            "http://127.0.0.1:3426/v1",
            None
        ));
        assert!(!is_magpie_gateway_url_with_override(
            "https://api.example.com:3425/v1",
            None
        ));
        assert!(!is_magpie_gateway_url_with_override(
            "http://127.0.0.1/v1",
            None
        ));
        // A validated WORKBEE_MAGPIE_URL override also counts as the gateway,
        // whatever its port, so tests can use a dead loopback port.
        let dead = "http://127.0.0.1:59999/v1";
        assert!(!is_magpie_gateway_url_with_override(dead, None));
        assert!(is_magpie_gateway_url_with_override(dead, Some(dead)));
        assert!(is_magpie_gateway_url_with_override(
            "http://127.0.0.1:59999/v1/",
            Some(dead)
        ));
        assert!(!is_magpie_gateway_url_with_override(
            dead,
            Some("http://127.0.0.1:3425/v1")
        ));
    }

    /// A key assembled only in the test, so no fixture holds a literal token.
    fn test_key() -> String {
        ["gw", "-test-", "0123456789", "abcdef"].concat()
    }

    fn masked(key: &str) -> String {
        let prefix: String = key.chars().take(4).collect();
        format!("{prefix}\u{2026}<masked, {} chars>", key.chars().count())
    }

    #[test]
    fn a_stored_key_is_never_printed_by_doctor() {
        let tmp = tempfile::tempdir().expect("tmp");
        let key = test_key();
        let mut state = state_at(tmp.path().to_path_buf());
        state.llm = LlmConfig {
            base_url: Some("http://127.0.0.1:4000/v1".to_string()),
            model: "fast".to_string(),
            api_key: Some(workbee_core::PlaintextApiKey::new(key.clone())),
            ..LlmConfig::default()
        };
        let probe = EndpointProbe {
            llm: Ok(ProbeReport {
                protocol: LlmProtocol::OpenAiChat,
                key_found: true,
                models: vec!["fast".to_string()],
                model_listed: Some(true),
            }),
            broker_fingerprint: None,
        };
        let report = diagnose(&probe, &Ok(state));
        let text = serde_json::to_string(&report.checks).expect("serialize");
        assert!(!text.contains(&key), "{text}");
        assert!(text.contains("<masked, "), "{text}");
        let llm = report
            .checks
            .iter()
            .find(|check| check.name == "llm")
            .expect("llm check");
        assert!(
            llm.detail
                .contains(&format!("env:WORKBEE_LLM_API_KEY|config:{}", masked(&key))),
            "{}",
            llm.detail
        );
    }

    #[test]
    fn a_stored_key_beside_a_named_source_warns_about_the_ignored_source() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mut state = state_at(tmp.path().to_path_buf());
        let key_file = tmp.path().join("magpie.key");
        std::fs::write(&key_file, "older-key\n").expect("write");
        let key = test_key();
        state.llm = LlmConfig {
            base_url: Some("http://127.0.0.1:4000/v1".to_string()),
            model: "fast".to_string(),
            api_key: Some(workbee_core::PlaintextApiKey::new(key.clone())),
            api_key_file: Some(key_file.clone()),
            ..LlmConfig::default()
        };
        let report = diagnose(&FakeProbe::healthy(), &Ok(state));
        let warnings: Vec<&Check> = report
            .checks
            .iter()
            .filter(|check| check.name == "llm" && check.level == Level::Warn)
            .collect();
        assert!(
            warnings
                .iter()
                .any(|check| check.detail.contains("api_key_file")
                    && check.detail.contains("stored key wins")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().all(|check| !check.detail.contains(&key)),
            "{warnings:?}"
        );
        assert_eq!(
            report.level(),
            Level::Warn,
            "a legal but unintended configuration is a warning, never a failure"
        );
    }

    #[test]
    fn the_managed_check_reports_what_magpie_wrote() {
        let tmp = tempfile::tempdir().expect("tmp");
        let managed = tmp.path().join("managed");
        std::fs::create_dir_all(managed.join("skills/academy-guide")).expect("mkdir");
        std::fs::write(
            managed.join("AGENTS.md"),
            "<!-- magpie:begin · written by magpie from its Library -->\n\
             Answer in the user's language.\n\
             <!-- magpie:end -->\n",
        )
        .expect("write");
        std::fs::write(managed.join("skills/academy-guide/SKILL.md"), "guide").expect("write");
        let config_path = tmp.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[llm]\n# magpie: points at magpie's local gateway\n\
             base_url = \"http://127.0.0.1:3425/v1\"\n",
        )
        .expect("write");

        let mut state = state_at(tmp.path().to_path_buf());
        state.managed_dir = Some(managed.clone());
        state.config_path = Some(config_path);
        state.llm = LlmConfig {
            base_url: Some("http://127.0.0.1:3425/v1".to_string()),
            model: "group/fast".to_string(),
            ..LlmConfig::default()
        };
        let report = diagnose(&FakeProbe::healthy(), &Ok(state));
        let check = find(&report, "managed");
        assert_eq!(check.level, Level::Ok, "{}", check.detail);
        assert!(check.detail.contains("1 skill"), "{}", check.detail);
        assert!(check.detail.contains("AGENTS.md"), "{}", check.detail);
        assert!(
            check.detail.contains("base_url"),
            "the Magpie origin is named: {}",
            check.detail
        );
    }

    #[test]
    fn the_managed_check_reports_mcp_servers_without_printing_secret_values() {
        use workbee_core::{WorkbeeConfig, import_managed_mcp};

        let tmp = tempfile::tempdir().expect("tmp");
        let managed = tmp.path().join("managed");
        std::fs::create_dir_all(&managed).expect("mkdir");
        let secret = "token-do-not-print-in-doctor";
        let header_secret = "header-must-not-leak";
        let query_secret = "query-must-not-leak";
        std::fs::write(
            managed.join("mcp.json"),
            format!(
                r#"{{"mcpServers":{{"remote":{{"type":"http","url":"https://mcp.example.test/mcp?api_key={query_secret}","headers":{{"X-Token":"{header_secret}"}}}},"local":{{"command":"/bin/sh","env":{{"TOKEN":"{secret}"}}}}}}}}"#
            ),
        )
        .expect("write mcp.json");
        let mut config = WorkbeeConfig::default();
        config.mcp.servers.insert(
            "local".to_string(),
            workbee_core::McpServerConfig::stdio("/local/mcp"),
        );
        let mcp_import = import_managed_mcp(&mut config, Some(&managed));
        assert!(!mcp_import.describe().contains(secret), "{mcp_import:?}");
        assert!(
            !mcp_import.describe().contains(header_secret),
            "{mcp_import:?}"
        );
        assert!(
            !mcp_import.describe().contains(query_secret),
            "{mcp_import:?}"
        );

        let mut state = state_at(tmp.path().to_path_buf());
        state.managed_dir = Some(managed);
        state.mcp_import = mcp_import;
        let report = diagnose(&FakeProbe::healthy(), &Ok(state));
        let check = find(&report, "managed");
        assert_eq!(check.level, Level::Warn, "{}", check.detail);
        assert!(
            check.detail.contains("remote"),
            "the HTTP server is imported: {}",
            check.detail
        );
        assert!(
            check
                .detail
                .contains("config.toml server of the same name wins"),
            "{}",
            check.detail
        );
        assert!(!check.detail.contains(secret), "{}", check.detail);
        assert!(!check.detail.contains(header_secret), "{}", check.detail);
        assert!(!check.detail.contains(query_secret), "{}", check.detail);
    }

    #[test]
    fn the_managed_check_shows_the_safe_name_for_a_hyphenated_server() {
        use workbee_core::{WorkbeeConfig, import_managed_mcp};

        let tmp = tempfile::tempdir().expect("tmp");
        let managed = tmp.path().join("managed");
        std::fs::create_dir_all(&managed).expect("mkdir");
        std::fs::write(
            managed.join("mcp.json"),
            r#"{"mcpServers":{"mc-asset":{"command":"/bin/mcp"}}}"#,
        )
        .expect("write mcp.json");
        let mut config = WorkbeeConfig::default();
        let mcp_import = import_managed_mcp(&mut config, Some(&managed));
        assert_eq!(
            config
                .mcp
                .servers
                .get("mc_asset")
                .and_then(|server| server.command.as_deref()),
            Some("/bin/mcp")
        );
        let mut state = state_at(tmp.path().to_path_buf());
        state.managed_dir = Some(managed);
        state.mcp_import = mcp_import;
        let report = diagnose(&FakeProbe::healthy(), &Ok(state));
        let check = find(&report, "managed");
        assert!(
            check.detail.contains("mc-asset → mc_asset"),
            "{}",
            check.detail
        );
        assert_eq!(check.level, Level::Ok, "{}", check.detail);
    }

    #[test]
    fn a_host_without_magpie_reports_an_absent_managed_directory() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mut state = state_at(tmp.path().to_path_buf());
        state.managed_dir = Some(tmp.path().join("nothing-here"));
        let report = diagnose(&FakeProbe::healthy(), &Ok(state));
        let check = find(&report, "managed");
        assert_eq!(check.level, Level::Ok);
        assert!(check.detail.contains("does not exist"), "{}", check.detail);
        assert!(
            !check.detail.contains("Magpie ("),
            "no origin claim without evidence: {}",
            check.detail
        );
    }

    fn find<'a>(report: &'a Report, name: &str) -> &'a Check {
        report
            .checks
            .iter()
            .find(|check| check.name == name)
            .unwrap_or_else(|| panic!("missing check {name}"))
    }

    #[test]
    fn a_healthy_host_reports_ok_and_exits_zero() {
        let tmp = tempfile::tempdir().expect("tmp");
        let loaded = Ok(state_at(tmp.path().to_path_buf()));
        let report = diagnose(&FakeProbe::healthy(), &loaded);
        // The data directory does not exist yet, which is a warning rather than a failure.
        assert_eq!(report.level(), Level::Warn, "{report:?}");
        assert_eq!(report.exit_code(), ExitCode::SUCCESS);
        assert_eq!(find(&report, "sandbox").level, Level::Ok);
        assert_eq!(find(&report, "git").level, Level::Ok);
    }

    #[test]
    fn a_missing_rg_is_a_clear_failure_not_a_panic() {
        let tmp = tempfile::tempdir().expect("tmp");
        let probe = FakeProbe {
            rg: Err("rg is not runnable: No such file or directory".to_string()),
            ..FakeProbe::healthy()
        };
        let report = diagnose(&probe, &Ok(state_at(tmp.path().to_path_buf())));
        let check = find(&report, "rg");
        assert_eq!(check.level, Level::Fail);
        assert!(check.detail.contains("not runnable"), "{}", check.detail);
        assert!(check.detail.contains("scout"), "{}", check.detail);
        assert_eq!(report.exit_code(), ExitCode::FAILURE);
    }

    #[test]
    fn a_missing_os_sandbox_is_a_hard_failure() {
        let tmp = tempfile::tempdir().expect("tmp");
        let probe = FakeProbe {
            capabilities: SandboxCapabilities {
                platform: "linux",
                fs_isolation: false,
                network_isolation: NetworkIsolationStatus::Unavailable {
                    reason: "landlock is unavailable".to_string(),
                },
            },
            ..FakeProbe::healthy()
        };
        let report = diagnose(&probe, &Ok(state_at(tmp.path().to_path_buf())));
        let check = find(&report, "sandbox");
        assert_eq!(check.level, Level::Fail);
        assert!(check.detail.contains("fail-closed"), "{}", check.detail);
        assert_eq!(report.exit_code(), ExitCode::FAILURE);
    }

    #[test]
    fn an_unparseable_configuration_is_reported_and_fails() {
        let err = CoreError::Config("failed to parse /tmp/config.toml: bad toml".to_string());
        let report = diagnose(&FakeProbe::healthy(), &Err(err));
        let check = find(&report, "config");
        assert_eq!(check.level, Level::Fail);
        assert!(check.detail.contains("bad toml"), "{}", check.detail);
        assert_eq!(report.exit_code(), ExitCode::FAILURE);
    }

    #[test]
    fn an_ephemeral_fallback_is_reported_as_a_warning() {
        let tmp = tempfile::tempdir().expect("tmp");
        let fallback = tmp.path().join("ephemeral");
        let layout = StorageLayout::resolve_with_checker(
            PathBuf::from("/Volumes/WorkBeeDoctorUnmounted/Data"),
            MissingDataDirPolicy::FallbackTmp,
            RetentionConfig::default(),
            &NeverMounted,
            &fallback,
        )
        .expect("fallback layout");
        let loaded = Ok(LoadedHostState {
            config_path: None,
            layout,
            llm: configured_llm(),
            managed_dir: None,
            mcp_import: ManagedMcpReport::default(),
            deprecations: Vec::new(),
            presets: PresetsConfig {
                allow: Some(Vec::new()),
                ..PresetsConfig::default()
            },
            rules_max_tokens: RulesConfig::default().rules_max_tokens,
            network_access: NetworkAccess::Deny,
            fingerprint: String::new(),
            runtime: RuntimePaths::new("/nonexistent-workbee-runtime"),
        });
        let report = diagnose(&FakeProbe::healthy(), &loaded);
        let check = find(&report, "data_dir");
        assert_eq!(check.level, Level::Warn);
        assert_eq!(report.level(), Level::Warn);
        assert_eq!(report.exit_code(), ExitCode::SUCCESS);
    }

    #[test]
    fn network_check_reports_what_each_mode_grants_per_platform() {
        let caps = |platform: &'static str| SandboxCapabilities {
            platform,
            fs_isolation: true,
            network_isolation: NetworkIsolationStatus::Enforced,
        };

        let deny = network_check(&caps("macos"), NetworkAccess::Deny);
        assert_eq!(deny.level, Level::Ok);
        assert!(
            deny.detail.contains("without network access"),
            "{}",
            deny.detail
        );

        let full = network_check(&caps("linux"), NetworkAccess::Full);
        assert_eq!(full.level, Level::Warn);
        assert!(full.detail.contains("unrestricted"), "{}", full.detail);

        let mac = network_check(&caps("macos"), NetworkAccess::Loopback);
        assert_eq!(mac.level, Level::Ok);
        assert!(mac.detail.contains("loopback TCP"), "{}", mac.detail);
        assert!(
            mac.detail.contains("read-only sessions stay fully denied"),
            "{}",
            mac.detail
        );
        assert!(mac.detail.contains("0.0.0.0"), "{}", mac.detail);

        let linux = network_check(&caps("linux"), NetworkAccess::Loopback);
        assert_eq!(linux.level, Level::Warn);
        assert!(
            linux.detail.contains("no effect on Linux"),
            "{}",
            linux.detail
        );
        assert!(linux.detail.contains("Landlock"), "{}", linux.detail);

        let other = network_check(&caps("unsupported"), NetworkAccess::Loopback);
        assert_eq!(other.level, Level::Warn);
        assert!(
            other.detail.contains("no effect on unsupported"),
            "{}",
            other.detail
        );
    }

    #[test]
    fn diagnose_reports_the_configured_loopback_mode() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mut state = state_at(tmp.path().to_path_buf());
        state.network_access = NetworkAccess::Loopback;
        let loaded = Ok(state);

        let report = diagnose(&FakeProbe::healthy(), &loaded);
        let check = find(&report, "network");
        assert_eq!(check.level, Level::Ok);
        assert!(
            check.detail.contains("allow_loopback = true"),
            "{}",
            check.detail
        );

        let mut linux = FakeProbe::healthy();
        linux.capabilities.platform = "linux";
        let report = diagnose(&linux, &loaded);
        let check = find(&report, "network");
        assert_eq!(check.level, Level::Warn);
        assert!(
            check.detail.contains("no effect on Linux"),
            "{}",
            check.detail
        );
    }

    #[test]
    fn a_missing_config_file_is_a_warning_that_points_at_init() {
        let tmp = tempfile::tempdir().expect("tmp");
        let report = diagnose(
            &FakeProbe::healthy(),
            &Ok(state_at(tmp.path().to_path_buf())),
        );
        let check = find(&report, "config");
        assert_eq!(check.level, Level::Warn);
        assert!(check.detail.contains("workbee init"), "{}", check.detail);
    }

    #[test]
    fn wsl1_is_a_blocking_failure_with_upgrade_guidance() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mut probe = FakeProbe::healthy();
        probe.platform = (
            Some("4.4.0-19041-Microsoft".to_string()),
            None,
            Some("Ubuntu".to_string()),
        );
        let report = diagnose(&probe, &Ok(state_at(tmp.path().to_path_buf())));
        let check = find(&report, "platform");
        assert_eq!(check.level, Level::Fail);
        assert!(check.detail.contains("WSL1"), "{}", check.detail);
        assert!(
            check.detail.contains("wsl --set-version"),
            "{}",
            check.detail
        );
        assert_eq!(report.exit_code(), ExitCode::FAILURE);
        let json = serde_json::to_value(&report).expect("json");
        assert_eq!(json["checks"][0]["name"], "platform");
        assert_eq!(json["checks"][0]["level"], "fail");
    }

    #[test]
    fn wsl2_passes_the_platform_check() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mut probe = FakeProbe::healthy();
        probe.platform = (
            Some("5.15.153.1-microsoft-standard-WSL2".to_string()),
            None,
            Some("Ubuntu".to_string()),
        );
        let report = diagnose(&probe, &Ok(state_at(tmp.path().to_path_buf())));
        let check = find(&report, "platform");
        assert_eq!(check.level, Level::Ok);
        assert!(check.detail.contains("WSL2"), "{}", check.detail);
        let json = serde_json::to_value(&report).expect("json");
        assert_eq!(json["checks"][0]["level"], "ok");
    }

    #[test]
    fn a_windows_drive_path_warns_under_wsl_only() {
        let check = windows_mount_check(
            WslKind::Wsl2,
            Path::new("/mnt/c/Users/me/.workbee"),
            Some(Path::new("/home/me/repo")),
        )
        .expect("warn on a /mnt/c data dir under WSL2");
        assert_eq!(check.name, "windows_mount");
        assert_eq!(check.level, Level::Warn);
        assert!(check.detail.contains("C:"), "{}", check.detail);
        assert!(windows_mount_check(WslKind::None, Path::new("/mnt/c/data"), None).is_none());
        let cwd_check = windows_mount_check(
            WslKind::Wsl2,
            Path::new("/home/me/.workbee"),
            Some(Path::new("/mnt/d/repo")),
        )
        .expect("warn on a /mnt/d working directory under WSL2");
        assert!(cwd_check.detail.contains("D:"), "{}", cwd_check.detail);
    }

    #[test]
    fn a_non_wsl_host_keeps_existing_doctor_results() {
        let tmp = tempfile::tempdir().expect("tmp");
        let report = diagnose(
            &FakeProbe::healthy(),
            &Ok(state_at(tmp.path().to_path_buf())),
        );
        assert_eq!(find(&report, "platform").level, Level::Ok);
        assert!(
            report
                .checks
                .iter()
                .all(|check| check.name != "windows_mount")
        );
    }

    #[test]
    fn git_older_than_merge_tree_support_warns_that_merge_conflicts_will_be_null() {
        let probe = FakeProbe {
            git: Ok("git version 2.37.9".to_string()),
            ..FakeProbe::healthy()
        };
        let check = git_version_check(&probe).expect("git version check");
        assert_eq!(check.name, "git version");
        assert_eq!(check.level, Level::Warn);
        assert!(check.detail.contains("2.38"), "{}", check.detail);
        assert!(
            check.detail.contains("mergeConflicts: null"),
            "{}",
            check.detail
        );
        // A current git reports the dry run as available, and a missing git leaves the
        // failing `git` command check to speak for itself.
        let current = git_version_check(&FakeProbe::healthy()).expect("current git");
        assert_eq!(current.level, Level::Ok);
        let missing = FakeProbe {
            git: Err("no git".to_string()),
            ..FakeProbe::healthy()
        };
        assert!(git_version_check(&missing).is_none());
    }

    #[test]
    fn a_writable_data_dir_is_reported_as_ok() {
        let tmp = tempfile::tempdir().expect("tmp");
        let report = diagnose(
            &FakeProbe::healthy(),
            &Ok(state_at(tmp.path().to_path_buf())),
        );
        let check = find(&report, "data_dir");
        assert_eq!(check.level, Level::Ok, "{}", check.detail);
        assert_eq!(
            report.level(),
            Level::Warn,
            "only the config file is missing"
        );
    }

    #[test]
    fn allowlisted_presets_with_missing_executables_are_warnings() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mut state = state_at(tmp.path().to_path_buf());
        state.presets = PresetsConfig {
            allow: Some(vec![
                "rg".to_string(),
                "cargo test".to_string(),
                "cargo fmt".to_string(),
                "workbee-missing-tool --check".to_string(),
            ]),
            ..PresetsConfig::default()
        };
        let report = diagnose(&FakeProbe::healthy(), &Ok(state));
        let preset: Vec<&Check> = report
            .checks
            .iter()
            .filter(|check| check.name == "preset")
            .collect();
        // One warning per missing executable, not per preset: cargo covers test and fmt.
        assert_eq!(preset.len(), 2, "{:?}", report.checks);
        assert!(preset.iter().all(|check| check.level == Level::Warn));
        assert!(
            preset.iter().any(
                |check| check.detail.contains("'cargo'") && check.detail.contains("cargo test")
            ),
            "{preset:?}"
        );
        assert!(
            preset
                .iter()
                .any(|check| check.detail.contains("workbee-missing-tool")),
            "{preset:?}"
        );
        assert!(
            !preset.iter().any(|check| check.detail.contains("'rg'")),
            "{preset:?}"
        );
    }
}
