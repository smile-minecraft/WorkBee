//! Environment sanitization for sandboxed children.
//!
//! Sandboxed presets never inherit the host process environment wholesale: the parent may hold
//! LLM API keys or other credentials, and variables such as `DYLD_INSERT_LIBRARIES`,
//! `LD_PRELOAD`, `RUSTC_WRAPPER`, or `GIT_EXTERNAL_DIFF` would let a preset execute arbitrary
//! programs outside the preset allowlist. The child environment is rebuilt from a small set of
//! inherited locale/identity keys plus an explicit allowlist of caller-provided keys.

use std::collections::BTreeMap;
use std::path::Path;

use crate::error::SandboxError;

/// Host environment keys copied into every sandboxed child when present.
pub const INHERITED_ENV_KEYS: [&str; 10] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "TERM",
    "TZ",
];

/// Caller-provided environment keys accepted by [`crate::PresetRequest::env`].
///
/// The build-cache keys (`CARGO_*`, `SCCACHE_DIR`, `GOCACHE`, `CLANG_MODULE_CACHE_PATH`,
/// `SWIFTPM_MODULECACHE_OVERRIDE`, `XDG_CACHE_HOME`) only redirect where a toolchain writes
/// artifacts; none of them names a program to execute.
pub const ALLOWED_CALLER_ENV_KEYS: [&str; 12] = [
    "CARGO_TARGET_DIR",
    "CARGO_HOME",
    "CARGO_INCREMENTAL",
    "CARGO_TERM_COLOR",
    "SCCACHE_DIR",
    "GOCACHE",
    "CLANG_MODULE_CACHE_PATH",
    "SWIFTPM_MODULECACHE_OVERRIDE",
    "XDG_CACHE_HOME",
    "RUST_BACKTRACE",
    "RUST_LOG",
    "NO_COLOR",
];

/// Toolchain cache keys whose unsandboxed defaults point at `~/Library/Caches` (macOS) or another
/// unwritable location, paired with the subdirectory of the writable cache root each one is
/// redirected to.
///
/// `CARGO_HOME` is deliberately absent: it is the crate registry location, and pointing it at an
/// empty directory would hide every already-downloaded crate from `cargo --offline`.
pub const WRITABLE_CACHE_ENV_SUBDIRS: [(&str, &str); 3] = [
    ("CLANG_MODULE_CACHE_PATH", "clang-module-cache"),
    ("SWIFTPM_MODULECACHE_OVERRIDE", "swiftpm-module-cache"),
    ("XDG_CACHE_HOME", "xdg-cache"),
];

/// Fallback `PATH` when the host process has none.
const DEFAULT_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

/// Environment keys that must never be forwarded even if listed in `env_passthrough`.
const FORBIDDEN_PASSTHROUGH_KEYS: [&str; 6] = [
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "GIT_EXTERNAL_DIFF",
    "GIT_SSH_COMMAND",
];

