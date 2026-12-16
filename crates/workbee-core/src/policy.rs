//! Fail-closed permission profiles, path canonicalization guard, and preset allowlists.
//!
//! Enforces `.project-doc/workbee-v1-spec.md` §4.1 and §4.2 at the Rust host boundary.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use globset::{Glob, GlobSet, GlobSetBuilder};

use crate::PolicyProfile;
use crate::config::PresetsConfig;
use crate::error::CoreError;

/// How much network access a sandboxed preset may use, derived from the two
/// `[permissions]` booleans (`allow_network`, `allow_loopback`) so an invalid combination
/// (loopback-only without the full-access switch, or vice versa) cannot be represented
/// downstream.
///
/// Precedence: `allow_network = true` always wins and yields [`NetworkAccess::Full`];
/// otherwise `allow_loopback = true` yields [`NetworkAccess::Loopback`]; otherwise
/// [`NetworkAccess::Deny`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkAccess {
    /// No network access of any kind inside the OS sandbox.
    Deny,
    /// Loopback TCP (127.0.0.1 / ::1) plus Unix-domain sockets under the session `TMPDIR`
    /// only. On macOS `Editor` and `Verifier` profiles only; `Scout` always stays `Deny`.
    /// Linux Landlock ABI v4 cannot filter by address, so Linux behaves exactly like `Deny`
    /// (see `workbee-sandbox`).
    Loopback,
    /// Unrestricted network access inside the OS sandbox (`[permissions] allow_network`).
    Full,
}

impl NetworkAccess {
    /// Derives the effective mode from the two `[permissions]` booleans. `allow_network`
    /// takes precedence over `allow_loopback`.
    pub const fn from_flags(allow_network: bool, allow_loopback: bool) -> Self {
        if allow_network {
            Self::Full
        } else if allow_loopback {
            Self::Loopback
        } else {
            Self::Deny
        }
    }

    /// Returns `true` only for [`NetworkAccess::Full`] (unrestricted network access).
    pub const fn is_full(self) -> bool {
        matches!(self, Self::Full)
    }
}

/// Default read-only command presets for [`PolicyProfile::Scout`].
pub const SCOUT_PRESETS: [&str; 9] = [
    "rg",
    "git status",
    "git diff",
    "git log",
    "ls",
    "cat",
    "head",
    "tail",
    "wc",
];

impl PolicyProfile {
    /// All profiles ordered by increasing privilege.
    pub const ALL: [PolicyProfile; 3] = [
        PolicyProfile::Scout,
        PolicyProfile::Verifier,
        PolicyProfile::Editor,
    ];

    /// Returns the canonical name used in `config.toml` and error messages.
    pub const fn as_str(self) -> &'static str {
        match self {
            PolicyProfile::Scout => "scout",
            PolicyProfile::Verifier => "verifier",
            PolicyProfile::Editor => "editor",
        }
    }

    /// Returns the relative privilege rank, ordered `scout` < `verifier` < `editor`.
    pub const fn privilege_rank(self) -> u8 {
        match self {
            PolicyProfile::Scout => 0,
            PolicyProfile::Verifier => 1,
            PolicyProfile::Editor => 2,
        }
    }

    /// Returns `true` if `self` is no more privileged than `max`.
    pub const fn is_within(self, max: PolicyProfile) -> bool {
        self.privilege_rank() <= max.privilege_rank()
    }

    /// Returns `true` when this profile may not modify the workspace.
    ///
    /// `Verifier` is a deprecated alias of the read-only mode, so it behaves exactly like
    /// `Scout`; `Editor` is the only read-write profile.
    pub const fn is_read_only(self) -> bool {
        !matches!(self, PolicyProfile::Editor)
    }

    /// Maps the unified `read_only` switch onto its compatibility name.
    ///
    /// The wire and telemetry schema keep the historical profile names, so a read-only worker
    /// keeps reporting `scout` and a read-write worker `editor`.
    pub const fn from_read_only(read_only: bool) -> Self {
        if read_only {
            PolicyProfile::Scout
        } else {
            PolicyProfile::Editor
        }
    }
}

/// Git subcommands that only inspect a repository; every other git subcommand mutates it and is
/// therefore refused to a read-only worker.
const READONLY_GIT_SUBCOMMANDS: [&str; 7] = [
    "status",
    "diff",
    "log",
    "branch",
    "show",
    "rev-parse",
    "ls-files",
];

/// Programs that always modify the filesystem when they run.
const MUTATING_PROGRAMS: [&str; 12] = [
    "rm", "mv", "cp", "ln", "mkdir", "rmdir", "touch", "truncate", "chmod", "chown", "dd", "tee",
];

/// Returns `true` when running `preset` can change the workspace or the repository.
///
/// Read-only workers are refused these presets before the OS sandbox starts, so a mutating git
/// command never becomes a sandbox-escape attempt. The classification is by preset name: an
/// operator who allowlists a wrapper script is responsible for keeping that wrapper read-only.
pub fn is_mutating_preset(preset: &str) -> bool {
    let trimmed = preset.trim();
    let mut tokens = trimmed.split_whitespace();
    let Some(program) = tokens.next() else {
        return false;
    };
    let base = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program)
        .to_ascii_lowercase();
    if base == "git" {
        let subcommand = tokens.next().unwrap_or_default().to_ascii_lowercase();
        return !READONLY_GIT_SUBCOMMANDS.contains(&subcommand.as_str());
    }
    MUTATING_PROGRAMS.contains(&base.as_str())
}

/// Command preset allowlist derived from the unified `[presets].allow` list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetAllowlist {
    read_only: bool,
    allowed: BTreeSet<String>,
}

