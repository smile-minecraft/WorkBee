//! Defense-in-depth preset allowlist validation and argument sanitization.
//!
//! Even if a caller (such as Broker) has already checked [`workbee_core::PolicyEngine::check_run_preset`],
//! `workbee-sandbox` re-validates every preset against [`PresetAllowlist`], parses it into an explicit
//! `(program, args)` vector without invoking a shell, and checks extra arguments against dangerous flags,
//! path traversal (`../`), symlink escapes, and sensitive file patterns.

use std::path::{Path, PathBuf};

use workbee_core::{
    PolicyProfile, PresetAllowlist, PresetsConfig, SensitivePathPolicy, is_mutating_preset,
    resolve_and_validate_path_with_policy,
};

use crate::error::SandboxError;

/// Shell executables forbidden as preset entrypoints.
const FORBIDDEN_SHELLS: [&str; 12] = [
    "sh",
    "bash",
    "zsh",
    "dash",
    "fish",
    "ksh",
    "csh",
    "tcsh",
    "ash",
    "pwsh",
    "powershell",
    "cmd",
];

/// Shell metacharacters forbidden inside preset definitions.
const FORBIDDEN_PRESET_CHARS: [char; 14] = [
    ';', '|', '&', '`', '$', '(', ')', '<', '>', '\n', '\r', '\0', '"', '\'',
];

/// Validated executable program and argument vector ready for OS sandboxing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPreset {
    /// Original normalized preset name (e.g. `"git diff"`).
    pub preset: String,
    /// Executable program name (never a shell).
    pub program: String,
    /// Complete argv tail (preset subcommands followed by validated caller extra arguments).
    pub args: Vec<String>,
}

/// Validates `preset` and `extra_args` against `read_only`, `presets_config`, and
/// `canonical_workspace`.
///
/// Guarantees:
/// 1. `preset` is present in the unified [`PresetAllowlist`] (`[presets].allow`).
/// 2. `preset` contains no shell metacharacters and never invokes a shell executable.
/// 3. A read-only worker is refused presets that modify the workspace (`git add`, `git commit`).
/// 4. `extra_args` contain no NUL bytes, no blocked code-execution flags for known tools, and no
///    path-like arguments escaping `canonical_workspace` or targeting files `sensitive` blocks
///    (the same policy `readFile` enforces).
pub fn validate_and_resolve_preset(
    read_only: bool,
    presets_config: &PresetsConfig,
    sensitive: &SensitivePathPolicy,
    canonical_workspace: &Path,
    preset: &str,
    extra_args: &[String],
) -> Result<ResolvedPreset, SandboxError> {
    let trimmed = preset.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| FORBIDDEN_PRESET_CHARS.contains(&c)) {
        return Err(SandboxError::InvalidPreset(preset.to_string()));
    }

    let allowlist = PresetAllowlist::for_read_only(read_only, presets_config);
    if !allowlist.is_allowed(trimmed) {
        return Err(SandboxError::PresetDenied {
            profile: PolicyProfile::from_read_only(read_only),
            preset: trimmed.to_string(),
        });
    }
    if read_only && is_mutating_preset(trimmed) {
        return Err(SandboxError::MutatingPresetDenied {
            preset: trimmed.to_string(),
        });
    }

    let mut tokens = trimmed.split_whitespace();
    let Some(program) = tokens.next() else {
        return Err(SandboxError::InvalidPreset(preset.to_string()));
    };

    if !presets_config.allow_shell && is_forbidden_shell(program) {
        return Err(SandboxError::InvalidPreset(trimmed.to_string()));
    }

    let mut args: Vec<String> = tokens.map(ToOwned::to_owned).collect();

    validate_extra_args(program, sensitive, canonical_workspace, extra_args)?;
    args.extend(extra_args.iter().cloned());

    Ok(ResolvedPreset {
        preset: trimmed.to_string(),
        program: program.to_string(),
        args,
    })
}

fn is_forbidden_shell(program: &str) -> bool {
    let base = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(program)
        .to_ascii_lowercase();
    FORBIDDEN_SHELLS.contains(&base.as_str())
}

/// Resolves the executable a preset would launch, the same way the sandboxed child would.
///
/// A bare program name is searched on `PATH`; a name containing a path separator is checked
/// as given. Resolution happens before the sandbox starts so a missing tool is reported as
/// "preset 'cargo test' cannot run: executable 'cargo' was not found" on every platform,
/// instead of a platform-specific spawn error, and the sandbox launches one absolute path.
pub fn resolve_executable(program: &str) -> Option<PathBuf> {
    let path = Path::new(program);
    if path.components().count() > 1 {
        return is_executable_file(path).then(|| path.to_path_buf());
    }
    let search = std::env::var_os("PATH")?;
    std::env::split_paths(&search)
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable_file(candidate))
}

