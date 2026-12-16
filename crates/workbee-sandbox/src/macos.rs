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

/// Seatbelt `-D` parameters resolved for one sandboxed run.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SeatbeltParams {
    workspace: String,
    tmp: String,
    build_cache: Option<String>,
}

impl SeatbeltParams {
    /// Directory a sandboxed toolchain may write its caches into, or `None` when the run lends no
    /// writable cache root (a read-only worker never lends one).
    fn writable_cache_root(&self) -> Option<&str> {
        self.build_cache.as_deref()
    }
}

/// Resolves the Seatbelt `-D` parameters for one run, fail-closed by construction.
///
/// A read-only worker only ever lends `session_tmp_dir` (or the unwritable `/var/empty` when it
/// has none) and never the build cache. A read-write worker must have a session temp directory and
/// lends the build cache only when the broker configured one; the profile's `BUILD_CACHE_DIR`
/// then falls back to `TMPDIR`, so no path outside `WORKSPACE`/`TMPDIR`/`BUILD_CACHE_DIR`
/// becomes writable in either mode.
fn resolve_seatbelt_params(
    read_only: bool,
    canonical_workspace: &Path,
    canonical_tmp: Option<&Path>,
    canonical_build_cache: Option<&Path>,
) -> Result<SeatbeltParams, SandboxError> {
    let workspace = validate_seatbelt_param("workspace_root", canonical_workspace)?;
    if read_only {
        let tmp = match canonical_tmp {
            Some(tmp) => validate_seatbelt_param("session_tmp_dir", tmp)?,
            None => SCOUT_UNWRITABLE_TMPDIR.to_string(),
        };
        return Ok(SeatbeltParams {
            workspace,
            tmp,
            build_cache: None,
        });
    }
    let tmp = canonical_tmp.ok_or_else(|| SandboxError::InvalidSandboxPath {
        label: "session_tmp_dir",
        path: canonical_workspace.to_path_buf(),
        reason: "a read-write sandbox requires a canonicalized session_tmp_dir".to_string(),
    })?;
    let tmp = validate_seatbelt_param("session_tmp_dir", tmp)?;
    let build_cache = match canonical_build_cache {
        Some(cache) => validate_seatbelt_param("build_cache_dir", cache)?,
        None => tmp.clone(),
    };
    Ok(SeatbeltParams {
        workspace,
        tmp,
        build_cache: Some(build_cache),
    })
}

