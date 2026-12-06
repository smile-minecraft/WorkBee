//! macOS Seatbelt (`/usr/bin/sandbox-exec`) + `taskpolicy -b` sandbox backend.

use std::collections::BTreeMap;
use std::path::Path;

use tokio::process::Command;
use workbee_core::PolicyProfile;

use crate::error::SandboxError;
use crate::{
    NetworkIsolationStatus, SEATBELT_READONLY_PROFILE, SEATBELT_WORKSPACE_PROFILE,
    SandboxCapabilities,
};

/// Absolute path to macOS `sandbox-exec`.
pub const SANDBOX_EXEC_PATH: &str = "/usr/bin/sandbox-exec";

/// Absolute path to macOS `taskpolicy` (used with `-b` to pin work to efficiency cores).
pub const TASKPOLICY_PATH: &str = "/usr/sbin/taskpolicy";

/// Read-only empty system directory used as `TMPDIR` parameter under `PolicyProfile::Scout`
/// so that `seatbelt-readonly.sb` permits zero writable paths in scout mode.
const SCOUT_UNWRITABLE_TMPDIR: &str = "/var/empty";

/// Validates a canonicalized directory path for safe injection via `sandbox-exec -D KEY=VAL`.
///
/// Rejects non-absolute paths, invalid UTF-8, and any NUL, newline, carriage return, or double
/// quote characters that could break or inject Seatbelt S-expression parameters.
pub fn validate_seatbelt_param(label: &'static str, path: &Path) -> Result<String, SandboxError> {
    if !path.is_absolute() {
        return Err(SandboxError::InvalidSandboxPath {
            label,
            path: path.to_path_buf(),
            reason: "path must be canonicalized and absolute".to_string(),
        });
    }

    let raw = path
        .to_str()
        .ok_or_else(|| SandboxError::InvalidSandboxPath {
            label,
            path: path.to_path_buf(),
            reason: "path must be valid UTF-8 for Seatbelt parameter injection".to_string(),
        })?;

    if raw.is_empty() || raw.chars().any(|c| matches!(c, '\0' | '\n' | '\r' | '"')) {
        return Err(SandboxError::InvalidSandboxPath {
            label,
            path: path.to_path_buf(),
            reason:
                "path contains forbidden Seatbelt parameter characters (NUL, newline, or quote)"
                    .to_string(),
        });
    }

    Ok(raw.to_string())
}

/// Probes macOS sandbox capabilities.
pub fn probe_capabilities() -> SandboxCapabilities {
    let available = Path::new(SANDBOX_EXEC_PATH).exists() && Path::new(TASKPOLICY_PATH).exists();
    let network_isolation = if available {
        NetworkIsolationStatus::Enforced
    } else {
        NetworkIsolationStatus::Unavailable {
            reason: format!(
                "missing required macOS sandbox binaries ({SANDBOX_EXEC_PATH} or {TASKPOLICY_PATH})"
            ),
        }
    };
    SandboxCapabilities {
        platform: "macos",
        fs_isolation: available,
        network_isolation,
    }
}

/// Parameters for building a macOS sandboxed [`Command`].
#[derive(Debug)]
pub struct MacosCommandSpec<'a> {
    pub profile: PolicyProfile,
    pub canonical_workspace: &'a Path,
    pub canonical_tmp: Option<&'a Path>,
    pub canonical_build_cache: Option<&'a Path>,
    pub program: &'a str,
    pub args: &'a [String],
    pub env: &'a BTreeMap<String, String>,
    pub allow_network: bool,
}