/// Whether `path` is a regular file the current user may execute.
fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn validate_extra_args(
    program: &str,
    sensitive: &SensitivePathPolicy,
    canonical_workspace: &Path,
    extra_args: &[String],
) -> Result<(), SandboxError> {
    let base_prog = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(program)
        .to_ascii_lowercase();

    let mut after_double_dash = false;

    for arg in extra_args {
        if arg.contains('\0') {
            return Err(SandboxError::InvalidArgument {
                arg: arg.clone(),
                reason: "argument contains NUL byte".to_string(),
            });
        }

        // `find` primaries follow its operands, so `--` does not end its expression.
        if base_prog == "find" && arg.starts_with('-') {
            check_dangerous_flag(&base_prog, arg)?;
        }

        if arg == "--" {
            after_double_dash = true;
            continue;
        }

        if !after_double_dash && arg.starts_with('-') {
            check_dangerous_flag(&base_prog, arg)?;
            if let Some((_, val)) = arg.split_once('=') {
                validate_value_if_path_like(sensitive, canonical_workspace, val, arg)?;
            }
            continue;
        }

        validate_value_if_path_like(sensitive, canonical_workspace, arg, arg)?;
    }

    Ok(())
}

/// Blocks high-risk flags on known developer tools that could override execution hooks,
/// escape the workspace directory, or spawn arbitrary external commands.
fn check_dangerous_flag(program: &str, flag: &str) -> Result<(), SandboxError> {
    let flag_name = flag.split('=').next().unwrap_or(flag);

    let blocked = match program {
        "git" => {
            matches!(
                flag_name,
                "-c" | "-C"
                    | "--config-env"
                    | "--exec-path"
                    | "--git-dir"
                    | "--work-tree"
                    | "--namespace"
                    | "--upload-pack"
                    | "--receive-pack"
                    | "--ext-diff"
            ) || flag.starts_with("-c") && flag.len() > 2
                || flag.starts_with("-C") && flag.len() > 2
        }
        "rg" | "ripgrep" => matches!(flag_name, "--pre" | "--pre-glob"),
        "find" => matches!(
            flag_name,
            "-exec"
                | "-execdir"
                | "-ok"
                | "-okdir"
                | "-delete"
                | "-fprint"
                | "-fprint0"
                | "-fprintf"
                | "-fls"
        ),
        "cargo" => matches!(flag_name, "--config" | "--manifest-path" | "--target-dir"),
        _ => false,
    };

    if blocked {
        return Err(SandboxError::InvalidArgument {
            arg: flag.to_string(),
            reason: format!("flag '{flag_name}' is disallowed for preset program '{program}'"),
        });
    }

    Ok(())
}