/// Returns the child environment with toolchain caches redirected into `writable_cache_root`.
///
/// The root is always a directory the rendered Seatbelt profile already allows writing to
/// (`BUILD_CACHE_DIR`, which itself defaults to `TMPDIR`), so this widens no write access; it only
/// stops SwiftPM, Clang, and XDG cache consumers from defaulting to the denied
/// `~/Library/Caches`. Caller-provided values are never overridden, and a run without a writable
/// cache root (`None`) is left untouched.
fn child_env_with_writable_caches(
    env: &BTreeMap<String, String>,
    writable_cache_root: Option<&str>,
) -> BTreeMap<String, String> {
    let mut child_env = env.clone();
    if let Some(root) = writable_cache_root {
        crate::env::apply_writable_cache_defaults(&mut child_env, Path::new(root));
    }
    child_env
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

    let params = resolve_seatbelt_params(
        read_only,
        canonical_workspace,
        canonical_tmp,
        canonical_build_cache,
    )?;
    let seatbelt_profile = if read_only {
        SEATBELT_READONLY_PROFILE
    } else {
        SEATBELT_WORKSPACE_PROFILE
    };
    let rendered_profile = render_seatbelt_profile(seatbelt_profile, read_only, network_access);
    // Toolchain caches (`~/Library/Caches` by default) are redirected into the writable cache root
    // before the child environment is applied, so `swift test` and `cargo test` never aim a cache
    // write at a path the profile denies.
    let child_env = child_env_with_writable_caches(env, params.writable_cache_root());

    let mut cmd = Command::new(TASKPOLICY_PATH);
    cmd.arg("-b")
        .arg(SANDBOX_EXEC_PATH)
        .arg("-p")
        .arg(&rendered_profile)
        .arg("-D")
        .arg(format!("WORKSPACE={}", params.workspace))
        .arg("-D")
        .arg(format!("TMPDIR={}", params.tmp));
    if let Some(cache_param) = params.build_cache.as_deref() {
        cmd.arg("-D").arg(format!("BUILD_CACHE_DIR={cache_param}"));
    }
    cmd.arg(program).args(args).current_dir(canonical_workspace);

    // `env` is the sanitized child environment from `env::build_child_env`; never inherit the
    // host environment (it may carry credentials or code-injection variables).
    cmd.env_clear();
    cmd.envs(&child_env);
    cmd.env("TMPDIR", &params.tmp);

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

    fn write_subpath_params(profile: &str) -> Vec<&str> {
        profile
            .lines()
            .filter_map(|line| line.trim().strip_prefix("(subpath (param \""))
            .filter_map(|rest| rest.split('"').next())
            .collect()
    }

    #[test]
    fn workspace_profile_grants_writes_only_to_workspace_tmp_and_build_cache() {
        assert_eq!(
            write_subpath_params(SEATBELT_WORKSPACE_PROFILE),
            ["WORKSPACE", "TMPDIR", "BUILD_CACHE_DIR"],
            "a read-write editor must be able to write build artifacts into the workspace, its \
             session temp dir, and the shared build cache — and nowhere else"
        );
        assert!(SEATBELT_WORKSPACE_PROFILE.contains("(deny default)"));
        assert!(SEATBELT_WORKSPACE_PROFILE.contains("(deny network*)"));
        assert!(
            !SEATBELT_WORKSPACE_PROFILE.contains("(allow file-write* (subpath \"/\"))"),
            "the profile must never grant a filesystem-wide write"
        );
    }

    #[test]
    fn read_only_profile_never_grants_the_workspace_or_build_cache() {
        assert_eq!(
            write_subpath_params(SEATBELT_READONLY_PROFILE),
            ["TMPDIR"],
            "scout/verifier keep the repository and the build cache read-only"
        );
        assert!(SEATBELT_READONLY_PROFILE.contains("(deny default)"));
        assert!(SEATBELT_READONLY_PROFILE.contains("(deny network*)"));
    }

    #[test]
    fn seatbelt_params_lend_only_the_workspace_tmp_and_configured_build_cache() {
        let ws = Path::new("/tmp/workbee/ws");
        let tmp = Path::new("/tmp/workbee/tmp");
        let cache = Path::new("/tmp/workbee/cache");

        let editor =
            resolve_seatbelt_params(false, ws, Some(tmp), Some(cache)).expect("editor params");
        assert_eq!(editor.workspace, "/tmp/workbee/ws");
        assert_eq!(editor.tmp, "/tmp/workbee/tmp");
        assert_eq!(editor.build_cache.as_deref(), Some("/tmp/workbee/cache"));
        assert_eq!(editor.writable_cache_root(), Some("/tmp/workbee/cache"));

        // Without a configured build cache BUILD_CACHE_DIR falls back to TMPDIR, so no fourth
        // writable root is ever introduced.
        let without_cache =
            resolve_seatbelt_params(false, ws, Some(tmp), None).expect("editor params");
        assert_eq!(
            without_cache.build_cache.as_deref(),
            Some("/tmp/workbee/tmp")
        );
        assert_eq!(
            without_cache.writable_cache_root(),
            Some("/tmp/workbee/tmp")
        );

        // A read-only worker never lends the build cache, and without a session temp dir it stays
        // scoped to the unwritable /var/empty.
        let scout = resolve_seatbelt_params(true, ws, None, Some(cache)).expect("scout params");
        assert_eq!(scout.tmp, SCOUT_UNWRITABLE_TMPDIR);
        assert_eq!(scout.build_cache, None);
        assert_eq!(scout.writable_cache_root(), None);

        // A read-write worker cannot run without a session temp directory.
        assert!(resolve_seatbelt_params(false, ws, None, Some(cache)).is_err());
    }

    #[test]
    fn toolchain_cache_defaults_are_confined_to_the_writable_cache_root() {
        let caller = BTreeMap::from([(
            "CLANG_MODULE_CACHE_PATH".to_string(),
            "/tmp/workbee/scratch/clang-module-cache".to_string(),
        )]);
        let env = child_env_with_writable_caches(&caller, Some("/tmp/workbee/cache"));
        assert_eq!(
            env.get("CLANG_MODULE_CACHE_PATH").map(String::as_str),
            Some("/tmp/workbee/scratch/clang-module-cache"),
            "a caller-provided cache location is never overridden"
        );
        assert_eq!(
            env.get("SWIFTPM_MODULECACHE_OVERRIDE").map(String::as_str),
            Some("/tmp/workbee/cache/swiftpm-module-cache")
        );
        assert_eq!(
            env.get("XDG_CACHE_HOME").map(String::as_str),
            Some("/tmp/workbee/cache/xdg-cache")
        );
        assert!(
            !env.contains_key("CARGO_HOME"),
            "cargo's registry location is never redirected away from the host cache"
        );

        // A read-only run lends no writable cache root, so no cache variable is invented.
        assert!(child_env_with_writable_caches(&BTreeMap::new(), None).is_empty());
    }

    /// macOS-only: builds (but never spawns) the real `taskpolicy` + `sandbox-exec` command so
    /// the Seatbelt parameters and the child environment can be inspected.
    #[cfg(target_os = "macos")]
    #[test]
    fn read_write_worker_redirects_toolchain_caches_into_the_writable_cache_root() {
        let root = tempfile::tempdir().expect("tmp");
        let ws = root.path().join("workspace");
        let tmp = root.path().join("tmp");
        let cache = root.path().join("build-cache");
        for dir in [&ws, &tmp, &cache] {
            std::fs::create_dir_all(dir).expect("mkdir");
        }
        let ws = ws.canonicalize().expect("canon ws");
        let tmp = tmp.canonicalize().expect("canon tmp");
        let cache = cache.canonicalize().expect("canon cache");

        let (cmd, _) = build_sandboxed_command(MacosCommandSpec {
            read_only: false,
            canonical_workspace: &ws,
            canonical_tmp: Some(&tmp),
            canonical_build_cache: Some(&cache),
            program: "/usr/bin/env",
            args: &[],
            env: &BTreeMap::new(),
            network_access: NetworkAccess::Deny,
        })
        .expect("build sandboxed command");

        let child_env: BTreeMap<String, String> = cmd
            .as_std()
            .get_envs()
            .filter_map(|(key, value)| {
                Some((
                    key.to_string_lossy().into_owned(),
                    value?.to_string_lossy().into_owned(),
                ))
            })
            .collect();
        for (key, subdir) in [
            ("CLANG_MODULE_CACHE_PATH", "clang-module-cache"),
            ("SWIFTPM_MODULECACHE_OVERRIDE", "swiftpm-module-cache"),
            ("XDG_CACHE_HOME", "xdg-cache"),
        ] {
            let expected = cache.join(subdir);
            assert_eq!(
                child_env.get(key).map(String::as_str),
                Some(expected.to_string_lossy().as_ref()),
                "{key} must point into the writable build cache"
            );
        }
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
