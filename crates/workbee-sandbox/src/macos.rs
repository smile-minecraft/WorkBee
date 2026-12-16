//! macOS Seatbelt (`/usr/bin/sandbox-exec`) + `taskpolicy -b` sandbox backend.

use std::collections::BTreeMap;
use std::path::Path;

use tokio::process::Command;
use workbee_core::NetworkAccess;

use crate::error::SandboxError;
use crate::{
    NetworkIsolationStatus, SEATBELT_READONLY_PROFILE, SEATBELT_WORKSPACE_PROFILE,
    SandboxCapabilities,
};

/// Absolute path to macOS `sandbox-exec`.
pub const SANDBOX_EXEC_PATH: &str = "/usr/bin/sandbox-exec";

/// Absolute path to macOS `taskpolicy` (used with `-b` to pin work to efficiency cores).
pub const TASKPOLICY_PATH: &str = "/usr/sbin/taskpolicy";

/// Seatbelt rules injected after `(deny network*)` for loopback-only mode (`Editor` and
/// `Verifier` profiles only): loopback TCP bind/connect plus Unix-domain sockets strictly
/// under the per-session `TMPDIR` parameter. External addresses and sockets outside `TMPDIR`
/// stay denied by the preceding `(deny network*)`. Note Seatbelt's `localhost:*` filter is
/// loose: binding `0.0.0.0` also succeeds in this mode.
pub const LOOPBACK_NETWORK_RULES: &str = "(allow network-bind network-inbound (local ip \"localhost:*\"))\n(allow network-outbound (remote ip \"localhost:*\"))\n(allow network-bind network-outbound (local unix-socket (subpath (param \"TMPDIR\"))) (remote unix-socket (subpath (param \"TMPDIR\"))))";

/// Read-only empty system directory used as `TMPDIR` parameter for a read-only worker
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
    pub read_only: bool,
    pub canonical_workspace: &'a Path,
    pub canonical_tmp: Option<&'a Path>,
    pub canonical_build_cache: Option<&'a Path>,
    pub program: &'a str,
    pub args: &'a [String],
    pub env: &'a BTreeMap<String, String>,
    pub network_access: NetworkAccess,
}

/// Builds a macOS sandboxed [`Command`] wrapped in `taskpolicy -b` and `sandbox-exec -p`.
pub fn build_sandboxed_command(
    spec: MacosCommandSpec<'_>,
) -> Result<(Command, NetworkIsolationStatus), SandboxError> {
    let MacosCommandSpec {
        read_only,
        canonical_workspace,
        canonical_tmp,
        canonical_build_cache,
        program,
        args,
        env,
        network_access,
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

    // Read-only keeps the repository unwritable and only ever lends the session temp directory;
    // read-write additionally lends the workspace and, when configured, the build cache.
    let (seatbelt_profile, tmp_param, build_cache_param) = if read_only {
        let tmp_param = match canonical_tmp {
            Some(tmp) => validate_seatbelt_param("session_tmp_dir", tmp)?,
            None => SCOUT_UNWRITABLE_TMPDIR.to_string(),
        };
        (SEATBELT_READONLY_PROFILE, tmp_param, None)
    } else {
        let tmp = canonical_tmp.ok_or_else(|| SandboxError::InvalidSandboxPath {
            label: "session_tmp_dir",
            path: canonical_workspace.to_path_buf(),
            reason: "a read-write sandbox requires a canonicalized session_tmp_dir".to_string(),
        })?;
        let tmp_param = validate_seatbelt_param("session_tmp_dir", tmp)?;
        let cache_param = match canonical_build_cache {
            Some(cache) => validate_seatbelt_param("build_cache_dir", cache)?,
            None => tmp_param.clone(),
        };
        (SEATBELT_WORKSPACE_PROFILE, tmp_param, Some(cache_param))
    };

    let rendered_profile = render_seatbelt_profile(seatbelt_profile, read_only, network_access);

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

    let net_status = network_status_for(read_only, network_access);
    Ok((cmd, net_status))
}

/// Renders the effective Seatbelt profile text for `read_only` under `network_access`.
///
/// - Full: replaces (deny network*) with (allow network*) (unchanged legacy behavior).
/// - Loopback on a read-write worker: keeps (deny network*) and injects LOOPBACK_NETWORK_RULES
///   right after it.
/// - Deny, and Loopback on a read-only worker (always fully denied): template unchanged.
pub fn render_seatbelt_profile(
    template: &str,
    read_only: bool,
    network_access: NetworkAccess,
) -> String {
    match network_access {
        NetworkAccess::Full => template.replace("(deny network*)", "(allow network*)"),
        NetworkAccess::Loopback if !read_only => template.replacen(
            "(deny network*)",
            &format!("(deny network*)\n{LOOPBACK_NETWORK_RULES}"),
            1,
        ),
        NetworkAccess::Deny | NetworkAccess::Loopback => template.to_string(),
    }
}

/// Effective NetworkIsolationStatus for a run under `network_access`.
/// A read-only worker stays fully enforced even in loopback mode.
pub fn network_status_for(
    read_only: bool,
    network_access: NetworkAccess,
) -> NetworkIsolationStatus {
    match network_access {
        NetworkAccess::Full => NetworkIsolationStatus::Unavailable {
            reason: "network access explicitly enabled by [permissions].allow_network".to_string(),
        },
        NetworkAccess::Loopback if !read_only => NetworkIsolationStatus::LoopbackOnly,
        NetworkAccess::Deny | NetworkAccess::Loopback => NetworkIsolationStatus::Enforced,
    }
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

    #[test]
    fn deny_rendering_matches_templates_byte_for_byte() {
        for read_only in [true, false] {
            for template in [SEATBELT_READONLY_PROFILE, SEATBELT_WORKSPACE_PROFILE] {
                assert_eq!(
                    render_seatbelt_profile(template, read_only, NetworkAccess::Deny),
                    template
                );
            }
        }
    }

    #[test]
    fn loopback_injects_rules_for_editor_and_verifier_but_never_scout() {
        // Each mode is rendered from the template `build_sandboxed_command` uses for it.
        for template in [SEATBELT_READONLY_PROFILE, SEATBELT_WORKSPACE_PROFILE] {
            let rendered = render_seatbelt_profile(template, false, NetworkAccess::Loopback);
            assert!(
                rendered.contains(LOOPBACK_NETWORK_RULES),
                "a read-write worker must inject loopback rules"
            );
            assert!(rendered.contains("(deny network*)"));
            assert!(!rendered.contains("(allow network*)"));
            assert_eq!(
                network_status_for(false, NetworkAccess::Loopback),
                NetworkIsolationStatus::LoopbackOnly
            );
        }
        let read_only =
            render_seatbelt_profile(SEATBELT_READONLY_PROFILE, true, NetworkAccess::Loopback);
        assert_eq!(read_only, SEATBELT_READONLY_PROFILE);
        assert_eq!(
            network_status_for(true, NetworkAccess::Loopback),
            NetworkIsolationStatus::Enforced
        );
    }

    #[test]
    fn full_rendering_replaces_deny_with_allow() {
        let rendered =
            render_seatbelt_profile(SEATBELT_WORKSPACE_PROFILE, false, NetworkAccess::Full);
        assert!(rendered.contains("(allow network*)"));
        assert!(!rendered.contains("(deny network*)"));
        assert!(matches!(
            network_status_for(false, NetworkAccess::Full),
            NetworkIsolationStatus::Unavailable { .. }
        ));
    }
}