/// Builds a macOS sandboxed [`Command`] wrapped in `taskpolicy -b` and `sandbox-exec -p`.
pub fn build_sandboxed_command(
    spec: MacosCommandSpec<'_>,
) -> Result<(Command, NetworkIsolationStatus), SandboxError> {
    let MacosCommandSpec {
        profile,
        canonical_workspace,
        canonical_tmp,
        canonical_build_cache,
        program,
        args,
        env,
        allow_network,
    } = spec;
    if !Path::new(SANDBOX_EXEC_PATH).exists() {
        return Err(SandboxError::PlatformSandbox(format!(
            "{SANDBOX_EXEC_PATH} not found"
        )));
    }
    if !Path::new(TASKPOLICY_PATH).exists() {
        return Err(SandboxError::PlatformSandbox(format!(
            "{TASKPOLICY_PATH} not found"
        )));
    }

    let workspace_param = validate_seatbelt_param("workspace_root", canonical_workspace)?;

    let (seatbelt_profile, tmp_param, build_cache_param) = match profile {
        PolicyProfile::Scout => (
            SEATBELT_READONLY_PROFILE,
            SCOUT_UNWRITABLE_TMPDIR.to_string(),
            None,
        ),
        PolicyProfile::Verifier => {
            let tmp = canonical_tmp.ok_or_else(|| SandboxError::InvalidSandboxPath {
                label: "session_tmp_dir",
                path: canonical_workspace.to_path_buf(),
                reason: "verifier profile requires a canonicalized session_tmp_dir".to_string(),
            })?;
            (
                SEATBELT_READONLY_PROFILE,
                validate_seatbelt_param("session_tmp_dir", tmp)?,
                None,
            )
        }
        PolicyProfile::Editor => {
            let tmp = canonical_tmp.ok_or_else(|| SandboxError::InvalidSandboxPath {
                label: "session_tmp_dir",
                path: canonical_workspace.to_path_buf(),
                reason: "editor profile requires a canonicalized session_tmp_dir".to_string(),
            })?;
            let tmp_param = validate_seatbelt_param("session_tmp_dir", tmp)?;
            let cache_param = match canonical_build_cache {
                Some(cache) => validate_seatbelt_param("build_cache_dir", cache)?,
                None => tmp_param.clone(),
            };
            (SEATBELT_WORKSPACE_PROFILE, tmp_param, Some(cache_param))
        }
    };

    let rendered_profile = if allow_network {
        seatbelt_profile.replace("(deny network*)", "(allow network*)")
    } else {
        seatbelt_profile.to_string()
    };

    let mut cmd = Command::new(TASKPOLICY_PATH);
    cmd.arg("-b")
        .arg(SANDBOX_EXEC_PATH)
        .arg("-p")
        .arg(&rendered_profile)
        .arg("-D")
        .arg(format!("WORKSPACE={workspace_param}"))
        .arg("-D")
        .arg(format!("TMPDIR={tmp_param}"));
    if let Some(cache_param) = build_cache_param {
        cmd.arg("-D").arg(format!("BUILD_CACHE_DIR={cache_param}"));
    }
    cmd.arg(program).args(args).current_dir(canonical_workspace);

    // `env` is the sanitized child environment from `env::build_child_env`; never inherit the
    // host environment (it may carry credentials or code-injection variables).
    cmd.env_clear();
    cmd.envs(env);
    cmd.env("TMPDIR", &tmp_param);

    let net_status = if allow_network {
        NetworkIsolationStatus::Unavailable {
            reason: "network access explicitly enabled by [permissions].allow_network".to_string(),
        }
    } else {
        NetworkIsolationStatus::Enforced
    };
    Ok((cmd, net_status))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn seatbelt_param_rejects_injection_characters() {
        assert!(validate_seatbelt_param("workspace", Path::new("relative/path")).is_err());
        assert!(validate_seatbelt_param("workspace", Path::new("/tmp/bad\"quote")).is_err());
        assert!(validate_seatbelt_param("workspace", Path::new("/tmp/bad\nline")).is_err());
        assert!(validate_seatbelt_param("workspace", Path::new("/tmp/bad\rline")).is_err());
        assert!(validate_seatbelt_param("workspace", &PathBuf::from("/tmp/good_dir-1")).is_ok());
    }
}