impl PresetAllowlist {
    /// Builds an allowlist for `profile` from `config`.
    ///
    /// Every worker shares the unified `[presets].allow` list; the profile only decides whether
    /// mutating presets are refused at run time.
    pub fn for_profile(profile: PolicyProfile, config: &PresetsConfig) -> Self {
        Self::for_read_only(profile.is_read_only(), config)
    }

    /// Builds the allowlist for the unified `read_only` switch.
    pub fn for_read_only(read_only: bool, config: &PresetsConfig) -> Self {
        let allowed = config
            .effective_allow()
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        Self { read_only, allowed }
    }

    /// Returns `true` when this allowlist belongs to a read-only worker.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Returns the compatibility profile this allowlist applies to.
    pub fn profile(&self) -> PolicyProfile {
        PolicyProfile::from_read_only(self.read_only)
    }

    /// Returns `true` if `preset` is allowed.
    pub fn is_allowed(&self, preset: &str) -> bool {
        self.allowed.contains(preset.trim())
    }

    /// Returns the sorted set of allowed preset names.
    pub fn allowed_presets(&self) -> &BTreeSet<String> {
        &self.allowed
    }

    /// Renders the allowlist for prompts and error messages, e.g. `"cargo test", "git diff"`.
    pub fn describe(&self) -> String {
        describe_presets(self.allowed.iter().map(String::as_str))
    }
}

/// Renders preset names as a comma-separated list of quoted strings, or `none` when empty.
///
/// Each name is quoted as a JSON string, which is also a valid TypeScript string literal.
pub fn describe_presets<'a>(presets: impl IntoIterator<Item = &'a str>) -> String {
    let quoted: Vec<String> = presets
        .into_iter()
        .map(|name| serde_json::Value::String(name.to_string()).to_string())
        .collect();
    if quoted.is_empty() {
        "none".to_string()
    } else {
        quoted.join(", ")
    }
}

/// Classification of upstream MCP tools for profile filtering (§4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpToolKind {
    ReadOnly,
    Verification,
    Mutating,
}

/// Configuration for building a [`PolicyEngine`].
#[derive(Debug, Clone)]
pub struct PolicyConfig {
    pub profile: PolicyProfile,
    pub worktree_root: PathBuf,
    pub scope_paths: Vec<String>,
    pub session_temp_dir: Option<PathBuf>,
    pub allow_in_place: bool,
    pub network_access: NetworkAccess,
    pub presets: PresetsConfig,
    pub mcp_allowlist: BTreeSet<String>,
    /// Additional canonicalized roots permitted for read-only operations (e.g. ACP
    /// `additionalDirectories`).
    pub extra_read_roots: Vec<PathBuf>,
    /// Extra glob/filename patterns treated as sensitive paths.
    pub extra_sensitive_patterns: Vec<String>,
    /// Glob/filename patterns explicitly exempted from built-in sensitive-path blocking.
    pub allow_sensitive_patterns: Vec<String>,
    /// Whether this session may call `tools.publishPr`. Already resolved against the
    /// `[permissions] allow_publish_pr` ceiling and the transport default by the caller;
    /// the registry and host re-check it so a narrowed session never exposes the tool.
    pub allow_publish_pr: bool,
}