/// Builds the complete child environment from the host allowlist and validated caller entries.
///
/// The returned map is applied after `env_clear()`; `TMPDIR` is set separately by each backend.
pub fn build_child_env(
    caller_env: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, SandboxError> {
    build_child_env_with_passthrough(caller_env, &[])
}

/// Like [`build_child_env`], also inheriting host environment variables named in
/// `extra_passthrough` (configured via `[presets] env_passthrough`).
pub fn build_child_env_with_passthrough(
    caller_env: &BTreeMap<String, String>,
    extra_passthrough: &[String],
) -> Result<BTreeMap<String, String>, SandboxError> {
    let mut env = BTreeMap::new();
    for key in INHERITED_ENV_KEYS {
        if let Some(value) = std::env::var_os(key).and_then(|v| v.into_string().ok()) {
            env.insert(key.to_string(), value);
        }
    }
    for raw_key in extra_passthrough {
        let key = raw_key.trim();
        if key.is_empty() || FORBIDDEN_PASSTHROUGH_KEYS.contains(&key) {
            continue;
        }
        if let Some(value) = std::env::var_os(key).and_then(|v| v.into_string().ok()) {
            env.insert(key.to_string(), value);
        }
    }
    env.entry("PATH".to_string())
        .or_insert_with(|| DEFAULT_PATH.to_string());

    for (key, value) in caller_env {
        if !ALLOWED_CALLER_ENV_KEYS.contains(&key.as_str()) {
            return Err(SandboxError::InvalidArgument {
                arg: key.clone(),
                reason: "environment variable is not in the sandbox allowlist".to_string(),
            });
        }
        if value.contains('\0') {
            return Err(SandboxError::InvalidArgument {
                arg: key.clone(),
                reason: "environment value contains NUL byte".to_string(),
            });
        }
        env.insert(key.clone(), value.clone());
    }

    Ok(env)
}

/// Points every [`WRITABLE_CACHE_ENV_SUBDIRS`] variable that `env` does not already set into
/// `cache_root`, returning the keys it inserted.
///
/// `cache_root` must be a directory the sandbox allows writing to (the shared build cache, or the
/// per-session `TMPDIR`): SwiftPM and Clang otherwise default their module and manifest caches to
/// `~/Library/Caches`, which a Seatbelt sandbox denies, so `swift test` fails before it builds
/// anything. Caller-provided values always win, and a run without a writable cache root gets no
/// defaults at all.
pub fn apply_writable_cache_defaults(
    env: &mut BTreeMap<String, String>,
    cache_root: &Path,
) -> Vec<&'static str> {
    let root = cache_root.to_string_lossy();
    let mut inserted = Vec::new();
    for (key, subdir) in WRITABLE_CACHE_ENV_SUBDIRS {
        if env.contains_key(key) {
            continue;
        }
        env.insert(key.to_string(), format!("{root}/{subdir}"));
        inserted.push(key);
    }
    inserted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_code_execution_and_unknown_caller_keys() {
        for key in [
            "DYLD_INSERT_LIBRARIES",
            "LD_PRELOAD",
            "RUSTC_WRAPPER",
            "GIT_EXTERNAL_DIFF",
            "GIT_CONFIG_PARAMETERS",
            "OPENAI_API_KEY",
            "PATH",
            "TMPDIR",
        ] {
            let caller = BTreeMap::from([(key.to_string(), "x".to_string())]);
            assert!(build_child_env(&caller).is_err(), "{key} must be rejected");
        }
    }

    #[test]
    fn keeps_allowlisted_caller_keys_and_always_has_path() {
        let caller = BTreeMap::from([("CARGO_TARGET_DIR".to_string(), "/tmp/t".to_string())]);
        let env = build_child_env(&caller).expect("allowed");
        assert_eq!(
            env.get("CARGO_TARGET_DIR").map(String::as_str),
            Some("/tmp/t")
        );
        assert!(env.contains_key("PATH"));
        assert!(env.keys().all(|k| {
            INHERITED_ENV_KEYS.contains(&k.as_str())
                || ALLOWED_CALLER_ENV_KEYS.contains(&k.as_str())
        }));
    }

    #[test]
    fn allows_swiftpm_and_clang_module_cache_env_keys() {
        let caller = BTreeMap::from([
            (
                "CLANG_MODULE_CACHE_PATH".to_string(),
                "/tmp/cache/clang-module-cache".to_string(),
            ),
            (
                "SWIFTPM_MODULECACHE_OVERRIDE".to_string(),
                "/tmp/cache/swiftpm-module-cache".to_string(),
            ),
            (
                "XDG_CACHE_HOME".to_string(),
                "/tmp/cache/xdg-cache".to_string(),
            ),
            (
                "CARGO_HOME".to_string(),
                "/tmp/cache/cargo-home".to_string(),
            ),
        ]);
        let env = build_child_env(&caller)
            .expect("swiftpm/clang module cache keys must be allowed inside the sandbox");
        assert_eq!(
            env.get("CLANG_MODULE_CACHE_PATH").map(String::as_str),
            Some("/tmp/cache/clang-module-cache")
        );
        assert_eq!(
            env.get("SWIFTPM_MODULECACHE_OVERRIDE").map(String::as_str),
            Some("/tmp/cache/swiftpm-module-cache")
        );
        assert_eq!(
            env.get("XDG_CACHE_HOME").map(String::as_str),
            Some("/tmp/cache/xdg-cache")
        );
        assert_eq!(
            env.get("CARGO_HOME").map(String::as_str),
            Some("/tmp/cache/cargo-home")
        );
    }

    #[test]
    fn writable_cache_defaults_point_into_the_given_root() {
        let mut env = BTreeMap::new();
        let inserted = apply_writable_cache_defaults(&mut env, Path::new("/tmp/cache"));
        assert_eq!(
            inserted,
            [
                "CLANG_MODULE_CACHE_PATH",
                "SWIFTPM_MODULECACHE_OVERRIDE",
                "XDG_CACHE_HOME"
            ]
        );
        assert_eq!(
            env.get("CLANG_MODULE_CACHE_PATH").map(String::as_str),
            Some("/tmp/cache/clang-module-cache")
        );
        assert_eq!(
            env.get("SWIFTPM_MODULECACHE_OVERRIDE").map(String::as_str),
            Some("/tmp/cache/swiftpm-module-cache")
        );
        assert_eq!(
            env.get("XDG_CACHE_HOME").map(String::as_str),
            Some("/tmp/cache/xdg-cache")
        );
        assert!(
            !env.contains_key("CARGO_HOME"),
            "cargo's registry location must never be redirected to an empty cache directory"
        );
        // Everything `apply_writable_cache_defaults` inserts is accepted back by the allowlist.
        build_child_env(&env).expect("defaulted cache keys must be in the caller allowlist");
    }

    #[test]
    fn writable_cache_defaults_never_override_caller_values() {
        let mut env = BTreeMap::from([(
            "XDG_CACHE_HOME".to_string(),
            "/tmp/session/scratch-cache".to_string(),
        )]);
        let inserted = apply_writable_cache_defaults(&mut env, Path::new("/tmp/cache"));
        assert_eq!(
            env.get("XDG_CACHE_HOME").map(String::as_str),
            Some("/tmp/session/scratch-cache")
        );
        assert_eq!(
            inserted,
            ["CLANG_MODULE_CACHE_PATH", "SWIFTPM_MODULECACHE_OVERRIDE"]
        );
    }

    #[test]
    fn allows_shared_build_cache_env_keys() {
        let caller = BTreeMap::from([
            (
                "CARGO_TARGET_DIR".to_string(),
                "/tmp/cache/cargo-target".to_string(),
            ),
            ("CARGO_INCREMENTAL".to_string(), "1".to_string()),
            ("SCCACHE_DIR".to_string(), "/tmp/cache/sccache".to_string()),
            ("GOCACHE".to_string(), "/tmp/cache/go-build".to_string()),
        ]);
        let env = build_child_env(&caller).expect("shared build cache env keys must be allowed");
        assert_eq!(
            env.get("SCCACHE_DIR").map(String::as_str),
            Some("/tmp/cache/sccache")
        );
        assert_eq!(
            env.get("GOCACHE").map(String::as_str),
            Some("/tmp/cache/go-build")
        );
    }
}
