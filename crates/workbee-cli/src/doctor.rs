//! `workbee doctor`: verified host diagnostics for the sandbox backend, tools, config, and storage.
//!
//! Every check runs against the real host, so a report says what this machine can actually do
//! rather than what the configuration wishes for. Missing prerequisites are diagnosed with their
//! consequence and a non-zero exit code instead of a panic, and an unavailable OS sandbox is a
//! hard failure: WorkBee is fail-closed by design.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use workbee_core::{CoreError, StorageLayout};
use workbee_sandbox::{NetworkIsolationStatus, SandboxCapabilities, probe_platform_capabilities};

use crate::context::RuntimeContext;

/// Severity of one diagnostic check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// Short name of the checked subsystem.
    pub name: &'static str,
    /// Outcome of the check.
    pub level: Level,
    /// Human-readable finding, including the consequence of a failure.
    pub detail: String,
}

/// Complete diagnostic report.
#[derive(Debug, Clone, PartialEq, Eq)]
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
}

/// Real probe that inspects the host it runs on.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemProbe;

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
}

impl From<RuntimeContext> for LoadedHostState {
    fn from(context: RuntimeContext) -> Self {
        Self {
            config_path: context.config_path().map(Path::to_path_buf),
            layout: context.layout().clone(),
        }
    }
}

/// Runs `workbee doctor` against the real host.
pub fn run() -> ExitCode {
    let loaded: LoadedHost = RuntimeContext::load(None).map(LoadedHostState::from);
    let report = diagnose(&SystemProbe, &loaded);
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
    let mut checks = vec![
        sandbox_check(probe.sandbox_capabilities()),
        command_check(probe, "git", REQUIRED_GIT),
        command_check(probe, "rg", REQUIRED_RG),
        executable_check(probe),
    ];

    match loaded {
        Ok(state) => {
            checks.push(config_check(state.config_path.as_deref()));
            checks.push(storage_check(&state.layout));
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

const REQUIRED_GIT: &str = "worktrees and repository inspection need it";
const REQUIRED_RG: &str = "the scout preset allowlist is `rg`, `git status`, `git diff`, `git log`";

fn sandbox_check(capabilities: SandboxCapabilities) -> Check {
    let network = match &capabilities.network_isolation {
        NetworkIsolationStatus::Enforced => "OS network isolation is enforced".to_string(),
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
    use super::*;
    use workbee_core::{MissingDataDirPolicy, RetentionConfig};

    #[derive(Debug)]
    struct FakeProbe {
        capabilities: SandboxCapabilities,
        git: Result<String, String>,
        rg: Result<String, String>,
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
        }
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
        });
        let report = diagnose(&FakeProbe::healthy(), &loaded);
        let check = find(&report, "data_dir");
        assert_eq!(check.level, Level::Warn);
        assert_eq!(report.level(), Level::Warn);
        assert_eq!(report.exit_code(), ExitCode::SUCCESS);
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
}
