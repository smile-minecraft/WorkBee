//! Linux Landlock + rlimit + nice(10) + optional cgroup v2 slice sandbox backend.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use landlock::{
    ABI, Access, AccessFs, AccessNet, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset,
    RulesetAttr, RulesetCreated, RulesetCreatedAttr,
};
use tokio::process::Command;
use workbee_core::{NetworkAccess, PolicyProfile};

use crate::error::SandboxError;
use crate::{LinuxResourceLimits, NetworkIsolationStatus, SandboxCapabilities};

/// Probes Linux Landlock filesystem (ABI v1+) and TCP network (ABI v4+) capabilities at runtime.
pub fn probe_capabilities() -> SandboxCapabilities {
    let fs_isolation = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(ABI::V1))
        .and_then(|r| r.create())
        .is_ok();

    let network_isolation = match Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessNet::from_all(ABI::V4))
        .and_then(|r| r.create())
    {
        Ok(_) => NetworkIsolationStatus::Enforced,
        Err(err) => NetworkIsolationStatus::Unavailable {
            reason: format!(
                "Linux Landlock ABI v4 TCP network isolation is unavailable on this kernel: {err}"
            ),
        },
    };

    SandboxCapabilities {
        platform: "linux",
        fs_isolation,
        network_isolation,
    }
}

/// Input specification for constructing a Linux sandboxed [`Command`].
#[derive(Debug)]
pub struct LinuxCommandSpec<'a> {
    pub profile: PolicyProfile,
    pub canonical_workspace: &'a Path,
    pub canonical_tmp: Option<&'a Path>,
    pub canonical_build_cache: Option<&'a Path>,
    pub program: &'a str,
    pub args: &'a [String],
    pub env: &'a BTreeMap<String, String>,
    pub limits: &'a LinuxResourceLimits,
    pub require_network_isolation: bool,
    pub network_access: NetworkAccess,
}

/// Builds a Linux sandboxed [`Command`] whose `pre_exec` hook applies optional cgroup v2 slice
/// membership, `RLIMIT_CPU`/`RLIMIT_NOFILE`/`RLIMIT_FSIZE`, `nice(10)`, and Landlock restrictions.
pub fn build_sandboxed_command(
    spec: LinuxCommandSpec<'_>,
) -> Result<(Command, NetworkIsolationStatus), SandboxError> {
    let caps = probe_capabilities();
    let full_network = spec.network_access.is_full();
    if !full_network && spec.require_network_isolation && !caps.network_isolation.is_enforced() {
        let reason = match &caps.network_isolation {
            NetworkIsolationStatus::Unavailable { reason } => reason.clone(),
            NetworkIsolationStatus::LoopbackOnly => {
                "loopback-only mode is unsupported on Linux (Landlock ABI v4 filters by port, not by address)".to_string()
            }
            NetworkIsolationStatus::Enforced => unreachable!(),
        };
        return Err(SandboxError::NetworkIsolationUnavailable { reason });
    }

    let cgroup_procs_cstr = match &spec.limits.cgroup_slice {
        Some(slice_dir) => {
            let procs_path = slice_dir.join("cgroup.procs");
            if !procs_path.exists() {
                return Err(SandboxError::PlatformSandbox(format!(
                    "cgroup v2 procs file does not exist: {}",
                    procs_path.display()
                )));
            }
            let cstr = CString::new(procs_path.as_os_str().as_bytes()).map_err(|_| {
                SandboxError::InvalidSandboxPath {
                    label: "cgroup_slice",
                    path: slice_dir.clone(),
                    reason: "cgroup path contains interior NUL byte".to_string(),
                }
            })?;
            Some(cstr)
        }
        None => None,
    };

    // Landlock ABI v4 filters TCP by port only and cannot permit loopback addresses alone,
    // so Loopback relaxes nothing on Linux: it enforces exactly like Deny.
    let enforce_net = !full_network && caps.network_isolation.is_enforced();
    let mut ruleset = Some(prepare_landlock_ruleset(
        spec.profile,
        spec.canonical_workspace,
        spec.canonical_tmp,
        spec.canonical_build_cache,
        enforce_net,
    )?);

    let mut cmd = Command::new(spec.program);
    cmd.args(spec.args).current_dir(spec.canonical_workspace);

    // `spec.env` is the sanitized child environment from `env::build_child_env`; never inherit
    // the host environment (it may carry credentials or code-injection variables).
    cmd.env_clear();
    cmd.envs(spec.env);
    if let Some(tmp) = spec.canonical_tmp {
        cmd.env("TMPDIR", tmp);
    }

    install_pre_exec(
        &mut cmd,
        cgroup_procs_cstr,
        spec.limits.clone(),
        ruleset.take(),
    );

    let net_status = if full_network {
        NetworkIsolationStatus::Unavailable {
            reason: "network access explicitly enabled by [permissions].allow_network".to_string(),
        }
    } else if spec.network_access.is_loopback() && caps.network_isolation.is_enforced() {
        NetworkIsolationStatus::Unavailable {
            reason: "loopback-only networking ([permissions] allow_loopback) is unsupported on Linux: Landlock ABI v4 filters TCP by port, not by address, so no loopback access was granted".to_string(),
        }
    } else {
        caps.network_isolation.clone()
    };
    Ok((cmd, net_status))
}

