//! `_meta.workbee` parsing, validation, and `config.toml` ceiling clamping.
//!
//! This is the ACP-side safety boundary. A client may only narrow parameters inside the local
//! ceilings; every field that had to be narrowed is reported back in the completion telemetry so
//! the caller can see what the agent actually granted.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use agent_client_protocol::v1::schema::Meta;
use serde_json::{Map, Value};

use workbee_broker::protocol::SpawnTask;
use workbee_core::{PolicyProfile, WorkbeeConfig};

use crate::error::AcpError;

/// Key inside the ACP `_meta` extension object that carries WorkBee options.
pub const META_KEY: &str = "workbee";

/// Every `_meta.workbee` field this agent understands.
const KNOWN_FIELDS: [&str; 11] = [
    "profile",
    "scopePaths",
    "model",
    "projectId",
    "workId",
    "skills",
    "useWorktree",
    "keepWorktree",
    "maxSteps",
    "maxContextTokens",
    "timeoutSecs",
];

/// Outcome of validating and clamping a `session/new` request.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedSession {
    /// Working directory handed to the broker (canonicalized).
    pub cwd: PathBuf,
    /// Effective policy profile; `scout` unless the client asked for more.
    pub profile: PolicyProfile,
    /// Glob allowlist for editor writes.
    pub scope_paths: Vec<String>,
    /// Optional model override.
    pub model: Option<String>,
    /// Optional SmileWork project id forwarded to telemetry.
    pub project_id: Option<String>,
    /// Optional SmileWork work id forwarded to telemetry.
    pub work_id: Option<String>,
    /// Explicit skills injected into the dynamic tail.
    pub skills: Vec<String>,
    /// Whether the run happens inside an isolated git worktree.
    pub use_worktree: bool,
    /// Whether the worktree survives the run.
    pub keep_worktree: bool,
    /// Effective step ceiling.
    pub max_steps: u32,
    /// Effective wall-clock timeout ceiling.
    pub timeout_secs: u64,
    /// Effective context token ceiling.
    pub max_context_tokens: usize,
    /// Names of the request fields that were clamped down to a local ceiling.
    pub clamped: Vec<String>,
    /// Number of `mcpServers` entries the client offered for this session.
    ///
    /// Accepted and reported for observability only: the v1 agent's tool surface is the broker's
    /// preset allowlist, so client-supplied MCP servers are not proxied into the run.
    pub mcp_servers: usize,
}

impl ResolvedSession {
    /// Builds the broker IPC task for one prompt turn.
    pub fn spawn_task(&self, prompt: String) -> SpawnTask {
        SpawnTask {
            project_id: self.project_id.clone(),
            work_id: self.work_id.clone(),
            cwd: self.cwd.clone(),
            profile: Some(self.profile),
            scope_paths: self.scope_paths.clone(),
            prompt,
            model: self.model.clone(),
            skills: self.skills.clone(),
            acceptance: Vec::new(),
            use_worktree: Some(self.use_worktree),
            keep_worktree: Some(self.keep_worktree),
            max_steps: Some(self.max_steps),
            timeout_secs: Some(self.timeout_secs),
            max_context_tokens: Some(self.max_context_tokens),
            branch_name: None,
            tags: workbee_core::Tags::new(),
        }
    }
}

/// Raw `_meta.workbee` options exactly as the client sent them.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SessionOptions {
    /// Requested policy profile; absent means fail-closed `scout`.
    pub profile: Option<PolicyProfile>,
    /// Requested editor write scope (relative globs).
    pub scope_paths: Vec<String>,
    /// Requested model override.
    pub model: Option<String>,
    /// SmileWork project id.
    pub project_id: Option<String>,
    /// SmileWork work id.
    pub work_id: Option<String>,
    /// Requested explicit skills.
    pub skills: Vec<String>,
    /// Requested worktree isolation.
    pub use_worktree: Option<bool>,
    /// Requested worktree retention.
    pub keep_worktree: Option<bool>,
    /// Requested step ceiling.
    pub max_steps: Option<u32>,
    /// Requested context token ceiling.
    pub max_context_tokens: Option<usize>,
    /// Requested wall-clock timeout ceiling.
    pub timeout_secs: Option<u64>,
}