/// Checks whether `value` looks like a filesystem path (or matches an existing entry or sensitive
/// pattern inside `canonical_workspace`) and validates it through
/// `resolve_and_validate_path_with_policy`.
fn validate_value_if_path_like(
    sensitive: &SensitivePathPolicy,
    canonical_workspace: &Path,
    value: &str,
    original_arg: &str,
) -> Result<(), SandboxError> {
    if value.is_empty() {
        return Ok(());
    }

    let path = Path::new(value);

    // Block tilde expansion attempts or explicit Windows-style backslash traversal (`..\`).
    // Plain regex escapes such as `\bfoo\b` or `\.rs` are allowed.
    if value == "~" || value.starts_with("~/") || value.contains("..\\") || value.contains("\\..") {
        return Err(SandboxError::InvalidArgument {
            arg: original_arg.to_string(),
            reason: "home-directory or backslash path traversal forms are disallowed".to_string(),
        });
    }

    // Always block sensitive names even when passed as bare filenames (e.g. `.env`, `secrets.json`).
    if sensitive.is_blocked_in_root(canonical_workspace, path) {
        return Err(SandboxError::InvalidArgument {
            arg: original_arg.to_string(),
            reason: "sensitive path pattern is blocked".to_string(),
        });
    }

    // Treat regex-looking tokens starting with `\.` (e.g. `\.rs$`) as patterns, not paths.
    let is_regex_escape = value.starts_with('\\');
    let looks_like_path = !is_regex_escape
        && (value.contains('/')
            || value == ".."
            || value.contains("..")
            || value.starts_with('.')
            || path.is_absolute()
            || std::fs::symlink_metadata(canonical_workspace.join(value)).is_ok());

    if looks_like_path {
        resolve_and_validate_path_with_policy(canonical_workspace, path, sensitive).map_err(
            |err| SandboxError::InvalidArgument {
                arg: original_arg.to_string(),
                reason: err.to_string(),
            },
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    #[test]
    fn find_is_not_a_default_preset_and_its_exec_flags_are_blocked() {
        let defaults = PresetsConfig::default();
        assert!(!defaults.effective_allow().iter().any(|p| p == "find"));
        assert!(!workbee_core::SCOUT_PRESETS.contains(&"find"));

        let ws = tempdir().expect("ws");
        let canonical = std::fs::canonicalize(ws.path()).expect("canonical");
        let cfg = PresetsConfig {
            allow: Some(vec!["find".to_string()]),
            ..PresetsConfig::default()
        };
        let run = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
            validate_and_resolve_preset(
                true,
                &cfg,
                &SensitivePathPolicy::default(),
                &canonical,
                "find",
                &args,
            )
        };
        assert!(run(&[".", "-name", "*.rs"]).is_ok());
        assert!(matches!(
            run(&["--", ".", "-exec", "touch", "{}", ";"]),
            Err(SandboxError::InvalidArgument { .. })
        ));
        for flag in [
            "-exec", "-execdir", "-ok", "-okdir", "-delete", "-fprint", "-fprint0", "-fprintf",
            "-fls",
        ] {
            assert!(
                matches!(
                    run(&[".", flag, "touch", "{}", ";"]),
                    Err(SandboxError::InvalidArgument { .. })
                ),
                "find {flag} must be rejected"
            );
        }
    }

    #[test]
    fn preset_path_arguments_follow_the_configured_sensitive_policy() {
        let ws = tempdir().expect("ws");
        let canonical = std::fs::canonicalize(ws.path()).expect("canonical");
        std::fs::create_dir_all(canonical.join("config")).expect("mkdir");
        std::fs::write(canonical.join("config/secret.json"), "{}").expect("secret");
        std::fs::write(canonical.join("config/.env"), "K=V").expect("env");
        let cfg = PresetsConfig::default();
        let policy = SensitivePathPolicy::new(
            &["config/secret.json".to_string()],
            &["config/.env".to_string()],
        )
        .expect("policy");
        let cat = |arg: &str| {
            validate_and_resolve_preset(true, &cfg, &policy, &canonical, "cat", &[arg.to_string()])
        };

        for blocked in ["config/secret.json", "./config/secret.json"] {
            assert!(
                matches!(cat(blocked), Err(SandboxError::InvalidArgument { .. })),
                "extra sensitive pattern must block {blocked}"
            );
        }
        for allowed in ["config/.env", "./config/.env"] {
            assert!(cat(allowed).is_ok(), "explicit allow must permit {allowed}");
        }
        assert!(matches!(
            cat(".env"),
            Err(SandboxError::InvalidArgument { .. })
        ));
    }

    #[test]
    fn read_only_rejects_mutating_and_shell_presets() {
        let ws = tempdir().expect("ws");
        let canonical = std::fs::canonicalize(ws.path()).expect("canonical");
        // One merged allowlist: the legacy per-profile lists are unioned, so a read-only worker
        // sees the same presets as a read-write one.
        let cfg = PresetsConfig {
            scout: vec!["rg".to_string(), "git diff".to_string()],
            editor: vec!["sh -c".to_string(), "cargo test".to_string()],
            verifier: vec!["bash".to_string(), "git add".to_string()],
            ..PresetsConfig::default()
        };

        assert!(
            validate_and_resolve_preset(
                true,
                &cfg,
                &SensitivePathPolicy::default(),
                &canonical,
                "rg",
                &[]
            )
            .is_ok()
        );
        assert!(
            validate_and_resolve_preset(
                true,
                &cfg,
                &SensitivePathPolicy::default(),
                &canonical,
                "git diff",
                &[]
            )
            .is_ok()
        );
        assert!(
            validate_and_resolve_preset(
                true,
                &cfg,
                &SensitivePathPolicy::default(),
                &canonical,
                "cargo test",
                &[]
            )
            .is_ok(),
            "the unified allowlist admits test presets in read-only mode"
        );
        // A mutating git preset stays refused to a read-only worker even when allowlisted.
        assert!(matches!(
            validate_and_resolve_preset(
                true,
                &cfg,
                &SensitivePathPolicy::default(),
                &canonical,
                "git add",
                &[]
            ),
            Err(SandboxError::MutatingPresetDenied { .. })
        ));
        assert!(matches!(
            validate_and_resolve_preset(
                false,
                &cfg,
                &SensitivePathPolicy::default(),
                &canonical,
                "git commit",
                &[]
            ),
            Err(SandboxError::PresetDenied { .. })
        ));
        assert!(
            validate_and_resolve_preset(
                false,
                &cfg,
                &SensitivePathPolicy::default(),
                &canonical,
                "git add",
                &[]
            )
            .is_ok(),
            "a read-write worker may run allowlisted mutating presets"
        );
        assert!(matches!(
            validate_and_resolve_preset(
                false,
                &cfg,
                &SensitivePathPolicy::default(),
                &canonical,
                "sh -c",
                &[]
            ),
            Err(SandboxError::InvalidPreset(_))
        ));
        assert!(matches!(
            validate_and_resolve_preset(
                true,
                &cfg,
                &SensitivePathPolicy::default(),
                &canonical,
                "bash",
                &[]
            ),
            Err(SandboxError::InvalidPreset(_))
        ));
        assert!(matches!(
            validate_and_resolve_preset(
                true,
                &cfg,
                &SensitivePathPolicy::default(),
                &canonical,
                "rg; rm -rf /",
                &[]
            ),
            Err(SandboxError::InvalidPreset(_))
        ));
    }

    #[test]
    fn blocks_traversal_symlink_escape_sensitive_files_and_dangerous_flags() {
        let parent = tempdir().expect("parent");
        let ws = parent.path().join("ws");
        std::fs::create_dir_all(ws.join("src")).expect("mkdir");
        std::fs::write(ws.join("src/lib.rs"), "pub fn ok() {}").expect("write");

        let outside = parent.path().join("outside.txt");
        std::fs::write(&outside, "secret").expect("write outside");
        symlink(&outside, ws.join("escape_link")).expect("symlink");

        let canonical = std::fs::canonicalize(&ws).expect("canonical");
        let cfg = PresetsConfig::default();

        // Legitimate arguments pass, including regexes with backslash escapes.
        let resolved = validate_and_resolve_preset(
            true,
            &cfg,
            &SensitivePathPolicy::default(),
            &canonical,
            "rg",
            &[r"\bfn\s+ok\b".to_string(), "src/lib.rs".to_string()],
        )
        .expect("valid rg with regex");
        assert_eq!(resolved.program, "rg");
        assert_eq!(resolved.args, vec![r"\bfn\s+ok\b", "src/lib.rs"]);

        // Traversal blocked.
        assert!(
            validate_and_resolve_preset(
                true,
                &cfg,
                &SensitivePathPolicy::default(),
                &canonical,
                "rg",
                &["../outside.txt".to_string()],
            )
            .is_err()
        );

        // Bare symlink at workspace root escaping outside is blocked.
        assert!(
            validate_and_resolve_preset(
                true,
                &cfg,
                &SensitivePathPolicy::default(),
                &canonical,
                "rg",
                &["escape_link".to_string()],
            )
            .is_err()
        );

        // Sensitive path blocked.
        assert!(
            validate_and_resolve_preset(
                true,
                &cfg,
                &SensitivePathPolicy::default(),
                &canonical,
                "rg",
                &[".env".to_string()],
            )
            .is_err()
        );

        // Dangerous flags blocked.
        assert!(
            validate_and_resolve_preset(
                true,
                &cfg,
                &SensitivePathPolicy::default(),
                &canonical,
                "git diff",
                &["-c".to_string(), "core.pager=sh".to_string()],
            )
            .is_err()
        );
        assert!(
            validate_and_resolve_preset(
                true,
                &cfg,
                &SensitivePathPolicy::default(),
                &canonical,
                "rg",
                &["--pre=sh".to_string(), "foo".to_string()],
            )
            .is_err()
        );
    }

    #[test]
    fn executable_resolution_finds_real_tools_and_rejects_missing_or_non_executable_ones() {
        // A binary every supported host ships with.
        assert!(
            resolve_executable("sh").is_some(),
            "sh must resolve on PATH"
        );
        assert!(resolve_executable("workbee-definitely-missing-tool").is_none());

        let ws = tempdir().expect("ws");
        let plain = ws.path().join("plain.txt");
        std::fs::write(&plain, "not a program").expect("write");
        assert!(
            resolve_executable(&plain.to_string_lossy()).is_none(),
            "a regular non-executable file must not resolve"
        );
        assert!(resolve_executable(ws.path().to_str().expect("utf8")).is_none());
    }
}