fn prepare_landlock_ruleset(
    profile: PolicyProfile,
    canonical_workspace: &Path,
    canonical_tmp: Option<&Path>,
    canonical_build_cache: Option<&Path>,
    enforce_net_v4: bool,
) -> Result<RulesetCreated, SandboxError> {
    let target_abi = ABI::V4;
    let mut builder = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(AccessFs::from_all(target_abi))
        .map_err(|e| SandboxError::PlatformSandbox(format!("landlock handle_access fs: {e}")))?;

    if enforce_net_v4 {
        // Handling AccessNet without adding any NetPort rules denies all TCP bind/connect.
        builder = builder
            .handle_access(AccessNet::from_all(target_abi))
            .map_err(|e| {
                SandboxError::PlatformSandbox(format!("landlock handle_access net: {e}"))
            })?;
    }

    let mut created = builder
        .create()
        .map_err(|e| SandboxError::PlatformSandbox(format!("landlock create ruleset: {e}")))?;

    // Allow read/execute across the filesystem so dynamic linker, shared libraries, and toolchain
    // binaries operate reliably, while keeping all writes denied by default.
    let root_fd = PathFd::new("/")
        .map_err(|e| SandboxError::PlatformSandbox(format!("landlock open /: {e}")))?;
    created = created
        .add_rule(PathBeneath::new(root_fd, AccessFs::from_read(target_abi)))
        .map_err(|e| SandboxError::PlatformSandbox(format!("landlock add / read rule: {e}")))?;

    // Allow writing to /dev/null so standard tools (git, rg) do not fail.
    if Path::new("/dev/null").exists() {
        let dev_null_fd = PathFd::new("/dev/null")
            .map_err(|e| SandboxError::PlatformSandbox(format!("landlock open /dev/null: {e}")))?;
        created = created
            .add_rule(PathBeneath::new(
                dev_null_fd,
                AccessFs::ReadFile | AccessFs::WriteFile | AccessFs::Truncate,
            ))
            .map_err(|e| {
                SandboxError::PlatformSandbox(format!("landlock add /dev/null rule: {e}"))
            })?;
    }

    let rw_access = AccessFs::from_all(target_abi);
    match profile {
        PolicyProfile::Scout => {
            // Completely read-only (no write paths added).
        }
        PolicyProfile::Verifier => {
            let tmp = canonical_tmp.ok_or_else(|| SandboxError::InvalidSandboxPath {
                label: "session_tmp_dir",
                path: canonical_workspace.to_path_buf(),
                reason: "verifier profile requires a canonicalized session_tmp_dir".to_string(),
            })?;
            let tmp_fd = PathFd::new(tmp)
                .map_err(|e| SandboxError::PlatformSandbox(format!("landlock open tmp: {e}")))?;
            created = created
                .add_rule(PathBeneath::new(tmp_fd, rw_access))
                .map_err(|e| {
                    SandboxError::PlatformSandbox(format!("landlock add tmp rule: {e}"))
                })?;
        }
        PolicyProfile::Editor => {
            let ws_fd = PathFd::new(canonical_workspace).map_err(|e| {
                SandboxError::PlatformSandbox(format!("landlock open workspace: {e}"))
            })?;
            created = created
                .add_rule(PathBeneath::new(ws_fd, rw_access))
                .map_err(|e| {
                    SandboxError::PlatformSandbox(format!("landlock add workspace rule: {e}"))
                })?;

            if let Some(tmp) = canonical_tmp {
                let tmp_fd = PathFd::new(tmp).map_err(|e| {
                    SandboxError::PlatformSandbox(format!("landlock open tmp: {e}"))
                })?;
                created = created
                    .add_rule(PathBeneath::new(tmp_fd, rw_access))
                    .map_err(|e| {
                        SandboxError::PlatformSandbox(format!("landlock add tmp rule: {e}"))
                    })?;
            }

            if let Some(cache) = canonical_build_cache {
                let cache_fd = PathFd::new(cache).map_err(|e| {
                    SandboxError::PlatformSandbox(format!("landlock open build cache: {e}"))
                })?;
                created = created
                    .add_rule(PathBeneath::new(cache_fd, rw_access))
                    .map_err(|e| {
                        SandboxError::PlatformSandbox(format!("landlock add build cache rule: {e}"))
                    })?;
            }
        }
    }

    Ok(created)
}