impl SessionOptions {
    /// Parses the `_meta.workbee` object out of an ACP `_meta` map.
    ///
    /// Unknown keys are rejected: `_meta.workbee` is this agent's own extension namespace, and a
    /// misspelled ceiling (for example `maxStep`) would otherwise be silently ignored while the
    /// client believes it applied.
    pub fn from_meta(meta: Option<&Meta>) -> Result<Self, AcpError> {
        let Some(meta) = meta else {
            return Ok(Self::default());
        };
        let Some(raw) = meta.get(META_KEY) else {
            return Ok(Self::default());
        };
        let Some(object) = raw.as_object() else {
            return Err(AcpError::Options(format!(
                "`_meta.{META_KEY}` must be a JSON object"
            )));
        };

        let unknown: Vec<&str> = object
            .keys()
            .map(String::as_str)
            .filter(|key| !KNOWN_FIELDS.contains(key))
            .collect();
        if !unknown.is_empty() {
            return Err(AcpError::Options(format!(
                "unknown `_meta.{META_KEY}` fields: {}",
                unknown.join(", ")
            )));
        }

        Ok(Self {
            profile: parse_profile(object)?,
            scope_paths: string_array(object, "scopePaths")?,
            model: optional_string(object, "model")?,
            project_id: optional_string(object, "projectId")?,
            work_id: optional_string(object, "workId")?,
            skills: string_array(object, "skills")?,
            use_worktree: optional_bool(object, "useWorktree")?,
            keep_worktree: optional_bool(object, "keepWorktree")?,
            max_steps: optional_positive_u64(object, "maxSteps")?
                .map(u32::try_from)
                .transpose()
                .map_err(|_| AcpError::Options("`maxSteps` is out of range".to_string()))?,
            max_context_tokens: optional_positive_u64(object, "maxContextTokens")?
                .map(usize::try_from)
                .transpose()
                .map_err(|_| AcpError::Options("`maxContextTokens` is out of range".to_string()))?,
            timeout_secs: optional_positive_u64(object, "timeoutSecs")?,
        })
    }
}

/// Validates a `session/new` request and clamps every ceiling to `config`.
pub fn resolve_session(
    cwd: &Path,
    options: &SessionOptions,
    mcp_servers: usize,
    config: &WorkbeeConfig,
) -> Result<ResolvedSession, AcpError> {
    let cwd = validate_cwd(cwd)?;
    let profile = options.profile.unwrap_or_default();
    validate_scope_paths(&options.scope_paths)?;
    validate_skills(&options.skills, config.rules.max_explicit_skills)?;

    let mut clamped = Vec::new();
    let max_steps = clamp_u64(
        "maxSteps",
        options.max_steps.map(u64::from),
        u64::from(config.limits.max_steps_for(profile)),
        &mut clamped,
    )?;
    let timeout_secs = clamp_u64(
        "timeoutSecs",
        options.timeout_secs,
        config.limits.default_timeout_secs,
        &mut clamped,
    )?;
    let max_context_tokens = clamp_u64(
        "maxContextTokens",
        options.max_context_tokens.map(|value| value as u64),
        config.limits.max_context_tokens as u64,
        &mut clamped,
    )?;

    let (use_worktree, keep_worktree) = match profile {
        PolicyProfile::Editor => {
            if options.use_worktree == Some(false) {
                return Err(AcpError::Options(
                    "editor profile requires an isolated git worktree; in-place writes are not \
                     reachable over ACP"
                        .to_string(),
                ));
            }
            (true, options.keep_worktree.unwrap_or(false))
        }
        PolicyProfile::Scout | PolicyProfile::Verifier => {
            if options.use_worktree == Some(true) {
                clamped.push("useWorktree".to_string());
            }
            if options.keep_worktree == Some(true) {
                clamped.push("keepWorktree".to_string());
            }
            (false, false)
        }
    };

    Ok(ResolvedSession {
        cwd,
        profile,
        scope_paths: options.scope_paths.clone(),
        model: options.model.clone(),
        project_id: options.project_id.clone(),
        work_id: options.work_id.clone(),
        skills: options.skills.clone(),
        use_worktree,
        keep_worktree,
        max_steps: u32::try_from(max_steps)
            .map_err(|_| AcpError::Options("`maxSteps` is out of range".to_string()))?,
        timeout_secs,
        max_context_tokens: usize::try_from(max_context_tokens)
            .map_err(|_| AcpError::Options("`maxContextTokens` is out of range".to_string()))?,
        clamped,
        mcp_servers,
    })
}

fn clamp_u64(
    field: &'static str,
    requested: Option<u64>,
    ceiling: u64,
    clamped: &mut Vec<String>,
) -> Result<u64, AcpError> {
    match requested {
        Some(0) => Err(AcpError::Options(format!("`{field}` must be at least 1"))),
        Some(value) if value > ceiling => {
            clamped.push(field.to_string());
            Ok(ceiling)
        }
        Some(value) => Ok(value),
        None => Ok(ceiling),
    }
}

