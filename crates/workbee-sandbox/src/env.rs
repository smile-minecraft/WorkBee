//! Environment sanitization for sandboxed children.
//!
//! Sandboxed presets never inherit the host process environment wholesale: the parent may hold
//! LLM API keys or other credentials, and variables such as `DYLD_INSERT_LIBRARIES`,
//! `LD_PRELOAD`, `RUSTC_WRAPPER`, or `GIT_EXTERNAL_DIFF` would let a preset execute arbitrary
//! programs outside the preset allowlist. The child environment is rebuilt from a small set of
//! inherited locale/identity keys plus an explicit allowlist of caller-provided keys.

use std::collections::BTreeMap;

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
pub const ALLOWED_CALLER_ENV_KEYS: [&str; 8] = [
    "CARGO_TARGET_DIR",
    "CARGO_INCREMENTAL",
    "CARGO_TERM_COLOR",
    "SCCACHE_DIR",
    "GOCACHE",
    "RUST_BACKTRACE",
    "RUST_LOG",
    "NO_COLOR",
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