impl PolicyConfig {
    /// Creates a policy for the unified `read_only` switch rooted at `worktree_root`.
    pub fn for_read_only(worktree_root: PathBuf, read_only: bool) -> Self {
        Self {
            profile: PolicyProfile::from_read_only(read_only),
            worktree_root,
            scope_paths: Vec::new(),
            session_temp_dir: None,
            allow_in_place: false,
            network_access: NetworkAccess::Deny,
            presets: PresetsConfig::default(),
            mcp_allowlist: BTreeSet::new(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: false,
        }
    }

    /// Creates a default read-only policy rooted at `worktree_root`.
    pub fn scout(worktree_root: PathBuf) -> Self {
        Self {
            profile: PolicyProfile::Scout,
            worktree_root,
            scope_paths: Vec::new(),
            session_temp_dir: None,
            allow_in_place: false,
            network_access: NetworkAccess::Deny,
            presets: PresetsConfig::default(),
            mcp_allowlist: BTreeSet::new(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: false,
        }
    }
}

/// Configurable sensitive-path matcher layered over the built-in credential guard.
#[derive(Debug, Clone)]
pub struct SensitivePathPolicy {
    extra_block: GlobSet,
    explicit_allow: GlobSet,
}

impl Default for SensitivePathPolicy {
    fn default() -> Self {
        Self {
            extra_block: GlobSet::empty(),
            explicit_allow: GlobSet::empty(),
        }
    }
}

impl SensitivePathPolicy {
    /// Compiles optional `extra_patterns` (always blocked) and `allow_patterns` (exempted from
    /// built-in rules, except `.git` metadata which stays protected for writes).
    pub fn new(extra_patterns: &[String], allow_patterns: &[String]) -> Result<Self, CoreError> {
        Ok(Self {
            extra_block: compile_glob_list(extra_patterns)?,
            explicit_allow: compile_glob_list(allow_patterns)?,
        })
    }

    /// Returns `true` when `path` should be blocked as sensitive.
    ///
    /// Patterns are workspace-relative globs, so `path` should be relative to the workspace root;
    /// a bare file name also matches. Use [`Self::is_blocked_in_root`] for arbitrary input paths.
    pub fn is_blocked(&self, path: &Path) -> bool {
        if matches_glob_set(&self.extra_block, path) {
            return true;
        }
        if !is_sensitive_path(path) {
            return false;
        }
        // `.git` metadata is always protected from direct file writes/reads via the workspace guard.
        if is_git_metadata_path(path) {
            return true;
        }
        !matches_glob_set(&self.explicit_allow, path)
    }

    /// Like [`Self::is_blocked`], but first rewrites `path` into its lexical workspace-relative
    /// form under `canonical_root` (dropping `./` and the root prefix of absolute paths), so a
    /// pattern such as `config/secret.json` also matches `./config/secret.json` or
    /// `/abs/root/config/secret.json`.
    pub fn is_blocked_in_root(&self, canonical_root: &Path, path: &Path) -> bool {
        self.is_blocked(&workspace_relative(canonical_root, path))
    }
}

/// Lexical workspace-relative form of `path`: strips `canonical_root` from absolute paths and drops
/// `.` components. Paths outside the root keep their absolute form.
fn workspace_relative(canonical_root: &Path, path: &Path) -> PathBuf {
    let stripped = path.strip_prefix(canonical_root).unwrap_or(path);
    stripped
        .components()
        .filter(|component| !matches!(component, Component::CurDir))
        .collect()
}

fn compile_glob_list(patterns: &[String]) -> Result<GlobSet, CoreError> {
    let mut builder = GlobSetBuilder::new();
    for raw in patterns {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let glob = Glob::new(trimmed).map_err(|source| CoreError::InvalidScopeGlob {
            pattern: trimmed.to_string(),
            source,
        })?;
        builder.add(glob);
    }
    builder
        .build()
        .map_err(|source| CoreError::InvalidScopeGlob {
            pattern: patterns.join(","),
            source,
        })
}

fn matches_glob_set(set: &GlobSet, path: &Path) -> bool {
    if set.is_empty() {
        return false;
    }
    if set.is_match(path) {
        return true;
    }
    path.file_name().is_some_and(|name| set.is_match(name))
}

/// Host-side policy and path validation engine.
#[derive(Debug, Clone)]
pub struct PolicyEngine {
    profile: PolicyProfile,
    /// Unified permission switch: `true` for a read-only worker, `false` for a read-write one.
    read_only: bool,
    canonical_worktree_root: PathBuf,
    canonical_extra_read_roots: Vec<PathBuf>,
    canonical_session_temp_dir: Option<PathBuf>,
    scope_set: GlobSet,
    has_scope_paths: bool,
    allow_in_place: bool,
    network_access: NetworkAccess,
    allow_publish_pr: bool,
    preset_allowlist: PresetAllowlist,
    mcp_allowlist: BTreeSet<String>,
    sensitive: SensitivePathPolicy,
}

impl PolicyEngine {
    /// Constructs a [`PolicyEngine`], canonicalizing `worktree_root` and compiling `scope_paths`.
    pub fn new(config: PolicyConfig) -> Result<Self, CoreError> {
        let canonical_worktree_root =
            std::fs::canonicalize(&config.worktree_root).map_err(|source| CoreError::Io {
                path: config.worktree_root.clone(),
                source,
            })?;

        let mut canonical_extra_read_roots = Vec::with_capacity(config.extra_read_roots.len());
        for extra in &config.extra_read_roots {
            if let Ok(canon) = std::fs::canonicalize(extra)
                && canon.is_dir()
                && canon != canonical_worktree_root
                && !canonical_extra_read_roots.contains(&canon)
            {
                canonical_extra_read_roots.push(canon);
            }
        }

        let canonical_session_temp_dir = match config.session_temp_dir {
            Some(dir) => Some(
                std::fs::canonicalize(&dir)
                    .map_err(|source| CoreError::Io { path: dir, source })?,
            ),
            None => None,
        };

        let mut builder = GlobSetBuilder::new();
        let mut has_scope_paths = false;
        for raw_pattern in &config.scope_paths {
            let trimmed = raw_pattern.trim();
            if trimmed.is_empty() {
                continue;
            }
            let glob = Glob::new(trimmed).map_err(|source| CoreError::InvalidScopeGlob {
                pattern: trimmed.to_string(),
                source,
            })?;
            builder.add(glob);
            has_scope_paths = true;
        }
        let scope_set = builder
            .build()
            .map_err(|source| CoreError::InvalidScopeGlob {
                pattern: config.scope_paths.join(","),
                source,
            })?;

        let sensitive = SensitivePathPolicy::new(
            &config.extra_sensitive_patterns,
            &config.allow_sensitive_patterns,
        )?;

        let read_only = config.profile.is_read_only();
        let preset_allowlist = PresetAllowlist::for_read_only(read_only, &config.presets);
        let network_access = config.network_access;

        Ok(Self {
            profile: config.profile,
            read_only,
            canonical_worktree_root,
            canonical_extra_read_roots,
            canonical_session_temp_dir,
            scope_set,
            has_scope_paths,
            allow_in_place: config.allow_in_place,
            network_access,
            // A read-only worker never publishes, whatever the caller asked for.
            allow_publish_pr: config.allow_publish_pr && !read_only,
            preset_allowlist,
            mcp_allowlist: config.mcp_allowlist,
            sensitive,
        })
    }

    /// Returns the active [`PolicyProfile`] (compatibility view of [`Self::is_read_only`]).
    pub fn profile(&self) -> PolicyProfile {
        self.profile
    }

    /// Returns `true` for a read-only worker and `false` for a read-write one.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Returns the canonicalized `worktree_root`.
    pub fn worktree_root(&self) -> &Path {
        &self.canonical_worktree_root
    }

    /// Returns additional canonicalized read-only workspace roots.
    pub fn extra_read_roots(&self) -> &[PathBuf] {
        &self.canonical_extra_read_roots
    }

    /// Returns whether in-place editing (without a separate worktree) was explicitly enabled.
    pub fn allow_in_place(&self) -> bool {
        self.allow_in_place
    }

    /// Returns whether outbound network access is permitted in full (`allow_network`).
    pub fn allows_network(&self) -> bool {
        self.network_access.is_full()
    }

    /// Returns the effective sandbox network mode for this session.
    pub fn network_access(&self) -> NetworkAccess {
        self.network_access
    }

    /// Returns whether this session may publish through `tools.publishPr`.
    ///
    /// Only meaningful for `editor`; the tool registry additionally requires the profile,
    /// so a non-editor policy never exposes publishing even with this flag set.
    pub fn allows_publish_pr(&self) -> bool {
        self.allow_publish_pr
    }

    /// Returns the active command [`PresetAllowlist`].
    pub fn preset_allowlist(&self) -> &PresetAllowlist {
        &self.preset_allowlist
    }

    /// Returns the active sensitive-path policy.
    pub fn sensitive_policy(&self) -> &SensitivePathPolicy {
        &self.sensitive
    }

    /// Whether `path` must be hidden from listings and search results: the sensitive policy is
    /// matched relative to the worktree root and to every extra read root containing `path`, and
    /// any match blocks.
    pub fn is_sensitive(&self, path: &Path) -> bool {
        std::iter::once(&self.canonical_worktree_root)
            .chain(
                self.canonical_extra_read_roots
                    .iter()
                    .filter(|root| path.starts_with(root)),
            )
            .any(|root| self.sensitive.is_blocked_in_root(root, path))
    }

    /// Validates a file read against `worktree_root` (or any configured `extra_read_roots`) and
    /// sensitive-path rules.
    ///
    /// Returns the canonicalized absolute path on success.
    pub fn check_read(&self, path: &Path) -> Result<PathBuf, CoreError> {
        match resolve_and_validate_path_with_policy(
            &self.canonical_worktree_root,
            path,
            &self.sensitive,
        ) {
            Ok(resolved) => Ok(resolved),
            Err(CoreError::PathOutsideRoot { .. }) if path.is_absolute() => {
                for extra in &self.canonical_extra_read_roots {
                    if let Ok(resolved) =
                        resolve_and_validate_path_with_policy(extra, path, &self.sensitive)
                    {
                        return Ok(resolved);
                    }
                }
                Err(CoreError::PathOutsideRoot {
                    root: self.canonical_worktree_root.clone(),
                    path: path.to_path_buf(),
                })
            }
            Err(err) => Err(err),
        }
    }

    /// Validates a file write according to the unified `read_only` switch.
    ///
    /// - Read-only worker: the workspace is never writable; only the session temp directory is,
    ///   and only when one is configured.
    /// - Read-write worker: the path must be strictly inside `worktree_root`, non-sensitive, and
    ///   match `scope_paths`.
    pub fn check_write(&self, path: &Path) -> Result<PathBuf, CoreError> {
        if self.read_only {
            let temp_root = self.canonical_session_temp_dir.as_deref().ok_or_else(|| {
                CoreError::PolicyDenied {
                    profile: self.profile.as_str().to_string(),
                    reason: "write operations are forbidden in read-only mode".to_string(),
                }
            })?;
            return resolve_and_validate_path_with_policy(temp_root, path, &self.sensitive);
        }
        let resolved = resolve_and_validate_path_with_policy(
            &self.canonical_worktree_root,
            path,
            &self.sensitive,
        )?;
        if !self.has_scope_paths {
            return Err(CoreError::OutsideScopePaths { path: resolved });
        }
        let rel = resolved
            .strip_prefix(&self.canonical_worktree_root)
            .map_err(|_| CoreError::PathOutsideRoot {
                root: self.canonical_worktree_root.clone(),
                path: resolved.clone(),
            })?;
        if !self.scope_set.is_match(rel) {
            return Err(CoreError::OutsideScopePaths { path: resolved });
        }
        Ok(resolved)
    }

    /// Validates whether `preset` may be executed via `run_preset`.
    ///
    /// A read-only session additionally refuses presets that mutate the workspace or repository
    /// (for example `git add` or `git commit`) even when the operator allowlists them.
    pub fn check_run_preset(&self, preset: &str) -> Result<(), CoreError> {
        if !self.preset_allowlist.is_allowed(preset) {
            return Err(CoreError::PolicyDenied {
                profile: self.profile.as_str().to_string(),
                reason: format!(
                    "preset '{preset}' is not in the allowlist; allowed presets: {}",
                    self.preset_allowlist.describe()
                ),
            });
        }
        if self.read_only && is_mutating_preset(preset) {
            return Err(CoreError::PolicyDenied {
                profile: self.profile.as_str().to_string(),
                reason: format!(
                    "preset '{preset}' modifies the workspace and is forbidden in read-only mode"
                ),
            });
        }
        Ok(())
    }

    /// Validates whether an upstream MCP tool may be exposed/invoked under the active profile.
    ///
    /// A read-only worker may call read-only and verification tools but never a mutating one; a
    /// read-write worker may call any tool its `[mcp] allowlist` names.
    pub fn check_mcp_tool(&self, tool_name: &str, kind: McpToolKind) -> Result<(), CoreError> {
        let allowed = if self.read_only {
            kind != McpToolKind::Mutating
        } else {
            self.mcp_allowlist.contains(tool_name)
                || self.mcp_allowlist.contains("*")
                || tool_name
                    .split_once('.')
                    .is_some_and(|(server, _)| self.mcp_allowlist.contains(&format!("{server}.*")))
        };
        if allowed {
            Ok(())
        } else {
            Err(CoreError::PolicyDenied {
                profile: self.profile.as_str().to_string(),
                reason: format!("MCP tool '{tool_name}' is not permitted"),
            })
        }
    }
}

fn is_git_metadata_path(path: &Path) -> bool {
    path.components().any(|component| {
        matches!(component, Component::Normal(seg) if seg.to_string_lossy().eq_ignore_ascii_case(".git"))
    })
}

/// Escapes glob metacharacters (`* ? [ ] { } ! \`) in a literal relative path so directory names
/// such as Next.js `app/[id]` can be used safely inside `scopePaths`.
pub fn escape_glob_literal(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for ch in path.chars() {
        if matches!(ch, '*' | '?' | '[' | ']' | '{' | '}' | '!' | '\\') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

/// Returns `true` if any component of `path` matches built-in credential/metadata patterns:
/// `.git`, `.ssh`, `.env` / `.env.*` (excluding template files like `.env.example`), private keys
/// (`*.pem`, `*.key`, `*.p12`, `*.pfx`, `id_rsa`, `id_ed25519`), or well-known credential files
/// (`.npmrc`, `.netrc`, `.pypirc`, `credentials.json`, `.secrets`, `secrets.json/yaml/yml/toml`).
///
/// Ordinary source files whose names merely contain the substring `secret` (for example
/// `secret_manager.rs` or `client_secret_test.ts`) are NOT blocked.
pub fn is_sensitive_path(path: &Path) -> bool {
    for component in path.components() {
        let Component::Normal(seg) = component else {
            continue;
        };
        let lower = seg.to_string_lossy().to_ascii_lowercase();
        if lower == ".git" || lower == ".ssh" {
            return true;
        }
        if lower == ".env" || (lower.starts_with(".env.") && !is_env_template(&lower)) {
            return true;
        }
        if lower.ends_with(".pem")
            || lower.ends_with(".key")
            || lower.ends_with(".p12")
            || lower.ends_with(".pfx")
            || matches!(
                lower.as_str(),
                "id_rsa"
                    | "id_ed25519"
                    | "id_ecdsa"
                    | "id_dsa"
                    | ".npmrc"
                    | ".netrc"
                    | ".pypirc"
                    | "credentials.json"
                    | ".secrets"
                    | "secrets.json"
                    | "secrets.yaml"
                    | "secrets.yml"
                    | "secrets.toml"
            )
        {
            return true;
        }
    }
    false
}

fn is_env_template(lower: &str) -> bool {
    matches!(
        lower,
        ".env.example" | ".env.sample" | ".env.template" | ".env.dist"
    )
}

/// Resolves `input` relative to `canonical_root`, enforcing canonical containment and blocking
/// traversal (`../`), symlink escape, dangling symlinks, and sensitive paths.
pub fn resolve_and_validate_path(
    canonical_root: &Path,
    input: &Path,
) -> Result<PathBuf, CoreError> {
    resolve_and_validate_path_with_policy(canonical_root, input, &SensitivePathPolicy::default())
}

/// Like [`resolve_and_validate_path`], using a custom [`SensitivePathPolicy`].
pub fn resolve_and_validate_path_with_policy(
    canonical_root: &Path,
    input: &Path,
    sensitive: &SensitivePathPolicy,
) -> Result<PathBuf, CoreError> {
    if sensitive.is_blocked_in_root(canonical_root, input) {
        return Err(CoreError::SensitivePathBlocked {
            path: input.to_path_buf(),
        });
    }

    let candidate = if input.is_absolute() {
        input.to_path_buf()
    } else {
        canonical_root.join(input)
    };

    let resolved = if std::fs::symlink_metadata(&candidate).is_ok() {
        // Target exists (including symlinks). Canonicalize resolves all symlinks and `..`.
        std::fs::canonicalize(&candidate).map_err(|_| CoreError::PathOutsideRoot {
            root: canonical_root.to_path_buf(),
            path: input.to_path_buf(),
        })?
    } else {
        // Target does not yet exist: reject any `..` traversal in the non-existent tail and
        // canonicalize the deepest existing ancestor.
        resolve_nonexistent_path(canonical_root, &candidate, input)?
    };

    if !resolved.starts_with(canonical_root) {
        return Err(CoreError::PathOutsideRoot {
            root: canonical_root.to_path_buf(),
            path: input.to_path_buf(),
        });
    }

    if sensitive.is_blocked_in_root(canonical_root, &resolved) {
        return Err(CoreError::SensitivePathBlocked { path: resolved });
    }

    Ok(resolved)
}

fn resolve_nonexistent_path(
    canonical_root: &Path,
    candidate: &Path,
    original_input: &Path,
) -> Result<PathBuf, CoreError> {
    // Normalize lexical components of `candidate` first? No: if any `..` crosses a symlink or
    // non-existent directory, we must not trust lexical collapse blindly. Reject `..` outright
    // whenever the target does not exist on disk.
    if original_input
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(CoreError::PathOutsideRoot {
            root: canonical_root.to_path_buf(),
            path: original_input.to_path_buf(),
        });
    }

    let mut tail = Vec::new();
    let mut cursor = candidate.to_path_buf();

    while std::fs::symlink_metadata(&cursor).is_err() {
        let Some(name) = cursor.file_name() else {
            return Err(CoreError::PathOutsideRoot {
                root: canonical_root.to_path_buf(),
                path: original_input.to_path_buf(),
            });
        };
        tail.push(name.to_os_string());
        if !cursor.pop() {
            return Err(CoreError::PathOutsideRoot {
                root: canonical_root.to_path_buf(),
                path: original_input.to_path_buf(),
            });
        }
    }

    let mut resolved = std::fs::canonicalize(&cursor).map_err(|_| CoreError::PathOutsideRoot {
        root: canonical_root.to_path_buf(),
        path: original_input.to_path_buf(),
    })?;

    for segment in tail.into_iter().rev() {
        resolved.push(segment);
    }

    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    #[test]
    fn directory_sensitive_patterns_match_regardless_of_input_spelling() {
        let ws = tempdir().expect("ws");
        let root = std::fs::canonicalize(ws.path()).expect("canonical");
        std::fs::create_dir_all(root.join("config")).expect("mkdir");
        std::fs::write(root.join("config/secret.json"), "{}").expect("secret");
        std::fs::write(root.join("config/.env"), "K=V").expect("env");
        std::fs::write(root.join(".env"), "K=V").expect("root env");
        let policy = SensitivePathPolicy::new(
            &["config/secret.json".to_string()],
            &["config/.env".to_string()],
        )
        .expect("policy");

        let abs_secret = root.join("config/secret.json");
        for input in [
            "config/secret.json",
            "./config/secret.json",
            abs_secret.to_str().expect("utf8"),
        ] {
            assert!(
                matches!(
                    resolve_and_validate_path_with_policy(&root, Path::new(input), &policy),
                    Err(CoreError::SensitivePathBlocked { .. })
                ),
                "extra block must apply to {input}"
            );
        }

        let abs_env = root.join("config/.env");
        for input in [
            "config/.env",
            "./config/.env",
            abs_env.to_str().expect("utf8"),
        ] {
            assert!(
                resolve_and_validate_path_with_policy(&root, Path::new(input), &policy).is_ok(),
                "explicit allow must apply to {input}"
            );
        }
        assert!(matches!(
            resolve_and_validate_path_with_policy(&root, Path::new(".env"), &policy),
            Err(CoreError::SensitivePathBlocked { .. })
        ));
    }

    #[test]
    fn listing_filter_applies_directory_patterns_inside_extra_read_roots() {
        let ws = tempdir().expect("ws");
        let extra = tempdir().expect("extra");
        let extra_root = std::fs::canonicalize(extra.path()).expect("canonical extra");
        std::fs::create_dir_all(extra_root.join("config")).expect("mkdir");
        std::fs::write(extra_root.join("config/secret.json"), "{}").expect("secret");
        let engine = PolicyEngine::new(PolicyConfig {
            extra_read_roots: vec![extra_root.clone()],
            extra_sensitive_patterns: vec!["config/secret.json".to_string()],
            ..PolicyConfig::scout(ws.path().to_path_buf())
        })
        .expect("engine");

        assert!(engine.is_sensitive(&extra_root.join("config/secret.json")));
        assert!(!engine.is_sensitive(&extra_root.join("config/public.json")));
        assert!(
            engine
                .check_read(&extra_root.join("config/secret.json"))
                .is_err()
        );
    }

    #[test]
    fn scout_blocks_all_writes_and_restricts_presets() {
        let ws = tempdir().expect("ws");
        let engine = PolicyEngine::new(PolicyConfig::scout(ws.path().to_path_buf())).expect("init");

        assert_eq!(engine.profile(), PolicyProfile::Scout);
        assert!(engine.is_read_only());
        assert!(!engine.allows_network());
        assert!(engine.check_write(Path::new("src/lib.rs")).is_err());

        for allowed in SCOUT_PRESETS {
            assert!(engine.check_run_preset(allowed).is_ok());
        }
        // One unified allowlist serves every worker, so a read-only session may run the build
        // and test presets too.
        assert!(engine.check_run_preset("cargo test").is_ok());
        assert!(engine.check_run_preset("rm -rf /").is_err());
        // Presets that change the repository are refused to a read-only worker even when the
        // allowlist names them.
        for mutating in ["git add", "git commit", "git push"] {
            assert!(
                engine.check_run_preset(mutating).is_err(),
                "{mutating} must be refused in read-only mode"
            );
        }

        let denial = engine
            .check_run_preset("")
            .expect_err("an empty preset is never allowed")
            .to_string();
        assert!(denial.contains("\"git diff\""), "{denial}");
        assert!(denial.contains("\"rg\""), "{denial}");
    }

    #[test]
    fn describe_presets_quotes_names_and_reports_an_empty_allowlist() {
        let unified = PresetsConfig {
            allow: Some(vec!["cargo test".to_string(), "  ".to_string()]),
            ..PresetsConfig::default()
        };
        assert_eq!(
            PresetAllowlist::for_read_only(false, &unified).describe(),
            r#""cargo test""#
        );
        let empty = PresetsConfig {
            allow: Some(Vec::new()),
            ..PresetsConfig::default()
        };
        assert_eq!(
            PresetAllowlist::for_read_only(false, &empty).describe(),
            "none"
        );
        // The legacy per-profile lists merge into the unified allowlist, so a reader of an old
        // config sees the same commands through either view.
        let legacy = PresetsConfig {
            editor: vec!["cargo test".to_string()],
            verifier: vec!["bun test".to_string()],
            ..PresetsConfig::default()
        };
        assert_eq!(
            PresetAllowlist::for_read_only(true, &legacy).describe(),
            r#""bun test", "cargo test""#
        );
    }

    #[test]
    fn path_guard_blocks_traversal_symlink_escape_and_sensitive_files() {
        let parent = tempdir().expect("parent");
        let ws = parent.path().join("workspace");
        std::fs::create_dir_all(ws.join("src")).expect("mkdir src");
        std::fs::write(ws.join("src/main.rs"), "fn main() {}").expect("write main");
        // Source files containing "secret" in their name are ordinary code, not credentials.
        std::fs::write(ws.join("src/secret_manager.rs"), "pub fn ok() {}")
            .expect("write secret_manager");
        std::fs::write(ws.join(".env.example"), "KEY=placeholder\n").expect("write .env.example");

        let outside = parent.path().join("outside.txt");
        std::fs::write(&outside, "secret outside").expect("write outside");

        let escape_link = ws.join("src/escape.txt");
        symlink(&outside, &escape_link).expect("symlink");

        // Sensitive files inside workspace
        std::fs::write(ws.join(".env"), "KEY=1").expect("write .env");
        std::fs::write(ws.join(".env.local"), "KEY=2").expect("write .env.local");
        std::fs::write(ws.join("secrets.json"), "{}").expect("write secrets.json");
        std::fs::write(ws.join("cert.pem"), "pem").expect("write pem");
        std::fs::create_dir_all(ws.join(".ssh")).expect("mkdir .ssh");
        std::fs::write(ws.join(".ssh/id_rsa"), "key").expect("write id_rsa");

        // Symlink inside workspace pointing to .env
        let env_alias = ws.join("src/harmless_name.txt");
        symlink(ws.join(".env"), &env_alias).expect("symlink .env");

        let engine = PolicyEngine::new(PolicyConfig::scout(ws.clone())).expect("init");

        // Legitimate reads pass (including source files with "secret" and .env.example)
        assert!(engine.check_read(Path::new("src/main.rs")).is_ok());
        assert!(
            engine
                .check_read(Path::new("src/secret_manager.rs"))
                .is_ok()
        );
        assert!(engine.check_read(Path::new(".env.example")).is_ok());

        // Traversal blocked
        assert!(engine.check_read(Path::new("../outside.txt")).is_err());
        assert!(
            engine
                .check_read(Path::new("src/../../outside.txt"))
                .is_err()
        );

        // Symlink escape blocked
        assert!(engine.check_read(Path::new("src/escape.txt")).is_err());

        // Sensitive files blocked (direct and via symlink)
        for bad in [
            ".env",
            ".env.local",
            "secrets.json",
            "cert.pem",
            ".ssh/id_rsa",
            "src/harmless_name.txt",
        ] {
            let err = engine
                .check_read(Path::new(bad))
                .expect_err(&format!("{bad} must be blocked"));
            assert!(
                matches!(err, CoreError::SensitivePathBlocked { .. }),
                "expected SensitivePathBlocked for {bad}, got {err:?}"
            );
        }
    }

    #[test]
    fn editor_enforces_scope_paths_and_new_file_canonicalization() {
        let ws = tempdir().expect("ws");
        std::fs::create_dir_all(ws.path().join("src")).expect("mkdir src");

        let cfg = PolicyConfig {
            profile: PolicyProfile::Editor,
            worktree_root: ws.path().to_path_buf(),
            scope_paths: vec!["src/**".to_string()],
            session_temp_dir: None,
            allow_in_place: false,
            network_access: NetworkAccess::Deny,
            presets: PresetsConfig {
                allow: Some(vec!["cargo fmt".to_string(), "cargo check".to_string()]),
                ..PresetsConfig::default()
            },
            mcp_allowlist: BTreeSet::from(["docs_lookup".to_string(), "github.*".to_string()]),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: false,
        };
        let engine = PolicyEngine::new(cfg).expect("init");

        // New nested file inside scope_paths passes
        let ok = engine
            .check_write(Path::new("src/new_mod/file.rs"))
            .expect("allowed write");
        assert!(ok.ends_with("src/new_mod/file.rs"));

        // Outside scope_paths rejected
        assert!(matches!(
            engine.check_write(Path::new("Cargo.toml")),
            Err(CoreError::OutsideScopePaths { .. })
        ));

        // Traversal in non-existent path rejected
        assert!(
            engine
                .check_write(Path::new("src/new_dir/../../Cargo.toml"))
                .is_err()
        );

        // Preset allowlist
        assert!(engine.check_run_preset("cargo fmt").is_ok());
        assert!(engine.check_run_preset("cargo test").is_err());

        // MCP allowlist (exact and server wildcard)
        assert!(
            engine
                .check_mcp_tool("docs_lookup", McpToolKind::ReadOnly)
                .is_ok()
        );
        assert!(
            engine
                .check_mcp_tool("github.create_pr", McpToolKind::Mutating)
                .is_ok()
        );
        assert!(
            engine
                .check_mcp_tool("other", McpToolKind::ReadOnly)
                .is_err()
        );
    }

    #[test]
    fn escaped_glob_literal_matches_bracketed_directories() {
        let ws = tempdir().expect("ws");
        std::fs::create_dir_all(ws.path().join("app/[id]")).expect("mkdir");
        let escaped = escape_glob_literal("app/[id]");
        let engine = PolicyEngine::new(PolicyConfig {
            profile: PolicyProfile::Editor,
            worktree_root: ws.path().to_path_buf(),
            scope_paths: vec![format!("{escaped}/**")],
            session_temp_dir: None,
            allow_in_place: true,
            network_access: NetworkAccess::Deny,
            presets: PresetsConfig::default(),
            mcp_allowlist: BTreeSet::new(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: false,
        })
        .expect("engine");
        assert!(engine.check_write(Path::new("app/[id]/page.tsx")).is_ok());
        assert!(engine.check_write(Path::new("app/i/page.tsx")).is_err());
    }

    #[test]
    fn editor_never_allows_writing_git_metadata_even_with_wildcard_scope() {
        let ws = tempdir().expect("ws");
        std::fs::create_dir_all(ws.path().join(".git/hooks")).expect("mkdir .git/hooks");
        std::fs::write(ws.path().join(".git/config"), "[core]\n").expect("write config");

        for scope_paths in [
            vec!["**".to_string()],
            vec![".git/**".to_string()],
            vec!["**".to_string(), ".git/**".to_string()],
        ] {
            let cfg = PolicyConfig {
                profile: PolicyProfile::Editor,
                worktree_root: ws.path().to_path_buf(),
                scope_paths,
                session_temp_dir: None,
                allow_in_place: true,
                network_access: NetworkAccess::Deny,
                presets: PresetsConfig::default(),
                mcp_allowlist: BTreeSet::new(),
                extra_read_roots: Vec::new(),
                extra_sensitive_patterns: Vec::new(),
                allow_sensitive_patterns: Vec::new(),
                allow_publish_pr: false,
            };
            let engine = PolicyEngine::new(cfg).expect("init");

            for target in [".git/config", ".git/hooks/pre-commit", ".git/HEAD"] {
                let err = engine
                    .check_write(Path::new(target))
                    .expect_err("git metadata write must be denied");
                assert!(
                    matches!(err, CoreError::SensitivePathBlocked { .. }),
                    "expected SensitivePathBlocked for {target}, got {err:?}"
                );
            }
        }
    }

    #[test]
    fn verifier_writes_only_to_session_temp_dir() {
        let ws = tempdir().expect("ws");
        let tmp = tempdir().expect("tmp");

        let cfg = PolicyConfig {
            profile: PolicyProfile::Verifier,
            worktree_root: ws.path().to_path_buf(),
            scope_paths: vec!["**".to_string()],
            session_temp_dir: Some(tmp.path().to_path_buf()),
            allow_in_place: false,
            network_access: NetworkAccess::Deny,
            presets: PresetsConfig {
                allow: Some(vec!["cargo test".to_string()]),
                ..PresetsConfig::default()
            },
            mcp_allowlist: BTreeSet::new(),
            extra_read_roots: Vec::new(),
            extra_sensitive_patterns: Vec::new(),
            allow_sensitive_patterns: Vec::new(),
            allow_publish_pr: false,
        };
        let engine = PolicyEngine::new(cfg).expect("init");

        assert!(engine.check_write(Path::new("report.json")).is_ok());
        assert!(engine.check_write(&ws.path().join("src/lib.rs")).is_err());
        assert!(engine.check_run_preset("cargo test").is_ok());
    }

    #[test]
    fn profile_privilege_rank_orders_scout_below_verifier_below_editor() {
        assert_eq!(PolicyProfile::ALL.len(), 3);
        assert_eq!(PolicyProfile::Scout.privilege_rank(), 0);
        assert_eq!(PolicyProfile::Verifier.privilege_rank(), 1);
        assert_eq!(PolicyProfile::Editor.privilege_rank(), 2);
        for (rank, profile) in PolicyProfile::ALL.iter().enumerate() {
            assert_eq!(usize::from(profile.privilege_rank()), rank);
        }
        assert_eq!(
            PolicyProfile::ALL.map(PolicyProfile::as_str),
            ["scout", "verifier", "editor"]
        );
    }

    #[test]
    fn profile_as_str_matches_serde_names() {
        for profile in PolicyProfile::ALL {
            assert_eq!(
                serde_json::to_string(&profile).expect("serialize profile"),
                format!("\"{}\"", profile.as_str())
            );
        }
    }

    #[test]
    fn is_within_covers_every_profile_pair() {
        // Rows are the acting profile, columns are the maximum, in increasing privilege.
        let matrix = [
            (PolicyProfile::Scout, [true, true, true]),
            (PolicyProfile::Verifier, [false, true, true]),
            (PolicyProfile::Editor, [false, false, true]),
        ];
        for (profile, expected) in matrix {
            let outcomes = PolicyProfile::ALL.map(|max| profile.is_within(max));
            assert_eq!(outcomes, expected, "unexpected outcomes for {profile:?}");
            for (max, expected_allowed) in PolicyProfile::ALL.into_iter().zip(expected) {
                assert_eq!(
                    profile.is_within(max),
                    expected_allowed,
                    "{profile:?} within {max:?}"
                );
            }
        }
    }

    #[test]
    fn legacy_per_profile_allowlists_merge_into_the_unified_list() {
        let configured = PresetsConfig {
            scout: vec!["rg".to_string(), "fd".to_string()],
            editor: vec!["cargo fmt".to_string(), "cargo test".to_string()],
            verifier: vec!["cargo clippy".to_string(), "rg".to_string()],
            ..PresetsConfig::default()
        };
        let allowlist = PresetAllowlist::for_read_only(true, &configured);

        let expected: BTreeSet<String> = ["rg", "fd", "cargo fmt", "cargo test", "cargo clippy"]
            .iter()
            .map(|p| (*p).to_string())
            .collect();
        assert_eq!(allowlist.allowed_presets(), &expected);
        assert_eq!(allowlist.profile(), PolicyProfile::Scout);
        assert!(allowlist.is_read_only());
        assert!(allowlist.is_allowed("fd"));
        assert!(allowlist.is_allowed("cargo test"));
        // One unified list serves both modes; only the run-time check differs.
        let read_write = PresetAllowlist::for_read_only(false, &configured);
        assert_eq!(read_write.allowed_presets(), &expected);
        assert_eq!(read_write.profile(), PolicyProfile::Editor);
        assert!(!read_write.is_read_only());
    }

    #[test]
    fn unified_allow_trims_blanks_and_unions_the_legacy_lists() {
        let configured = PresetsConfig {
            allow: Some(vec![
                "  cargo fmt  ".to_string(),
                String::new(),
                "   ".to_string(),
                "cargo check".to_string(),
            ]),
            ..PresetsConfig::default()
        };

        for read_only in [true, false] {
            let allowlist = PresetAllowlist::for_read_only(read_only, &configured);
            assert_eq!(
                allowlist.allowed_presets(),
                &BTreeSet::from(["cargo check".to_string(), "cargo fmt".to_string()])
            );
            assert!(allowlist.is_allowed("cargo fmt"));
            assert!(allowlist.is_allowed("cargo check"));
            assert!(!allowlist.is_allowed("cargo test"));
            assert!(!allowlist.is_allowed(""));
        }

        // Mixing the new key with a legacy one keeps both sides: nothing is silently dropped.
        let mixed = PresetsConfig {
            allow: Some(vec!["cargo check".to_string()]),
            scout: vec!["rg".to_string()],
            ..PresetsConfig::default()
        };
        let allowlist = PresetAllowlist::for_read_only(true, &mixed);
        assert_eq!(
            allowlist.allowed_presets(),
            &BTreeSet::from(["cargo check".to_string(), "rg".to_string()])
        );
    }
}