fn parse_profile(object: &Map<String, Value>) -> Result<Option<PolicyProfile>, AcpError> {
    match object.get("profile") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value::<PolicyProfile>(value.clone())
            .map(Some)
            .map_err(|_| {
                AcpError::Options(
                    "`profile` must be one of \"scout\", \"editor\" or \"verifier\"".to_string(),
                )
            }),
    }
}

fn optional_string(object: &Map<String, Value>, field: &str) -> Result<Option<String>, AcpError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Err(AcpError::Options(format!("`{field}` must not be empty")));
            }
            Ok(Some(trimmed.to_string()))
        }
        Some(_) => Err(AcpError::Options(format!("`{field}` must be a string"))),
    }
}

fn optional_bool(object: &Map<String, Value>, field: &str) -> Result<Option<bool>, AcpError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(AcpError::Options(format!("`{field}` must be a boolean"))),
    }
}

fn optional_positive_u64(
    object: &Map<String, Value>,
    field: &str,
) -> Result<Option<u64>, AcpError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => match number.as_u64() {
            Some(0) => Err(AcpError::Options(format!("`{field}` must be at least 1"))),
            Some(value) => Ok(Some(value)),
            None => Err(AcpError::Options(format!(
                "`{field}` must be a positive integer"
            ))),
        },
        Some(_) => Err(AcpError::Options(format!(
            "`{field}` must be a positive integer"
        ))),
    }
}

fn string_array(object: &Map<String, Value>, field: &str) -> Result<Vec<String>, AcpError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut values = Vec::with_capacity(items.len());
            let mut seen = BTreeSet::new();
            for item in items {
                let Some(value) = item.as_str() else {
                    return Err(AcpError::Options(format!(
                        "`{field}` entries must be strings"
                    )));
                };
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    return Err(AcpError::Options(format!(
                        "`{field}` entries must not be empty"
                    )));
                }
                if !seen.insert(trimmed.to_string()) {
                    return Err(AcpError::Options(format!(
                        "`{field}` contains the duplicate entry '{trimmed}'"
                    )));
                }
                values.push(trimmed.to_string());
            }
            Ok(values)
        }
        Some(_) => Err(AcpError::Options(format!("`{field}` must be an array"))),
    }
}

fn validate_cwd(raw: &Path) -> Result<PathBuf, AcpError> {
    if raw.as_os_str().is_empty() {
        return Err(AcpError::Options("cwd must not be empty".to_string()));
    }
    if !raw.is_absolute() {
        return Err(AcpError::Options(format!(
            "cwd '{}' must be an absolute path",
            raw.display()
        )));
    }
    let metadata = std::fs::metadata(raw).map_err(|err| {
        AcpError::Options(format!("cwd '{}' is not accessible: {err}", raw.display()))
    })?;
    if !metadata.is_dir() {
        return Err(AcpError::Options(format!(
            "cwd '{}' is not a directory",
            raw.display()
        )));
    }
    std::fs::canonicalize(raw).map_err(|err| {
        AcpError::Options(format!(
            "failed to canonicalize cwd '{}': {err}",
            raw.display()
        ))
    })
}

fn validate_skills(skills: &[String], max_explicit_skills: usize) -> Result<(), AcpError> {
    if skills.len() > max_explicit_skills {
        return Err(AcpError::Options(format!(
            "requested {} explicit skills, exceeding the config ceiling of {max_explicit_skills}",
            skills.len()
        )));
    }
    for skill in skills {
        if skill.contains('/') || skill.contains('\\') || skill.contains("..") {
            return Err(AcpError::Options(format!(
                "invalid explicit skill name '{skill}'"
            )));
        }
    }
    Ok(())
}