#[cfg(target_env = "gnu")]
type RlimitResource = libc::__rlimit_resource_t;
#[cfg(not(target_env = "gnu"))]
type RlimitResource = libc::c_int;

#[allow(unsafe_code)]
fn install_pre_exec(
    cmd: &mut Command,
    cgroup_procs_cstr: Option<CString>,
    limits: LinuxResourceLimits,
    mut ruleset: Option<RulesetCreated>,
) {
    // SAFETY: The closure runs in the forked child before `execve`. It performs only
    // async-signal-safe syscalls (`open`/`write`/`close` on stack buffers, `getrlimit`/`setrlimit`,
    // `nice`, and `prctl`/`landlock_restrict_self` on a pre-built ruleset fd).
    unsafe {
        cmd.pre_exec(move || {
            if let Some(ref procs_cstr) = cgroup_procs_cstr {
                attach_self_to_cgroup(procs_cstr)?;
            }

            apply_rlimit_capped(libc::RLIMIT_CPU, limits.cpu_seconds)?;
            apply_rlimit_capped(libc::RLIMIT_NOFILE, limits.nofile)?;
            apply_rlimit_capped(libc::RLIMIT_FSIZE, limits.fsize_bytes)?;

            if limits.nice_increment != 0 {
                let _ = libc::nice(limits.nice_increment);
            }

            if let Some(rs) = ruleset.take() {
                rs.restrict_self()
                    .map_err(|e| std::io::Error::other(format!("landlock restrict_self: {e}")))?;
            }

            Ok(())
        });
    }
}

#[allow(unsafe_code)]
fn apply_rlimit_capped(resource: RlimitResource, desired: u64) -> std::io::Result<()> {
    let mut current = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `current` is a valid mutable `libc::rlimit` pointer.
    if unsafe { libc::getrlimit(resource, &mut current) } != 0 {
        return Err(std::io::Error::last_os_error());
    }

    let capped = if current.rlim_max == libc::RLIM_INFINITY {
        desired as libc::rlim_t
    } else {
        (desired as libc::rlim_t).min(current.rlim_max)
    };

    let next = libc::rlimit {
        rlim_cur: capped,
        rlim_max: capped,
    };
    // SAFETY: `next` is a valid `libc::rlimit` pointer and `capped <= current.rlim_max`.
    if unsafe { libc::setrlimit(resource, &next) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[allow(unsafe_code)]
fn attach_self_to_cgroup(procs_cstr: &CString) -> std::io::Result<()> {
    // SAFETY: `procs_cstr` is a valid NUL-terminated path prepared before `fork`.
    let fd = unsafe { libc::open(procs_cstr.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }

    // Format `getpid()` into a stack buffer without heap allocation.
    // SAFETY: `getpid` is async-signal-safe and always succeeds.
    let mut pid = unsafe { libc::getpid() } as u64;
    let mut buf = [0u8; 24];
    let mut idx = buf.len();
    idx -= 1;
    buf[idx] = b'\n';
    if pid == 0 {
        idx -= 1;
        buf[idx] = b'0';
    } else {
        while pid > 0 {
            idx -= 1;
            buf[idx] = b'0' + (pid % 10) as u8;
            pid /= 10;
        }
    }
    let slice = &buf[idx..];

    // SAFETY: `fd` is a valid open file descriptor and `slice` points to initialized stack bytes.
    let written = unsafe { libc::write(fd, slice.as_ptr().cast(), slice.len()) };
    let write_err = if written < 0 {
        Some(std::io::Error::last_os_error())
    } else {
        None
    };
    // SAFETY: `fd` is owned by this function and closed exactly once.
    unsafe { libc::close(fd) };

    if let Some(err) = write_err {
        return Err(err);
    }
    Ok(())
}