fn validate_scope_paths(scope_paths: &[String]) -> Result<(), AcpError> {
    for pattern in scope_paths {
        let path = Path::new(pattern);
        if path.is_absolute() {
            return Err(AcpError::Options(format!(
                "scopePaths entry '{pattern}' must be relative to the workspace root"
            )));
        }
        if path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(AcpError::Options(format!(
                "scopePaths entry '{pattern}' must not contain parent-directory traversal ('..')"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn meta(value: Value) -> Meta {
        value.as_object().cloned().expect("object meta")
    }

    fn strict_config() -> WorkbeeConfig {
        let mut config = WorkbeeConfig::default();
        config.limits.default_max_steps = 6;
        config.limits.scout_max_steps = 4;
        config.limits.default_timeout_secs = 30;
        config.limits.max_context_tokens = 2_000;
        config.rules.max_explicit_skills = 1;
        config
    }

    fn options(value: Value) -> SessionOptions {
        SessionOptions::from_meta(Some(&meta(json!({ META_KEY: value })))).expect("valid options")
    }

    #[test]
    fn absent_meta_defaults_to_scout_with_ceiling_values() {
        let cwd = std::env::temp_dir();
        let resolved =
            resolve_session(&cwd, &SessionOptions::default(), 0, &strict_config()).expect("ok");
        assert_eq!(resolved.profile, PolicyProfile::Scout);
        assert!(!resolved.use_worktree);
        assert!(!resolved.keep_worktree);
        assert_eq!(resolved.max_steps, 4);
        assert_eq!(resolved.timeout_secs, 30);
        assert_eq!(resolved.max_context_tokens, 2_000);
        assert!(resolved.clamped.is_empty());
    }

    #[test]
    fn over_ceiling_values_are_clamped_down_and_reported() {
        let cwd = std::env::temp_dir();
        let options = options(json!({
            "maxSteps": 999,
            "timeoutSecs": 99_999,
            "maxContextTokens": 9_999_999,
            "useWorktree": true,
            "keepWorktree": true,
        }));
        let resolved = resolve_session(&cwd, &options, 0, &strict_config()).expect("ok");
        assert_eq!(resolved.max_steps, 4);
        assert_eq!(resolved.timeout_secs, 30);
        assert_eq!(resolved.max_context_tokens, 2_000);
        assert_eq!(
            resolved.clamped,
            [
                "maxSteps".to_string(),
                "timeoutSecs".to_string(),
                "maxContextTokens".to_string(),
                "useWorktree".to_string(),
                "keepWorktree".to_string(),
            ]
        );
    }

    #[test]
    fn editor_requires_a_worktree_and_keeps_it_when_asked() {
        let cwd = std::env::temp_dir();
        let options = options(json!({ "profile": "editor", "keepWorktree": true }));
        let resolved = resolve_session(&cwd, &options, 2, &strict_config()).expect("ok");
        assert_eq!(resolved.profile, PolicyProfile::Editor);
        assert!(resolved.use_worktree);
        assert!(resolved.keep_worktree);
        assert_eq!(resolved.max_steps, 6);
        assert_eq!(resolved.mcp_servers, 2);

        let rejected =
            resolve_session(&cwd, &options_with_use_worktree(false), 0, &strict_config())
                .expect_err("in-place editor must be rejected");
        assert!(rejected.to_string().contains("isolated git worktree"));
    }

    fn options_with_use_worktree(use_worktree: bool) -> SessionOptions {
        options(json!({ "profile": "editor", "useWorktree": use_worktree }))
    }

    #[test]
    fn unknown_fields_and_wrong_types_are_rejected() {
        let err = SessionOptions::from_meta(Some(&meta(json!({
            META_KEY: { "maxStep": 3 }
        }))))
        .expect_err("typo must be rejected");
        assert!(
            err.to_string()
                .contains("unknown `_meta.workbee` fields: maxStep")
        );

        let err = SessionOptions::from_meta(Some(&meta(json!({ META_KEY: "scout" }))))
            .expect_err("non-object must be rejected");
        assert!(err.to_string().contains("must be a JSON object"));

        let err = SessionOptions::from_meta(Some(&meta(json!({
            META_KEY: { "maxSteps": 0 }
        }))))
        .expect_err("zero ceiling must be rejected");
        assert!(err.to_string().contains("at least 1"));

        let err = SessionOptions::from_meta(Some(&meta(json!({
            META_KEY: { "profile": "admin" }
        }))))
        .expect_err("unknown profile must be rejected");
        assert!(err.to_string().contains("scout"));
    }

    #[test]
    fn scope_paths_reject_absolute_and_traversal_entries() {
        let cwd = std::env::temp_dir();
        for scope in [
            vec!["/etc/passwd".to_string()],
            vec!["../secrets/**".to_string()],
        ] {
            let options = SessionOptions {
                scope_paths: scope,
                ..SessionOptions::default()
            };
            let err = resolve_session(&cwd, &options, 0, &strict_config())
                .expect_err("scope path must be rejected");
            assert!(err.to_string().contains("scopePaths"));
        }
    }

    #[test]
    fn skills_above_the_ceiling_are_rejected() {
        let options = SessionOptions {
            skills: vec!["a".to_string(), "b".to_string()],
            ..SessionOptions::default()
        };
        let err = resolve_session(&std::env::temp_dir(), &options, 0, &strict_config())
            .expect_err("skill ceiling must be enforced");
        assert!(err.to_string().contains("explicit skills"));
    }

    #[test]
    fn relative_cwd_is_rejected() {
        let err = resolve_session(
            Path::new("relative/path"),
            &SessionOptions::default(),
            0,
            &strict_config(),
        )
        .expect_err("relative cwd must be rejected");
        assert!(err.to_string().contains("must be an absolute path"));
    }
}
